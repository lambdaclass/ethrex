//! Chain history at Mainnet sizes: header batches and pivot publications larger than one write
//! batch may be, and the cost of the index as it grows.
//!
//! The two benchmarks are ignored by default:
//!
//! ```sh
//! cargo test --release -p ethrex-storage --features ethrexdb --lib history_scale_tests::bench \
//!     -- --ignored --nocapture
//! ```
#![allow(clippy::unwrap_used, clippy::as_conversions)]

use std::io::Write as _;
use std::path::Path;
use std::time::Instant;

use ethrex_common::constants::{EMPTY_KECCAK_HASH, EMPTY_TRIE_HASH};
use ethrex_common::types::{AccountState, BlockBody, BlockHeader, Genesis};
use ethrex_common::{H256, U256};
use ethrex_rlp::encode::RLPEncode;

use crate::api::tables::{CANONICAL_BLOCK_HASHES, RECEIPTS_V2, TRANSACTION_LOCATIONS};
use crate::api::{BulkSlotIter, FlatStateSlotOpener, StorageBackend};
use crate::backend::pure_rust_history::EthrexDbChainHistory;
use crate::error::StoreError;
use crate::store::{EngineType, Store};

struct NoSlots;
impl FlatStateSlotOpener for NoSlots {
    fn open_slots<'a>(&'a self, _: H256) -> Result<BulkSlotIter<'a>, StoreError> {
        Ok(Box::new(std::iter::empty()))
    }
}

fn pivot_account() -> (H256, AccountState) {
    let account = AccountState {
        nonce: 2,
        balance: U256::from(222_222),
        storage_root: *EMPTY_TRIE_HASH,
        code_hash: *EMPTY_KECCAK_HASH,
    };
    (H256::repeat_byte(0x22), account)
}

fn pivot_state_root() -> H256 {
    let (hash, account) = pivot_account();
    let mut trie = ethrex_trie::Trie::new_temp();
    trie.insert(hash.as_bytes().to_vec(), account.encode_to_vec())
        .unwrap();
    trie.hash_no_commit(&ethrex_crypto::NativeCrypto)
}

/// `count` linked headers above genesis. The last one commits to [`pivot_state_root`].
pub(crate) fn header_chain(count: u64) -> Vec<BlockHeader> {
    let mut parent_hash = Genesis::default().get_block().hash();
    let mut headers = Vec::with_capacity(count as usize);
    for number in 1..=count {
        let mut header = BlockHeader {
            number,
            parent_hash,
            timestamp: number,
            ..Default::default()
        };
        if number == count {
            header.state_root = pivot_state_root();
        }
        parent_hash = header.hash();
        headers.push(header);
    }
    headers
}

pub(crate) async fn open(dir: &Path) -> Store {
    let mut store = Store::new(dir, EngineType::EthrexDbPureRust).unwrap();
    store.add_initial_state(Genesis::default()).await.unwrap();
    store
}

/// Publishes `headers` the way snap sync ends: the pivot's state is installed first, then its
/// whole chain becomes canonical.
pub(crate) async fn publish_pivot(
    store: &Store,
    headers: &[BlockHeader],
) -> Result<(), StoreError> {
    let pivot = headers.last().unwrap();
    store
        .add_block_body(pivot.hash(), BlockBody::default())
        .await?;
    store.bulk_load_inline_merkle_v2_staged_pivot(
        pivot.number,
        pivot.hash(),
        Some(pivot.state_root),
        true,
        Box::new(std::iter::once(Ok(pivot_account()))),
        &NoSlots,
    )?;
    let newest_first = headers.iter().rev().map(|h| (h.number, h.hash())).collect();
    let guard = store.lock_fcu().await;
    store
        .forkchoice_update_from_snap_locked(
            guard,
            newest_first,
            pivot.number,
            pivot.hash(),
            None,
            None,
        )
        .await?;
    store.complete_pivot_installation(pivot.number, pivot.hash(), pivot.state_root)
}

/// Header sync asks for `start..=start + 500_000`, and every header is two rows.
#[tokio::test]
async fn a_full_header_batch_is_stored() {
    let headers = header_chain(500_001);
    let dir = tempfile::tempdir().unwrap();
    let store = open(dir.path()).await;
    let started = Instant::now();
    store.add_block_headers_sync(headers.clone()).unwrap();
    println!("stored 500001 headers in {:?}", started.elapsed());
    store.shutdown().await.unwrap();
    drop(store);

    let store = open(dir.path()).await;
    for header in headers.iter().step_by(4_999).chain(headers.last()) {
        let hash = header.hash();
        assert_eq!(
            store.get_block_header_by_hash(hash).unwrap().as_ref(),
            Some(header)
        );
        assert_eq!(
            store.get_block_number(hash).await.unwrap(),
            Some(header.number)
        );
    }
}

/// Mainnet publishes about 26.6 million rows. This is the same path with 1.2 million, past the
/// million operations one write batch may hold.
#[tokio::test]
async fn a_pivot_with_more_blocks_than_a_write_batch_holds_is_published() {
    let headers = header_chain(1_200_000);
    let dir = tempfile::tempdir().unwrap();
    let store = open(dir.path()).await;
    for batch in headers.chunks(200_000) {
        store.add_block_headers_sync(batch.to_vec()).unwrap();
    }
    let started = Instant::now();
    publish_pivot(&store, &headers).await.unwrap();
    println!("published 1200000 blocks in {:?}", started.elapsed());
    store.shutdown().await.unwrap();
    drop(store);

    let store = open(dir.path()).await;
    assert_eq!(store.get_latest_block_number().unwrap(), 1_200_000);
    let view = store.backend_for_test().begin_read().unwrap();
    for header in &headers {
        assert_eq!(
            view.get(CANONICAL_BLOCK_HASHES, &header.number.to_le_bytes())
                .unwrap(),
            Some(header.hash().encode_to_vec()),
        );
    }
}

fn random(state: &mut u64) -> u64 {
    *state = state.wrapping_add(0x9e37_79b9_7f4a_7c15);
    let mixed = (*state ^ (*state >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    let mixed = (mixed ^ (mixed >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    mixed ^ (mixed >> 31)
}

fn random_hash(state: &mut u64) -> H256 {
    let mut hash = H256::zero();
    for word in hash.0.chunks_mut(8) {
        word.copy_from_slice(&random(state).to_le_bytes());
    }
    hash
}

fn env(name: &str, default: u64) -> u64 {
    std::env::var(name).map_or(default, |value| value.parse().unwrap())
}

/// Bytes this process passed to `write`, which includes what the page cache still holds.
fn bytes_written() -> u64 {
    std::fs::read_to_string("/proc/self/io")
        .unwrap()
        .lines()
        .find_map(|line| line.strip_prefix("wchar: ")?.parse().ok())
        .unwrap()
}

/// Commits blocks of `HISTORY_BENCH_TXS` transactions, each one a location and a receipt, and
/// prints the slowest commit and the bytes written per byte stored as history grows.
#[test]
#[ignore = "benchmark"]
fn bench_live_blocks() {
    let blocks = env("HISTORY_BENCH_BLOCKS", 1_000);
    let txs = env("HISTORY_BENCH_TXS", 1_024);
    let windows = env("HISTORY_BENCH_WINDOWS", 20);
    let dir = tempfile::tempdir().unwrap();
    let db = EthrexDbChainHistory::open(dir.path(), 32 << 20).unwrap();
    let mut csv = std::env::var("HISTORY_BENCH_CSV")
        .ok()
        .map(|path| std::io::BufWriter::new(std::fs::File::create(path).unwrap()));
    let mut seed = 2026;
    let receipt = [0x5au8; 200];
    let (mut stored, mut window_stored) = (0u64, 0u64);
    let start_written = bytes_written();
    let mut window_written = start_written;
    let mut window = Vec::new();
    let mut total_ms = 0.0;
    println!("million_txs,p50_ms,p99_ms,max_ms,total_s,window_write_amp,total_write_amp");
    for number in 1..=blocks {
        let block_hash = random_hash(&mut seed);
        let mut tx = db.begin_write().unwrap();
        for index in 0..txs {
            let hash = random_hash(&mut seed);
            let location = vec![(number, block_hash, index)].encode_to_vec();
            tx.merge(TRANSACTION_LOCATIONS, hash.as_bytes(), &location)
                .unwrap();
            let mut key = [0u8; 40];
            key[..32].copy_from_slice(block_hash.as_bytes());
            key[32..].copy_from_slice(&index.to_be_bytes());
            tx.put(RECEIPTS_V2, &key, &receipt).unwrap();
            window_stored += (32 + location.len() + key.len() + receipt.len()) as u64;
        }
        let started = Instant::now();
        tx.commit().unwrap();
        let ms = started.elapsed().as_secs_f64() * 1e3;
        total_ms += ms;
        window.push(ms);
        if let Some(csv) = csv.as_mut() {
            writeln!(csv, "{number},{ms:.3}").unwrap();
        }
        if number % (blocks / windows).max(1) == 0 {
            window.sort_by(f64::total_cmp);
            let written = bytes_written();
            stored += window_stored;
            println!(
                "{:.3},{:.2},{:.2},{:.1},{:.1},{:.2},{:.2}",
                (number * txs) as f64 / 1e6,
                window[window.len() / 2],
                window[window.len() * 99 / 100],
                window[window.len() - 1],
                total_ms / 1e3,
                (written - window_written) as f64 / window_stored as f64,
                (written - start_written) as f64 / stored as f64,
            );
            (window_written, window_stored) = (written, 0);
            window.clear();
        }
    }
    drop(csv);

    let view = db.begin_read().unwrap();
    for (name, hit) in [("hit", true), ("miss", false)] {
        // Replays the generator, so every key drawn for a hit was stored.
        let mut seed = if hit { 2026 } else { 77 };
        let mut keys = Vec::new();
        'keys: for _ in 1..=blocks {
            random_hash(&mut seed);
            for index in 0..txs {
                let hash = random_hash(&mut seed);
                if index % (blocks * txs / 20_000).clamp(1, txs) == 0 {
                    keys.push(hash);
                    if keys.len() == 20_000 {
                        break 'keys;
                    }
                }
            }
        }
        for pass in ["first", "second"] {
            let started = Instant::now();
            for key in &keys {
                let found = view.get(TRANSACTION_LOCATIONS, key.as_bytes()).unwrap();
                assert_eq!(found.is_some(), hit);
            }
            println!(
                "lookup {name} {pass} pass: {:.2} us",
                started.elapsed().as_secs_f64() * 1e6 / keys.len() as f64
            );
        }
    }
    drop(view);
    let started = Instant::now();
    db.flush().unwrap();
    println!(
        "final flush: {:.1} ms",
        started.elapsed().as_secs_f64() * 1e3
    );
}
