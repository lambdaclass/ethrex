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

use std::io::{BufRead as _, Write as _};
use std::os::unix::process::ExitStatusExt as _;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::Instant;

use ethrex_common::constants::{EMPTY_KECCAK_HASH, EMPTY_TRIE_HASH};
use ethrex_common::types::{AccountState, BlockBody, BlockHeader, Genesis};
use ethrex_common::{H256, U256};
use ethrex_rlp::encode::RLPEncode;

use crate::api::tables::{
    CANONICAL_BLOCK_HASHES, CHAIN_DATA, MISC_VALUES, RECEIPTS_V2, TRANSACTION_LOCATIONS,
};
use crate::api::{BulkSlotIter, FlatStateSlotOpener, StorageBackend};
use crate::backend::pure_rust_history::EthrexDbChainHistory;
use crate::canonical_staging::{self, StagingMarker};
use crate::error::StoreError;
use crate::failpoint::{self, CrashPoint, Trigger};
use crate::store::{EngineType, Store, has_canonical_block_1_body_read_only};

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
fn header_chain(count: u64) -> Vec<BlockHeader> {
    header_chain_at(0, count)
}

/// [`header_chain`] with every block `delay` seconds later, so that no hash is the same.
fn header_chain_at(delay: u64, count: u64) -> Vec<BlockHeader> {
    let mut parent_hash = Genesis::default().get_block().hash();
    let mut headers = Vec::with_capacity(count as usize);
    for number in 1..=count {
        let mut header = BlockHeader {
            number,
            parent_hash,
            timestamp: delay + number,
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

async fn open(dir: &Path) -> Store {
    // A child process that another test is just spawning inherits the locks of a store closed a
    // moment ago, until it runs its own program.
    let started = Instant::now();
    let mut store = loop {
        match Store::new(dir, EngineType::EthrexDbPureRust) {
            Ok(store) => break store,
            Err(err) => assert!(
                err.to_string().contains("locked") && started.elapsed().as_secs() < 5,
                "{err}"
            ),
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    };
    store.add_initial_state(Genesis::default()).await.unwrap();
    store
}

async fn install_pivot(store: &Store, pivot: &BlockHeader) -> Result<(), StoreError> {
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
    Ok(())
}

/// Publishes `headers` the way snap sync ends on EthrexDB: the pivot's state is installed first,
/// then its whole chain becomes canonical.
async fn publish_pivot(store: &Store, headers: &[BlockHeader]) -> Result<(), StoreError> {
    let pivot = headers.last().unwrap();
    install_pivot(store, pivot).await?;
    let started = Instant::now();
    let hashes = headers.iter().map(|header| header.hash()).collect();
    let chain = store
        .validate_canonical_chain_contiguous(pivot, hashes)
        .await?
        .expect("a valid chain");
    let validated = started.elapsed();
    let guard = store.lock_fcu().await;
    let started = Instant::now();
    store
        .forkchoice_update_from_snap_contiguous_locked_with_callback(guard, chain, None, None)
        .await?;
    println!(
        "{} blocks: validated in {validated:?}, published in {:?}",
        headers.len(),
        started.elapsed()
    );
    store.complete_pivot_installation(pivot.number, pivot.hash(), pivot.state_root)
}

/// [`publish_pivot`] with a list of blocks, newest first, which other backends use.
async fn publish_pivot_as_list(store: &Store, headers: &[BlockHeader]) -> Result<(), StoreError> {
    let pivot = headers.last().unwrap();
    install_pivot(store, pivot).await?;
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
    publish_pivot(&store, &headers).await.unwrap();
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

/// More blocks than two batches of rows hold in this crate's tests, which is 5,000 each.
const CRASH_BLOCKS: u64 = 12_345;
/// Ends a crash point in a publication that also replaces the state.
const WITH_STATE: &str = " with state";
const CRASH_DIR: &str = "ETHREX_PUBLICATION_CRASH_DIR";
const CRASH_AT: &str = "ETHREX_PUBLICATION_CRASH_AT";
/// Stages most rows before the publication, as during a download.
const CRASH_EARLY: &str = "ETHREX_PUBLICATION_CRASH_EARLY";

fn copy_dir(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for entry in std::fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let target = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_dir(&entry.path(), &target);
        } else {
            std::fs::copy(entry.path(), target).unwrap();
        }
    }
}

/// A closed datadir with `headers` stored and only genesis canonical.
async fn datadir_before_publication(dir: &Path, headers: &[BlockHeader]) {
    let store = open(dir).await;
    store.add_block_headers_sync(headers.to_vec()).unwrap();
    store
        .add_block_body(headers[0].hash(), BlockBody::default())
        .await
        .unwrap();
    store.shutdown().await.unwrap();
}

fn child(test: &str, dir: &Path, crash_at: &str) -> Command {
    let mut command = Command::new(std::env::current_exe().unwrap());
    command
        .args(["--ignored", "--exact", "--nocapture", "--test-threads=1"])
        .arg(format!("history_scale_tests::{test}"))
        .env(CRASH_DIR, dir)
        .env(CRASH_AT, crash_at)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    command
}

/// Not a test of its own: opens a datadir and publishes, with `<point>:<nth time>` armed.
#[tokio::test]
#[ignore = "child process of the publication crash tests"]
async fn publication_child() {
    let (Some(dir), Ok(crash_at)) = (std::env::var_os(CRASH_DIR), std::env::var(CRASH_AT)) else {
        return;
    };
    let point = crash_at.trim_end_matches(WITH_STATE);
    if let Some((point, nth)) = point.split_once(':') {
        let point = CrashPoint::from_name(point).unwrap();
        failpoint::arm(point, Trigger::Nth(nth.parse().unwrap()), None);
    }
    let headers = header_chain(CRASH_BLOCKS);
    println!("opening");
    let store = open(Path::new(&dir)).await;
    if std::env::var_os(CRASH_EARLY).is_some() {
        for batch in headers[..12_000].chunks(4_000) {
            assert!(stage(&store, batch));
        }
    }
    println!("publishing");
    if crash_at.ends_with(WITH_STATE) {
        publish_with_pivot(&store, &headers).await.unwrap();
    } else {
        publish_pivot(&store, &headers).await.unwrap();
    }
    println!("published");
    if crash_at == "wait" {
        std::thread::sleep(std::time::Duration::from_secs(60));
    }
}

fn crash(dir: &Path, crash_at: &str) {
    crash_child(child("publication_child", dir, crash_at), crash_at);
}

fn crash_child(mut child: Command, crash_at: &str) {
    let output = child.output().unwrap();
    assert_eq!(
        output.status.signal(),
        Some(6),
        "{crash_at} did not crash:\n{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
}

fn marker(store: &Store) -> Option<StagingMarker> {
    StagingMarker::read(store.backend_for_test().begin_read().unwrap().as_ref()).unwrap()
}

/// Rows of the canonical table for blocks above genesis, whatever the head is.
fn canonical_rows(store: &Store) -> usize {
    let view = store.backend_for_test().begin_read().unwrap();
    let rows = view.prefix_iterator(CANONICAL_BLOCK_HASHES, &[]).unwrap();
    rows.map(|row| row.unwrap())
        .filter(|(number, _)| number.iter().any(|&byte| byte != 0))
        .count()
}

/// Checks a crashed datadir before and after startup. `published` is whether the crash came after
/// the head moved. Then publishes, if that is still to do, and checks the result.
/// Returns whether a read-only mount showed the crashed datadir.
async fn recover(dir: &Path, headers: &[BlockHeader], published: bool, context: &str) -> bool {
    let genesis = Genesis::default().get_block();
    let head = if published { CRASH_BLOCKS } else { 0 };
    let mounted = {
        // A read-only mount cannot delete anything, and must not show staged rows either. It
        // refuses a datadir whose pivot was not reconciled yet.
        match Store::open_read_only(dir) {
            Ok(store) => {
                assert_eq!(store.get_latest_block_number().unwrap(), head, "{context}");
                for number in [1, 2, 7, CRASH_BLOCKS / 2, CRASH_BLOCKS] {
                    let hash = store.get_canonical_block_hash_sync(number).unwrap();
                    assert_eq!(hash.is_some(), published, "{context}, block {number}");
                    let key = number.to_le_bytes().to_vec();
                    let row = store.read(CANONICAL_BLOCK_HASHES, key).unwrap();
                    assert_eq!(row.is_some(), published, "{context}, row {number}");
                }
                true
            }
            Err(err) => {
                assert!(
                    err.to_string().contains("pivot_manifest"),
                    "{context}: {err}"
                );
                false
            }
        }
    };
    if !published {
        assert!(
            !has_canonical_block_1_body_read_only(dir).unwrap(),
            "{context}"
        );
    }
    let store = open(dir).await;
    assert_eq!(store.get_latest_block_number().unwrap(), head, "{context}");
    // Only the rows of a download stay, all of them, and hidden.
    if let Some((tip, hash)) = store.staged_canonical_tip() {
        assert!(!published, "{context}");
        assert_eq!(hash, headers[tip as usize - 1].hash(), "{context}");
        assert_eq!(canonical_rows(&store), tip as usize, "{context}");
        let (first, hashes) = store.staged_canonical_hashes(tip, hash).unwrap().unwrap();
        assert_eq!((first, hashes.len()), (1, tip as usize), "{context}");
        assert!(
            headers
                .iter()
                .zip(&hashes)
                .all(|(h, hash)| h.hash() == *hash)
        );
    } else {
        assert_eq!(marker(&store), None, "{context}");
        assert_eq!(canonical_rows(&store), head as usize, "{context}");
    }
    if !published {
        assert_eq!(
            store.inline_merkle_v2_head_root(),
            Some(genesis.header.state_root),
            "{context}"
        );
        assert_eq!(store.get_canonical_block_hash_sync(1).unwrap(), None);
        publish_pivot(&store, headers).await.unwrap();
    }
    store.shutdown().await.unwrap();
    drop(store);

    let store = open(dir).await;
    assert_eq!(marker(&store), None, "{context}");
    assert_eq!(store.get_latest_block_number().unwrap(), CRASH_BLOCKS);
    assert_eq!(canonical_rows(&store), CRASH_BLOCKS as usize, "{context}");
    for header in headers {
        assert_eq!(
            store.get_canonical_block_hash_sync(header.number).unwrap(),
            Some(header.hash()),
            "{context}, block {}",
            header.number
        );
    }
    mounted
}

#[tokio::test]
async fn a_publication_killed_between_batches_never_shows_a_partial_chain() {
    let headers = header_chain(CRASH_BLOCKS);
    let base = tempfile::tempdir().unwrap();
    datadir_before_publication(base.path(), &headers).await;
    // Genesis is made canonical by an earlier process, so the first forkchoice write is ours.
    for (crash_at, published) in [
        ("canonical-stage-before-write:1", false),
        ("canonical-stage-after-write:1", false),
        ("canonical-stage-before-write:2", false),
        ("canonical-stage-after-write:2", false),
        ("canonical-stage-before-write:3", false),
        ("canonical-stage-after-write:3", false),
        ("forkchoice-before-write:1", false),
        ("forkchoice-after-write:1", true),
    ] {
        let dir = tempfile::tempdir().unwrap();
        copy_dir(base.path(), dir.path());
        crash(dir.path(), crash_at);
        recover(dir.path(), &headers, published, crash_at).await;
    }
}

/// The record that closes the verification gate is there exactly if the pivot is.
#[tokio::test]
async fn a_pivot_is_unverified_after_a_crash_if_it_is_there() {
    let headers = header_chain(CRASH_BLOCKS);
    for (crash_at, published) in [
        ("canonical-stage-before-write:1", false),
        ("canonical-stage-after-write:3", false),
        ("forkchoice-before-write:1", false),
        ("forkchoice-after-write:1", true),
    ] {
        let dir = tempfile::tempdir().unwrap();
        datadir_before_publication(dir.path(), &headers).await;
        crash(dir.path(), &format!("{crash_at}{WITH_STATE}"));
        // It was written in any case.
        let path = dir.path().join(crate::verification::VERIFICATION_FILENAME);
        assert!(path.exists(), "{crash_at}");
        for _ in 0..2 {
            let store = open(dir.path()).await;
            let head = if published { CRASH_BLOCKS } else { 0 };
            assert_eq!(store.get_latest_block_number().unwrap(), head);
            let root = store.inline_merkle_v2_head_root();
            assert_eq!(root == Some(pivot_state_root()), published, "{crash_at}");
            assert_unverified(&store, published.then(|| headers.last().unwrap()));
            store.shutdown().await.unwrap();
        }
    }
}

#[tokio::test]
async fn a_startup_killed_while_it_deletes_staged_rows_starts_over() {
    let headers = header_chain(CRASH_BLOCKS);
    let base = tempfile::tempdir().unwrap();
    datadir_before_publication(base.path(), &headers).await;
    crash(base.path(), "canonical-stage-after-write:3");
    for crash_at in [
        "canonical-discard-before-write:1",
        "canonical-discard-after-write:1",
        "canonical-discard-before-write:2",
        "canonical-discard-after-write:3",
    ] {
        let dir = tempfile::tempdir().unwrap();
        copy_dir(base.path(), dir.path());
        crash(dir.path(), crash_at);
        crash(dir.path(), crash_at);
        // Block 1 has a body, so only the head tells that its staged row does not count.
        let staged = crate::backend::pure_rust_history::HistorySnapshot::open(dir.path()).unwrap();
        let staged = staged.begin_read().unwrap();
        assert!(StagingMarker::read(staged.as_ref()).unwrap().is_some());
        drop(staged);
        assert!(
            recover(dir.path(), &headers, false, crash_at).await,
            "{crash_at}: no read-only mount saw the staged rows"
        );
    }
}

#[tokio::test]
async fn a_publication_killed_at_any_moment_is_all_or_nothing() {
    let headers = header_chain(CRASH_BLOCKS);
    let base = tempfile::tempdir().unwrap();
    datadir_before_publication(base.path(), &headers).await;
    let (mut before, mut after) = (0, 0);
    for kill in 0..16u64 {
        let dir = tempfile::tempdir().unwrap();
        copy_dir(base.path(), dir.path());
        let mut child = child("publication_child", dir.path(), "wait")
            .spawn()
            .unwrap();
        let lines = std::io::BufReader::new(child.stdout.take().unwrap()).lines();
        // The last kills come once the publication returned.
        let (wait_for, delay) = if kill < 14 {
            ("publishing", kill * kill / 3)
        } else {
            ("published", 0)
        };
        lines
            .map(|line| line.unwrap())
            .find(|line| line.contains(wait_for))
            .unwrap();
        std::thread::sleep(std::time::Duration::from_millis(delay));
        child.kill().unwrap();
        child.wait().unwrap();
        let published = {
            let view = crate::backend::pure_rust_history::HistorySnapshot::open(dir.path())
                .unwrap()
                .begin_read()
                .unwrap();
            let key = crate::store::chain_data_key(crate::utils::ChainDataIndex::LatestBlockNumber);
            let head = view.get(CHAIN_DATA, &key).unwrap().unwrap();
            u64::from_le_bytes(head.try_into().unwrap()) == CRASH_BLOCKS
        };
        if published {
            after += 1;
        } else {
            before += 1;
        }
        recover(dir.path(), &headers, published, &format!("kill {kill}")).await;
    }
    println!("killed {before} times before and {after} times after the head moved");
    assert!(before > 0 && after > 1);
}

/// Snap sync's own call on EthrexDB, which installs the pivot's state in the same step.
async fn publish_with_pivot(store: &Store, headers: &[BlockHeader]) -> Result<(), StoreError> {
    let pivot = headers.last().unwrap();
    store
        .add_block_body(pivot.hash(), BlockBody::default())
        .await?;
    let staged = store.stage_inline_merkle_v2_pivot(
        pivot.number,
        pivot.hash(),
        Some(pivot.state_root),
        true,
        Box::new(std::iter::once(Ok(pivot_account()))),
        &NoSlots,
    )?;
    let hashes = headers.iter().map(|header| header.hash()).collect();
    let chain = store
        .validate_canonical_chain_contiguous(pivot, hashes)
        .await?
        .expect("a valid chain");
    let guard = store.lock_fcu().await;
    store
        .forkchoice_update_from_snap_contiguous_locked_with_callback(
            guard,
            chain,
            Some(staged),
            None,
        )
        .await?;
    // Not known to be synced yet, so what was before is kept.
    let kept = || {
        let path = store
            .db_path()
            .join(crate::verification::VERIFICATION_FILENAME);
        std::fs::read_to_string(path).unwrap()
    };
    assert!(kept().contains("\"installed\": false"));
    assert!(store.verification_gate().is_closed() && !store.is_known_synced());
    store.complete_pivot_installation(pivot.number, pivot.hash(), pivot.state_root)?;
    assert!(kept().contains("\"installed\": true"));
    Ok(())
}

/// A publication that fails while the node goes on deletes what it staged, and the state of a
/// pivot it installed goes back too.
#[tokio::test]
async fn a_failed_publication_leaves_nothing_and_can_be_repeated() {
    let genesis_root = Genesis::default().get_block().header.state_root;
    // The failure is injected for a block that no other test publishes, in the last batch.
    for (delay, as_list) in [(1, true), (4, false)] {
        let headers = header_chain_at(delay, CRASH_BLOCKS);
        let dir = tempfile::tempdir().unwrap();
        let store = open(dir.path()).await;
        store.add_block_headers_sync(headers.clone()).unwrap();
        let last_batch = if as_list { 100 } else { headers.len() - 100 };
        let failing = headers[last_batch].hash();
        canonical_staging::FAIL_AT.lock().unwrap().push(failing);
        let error = if as_list {
            publish_pivot_as_list(&store, &headers).await.unwrap_err()
        } else {
            publish_with_pivot(&store, &headers).await.unwrap_err()
        };
        assert!(error.to_string().contains("injected"), "{error}");
        assert_eq!(marker(&store), None);
        assert_eq!(canonical_rows(&store), 0);
        assert_eq!(store.get_latest_block_number().unwrap(), 0);
        assert_eq!(store.get_canonical_block_hash_sync(1).unwrap(), None);
        if !as_list {
            assert_eq!(store.inline_merkle_v2_head_root(), Some(genesis_root));
            assert_unverified(&store, None);
        }

        canonical_staging::FAIL_AT
            .lock()
            .unwrap()
            .retain(|hash| *hash != failing);
        if as_list {
            publish_pivot_as_list(&store, &headers).await.unwrap();
        } else {
            publish_with_pivot(&store, &headers).await.unwrap();
            assert_unverified(&store, headers.last());
        }
        assert_eq!(canonical_rows(&store), CRASH_BLOCKS as usize);
        let root = store.inline_merkle_v2_head_root();
        assert_eq!(root, Some(pivot_state_root()));
    }
}

/// The state of a pivot has to be verified from the moment it is there, and not before.
fn assert_unverified(store: &Store, pivot: Option<&BlockHeader>) {
    let gate = store.verification_gate();
    assert_eq!(gate.is_closed(), pivot.is_some());
    let block = gate.record().map(|record| record.block_hash);
    assert_eq!(block, pivot.map(|header| header.hash()));
}

fn stage(store: &Store, headers: &[BlockHeader]) -> bool {
    let hashes: Vec<_> = headers.iter().map(|header| header.hash()).collect();
    store
        .stage_canonical_hashes(headers[0].number, headers[0].parent_hash, &hashes)
        .unwrap()
}

async fn assert_hidden(store: &Store, headers: &[BlockHeader]) {
    for header in [&headers[0], &headers[4_999], headers.last().unwrap()] {
        let number = header.number;
        assert_eq!(store.get_canonical_block_hash_sync(number).unwrap(), None);
        assert_eq!(store.get_canonical_block_hash(number).await.unwrap(), None);
        assert_eq!(store.get_block_header(number).unwrap(), None);
        let bodies = store.get_block_bodies(number, number).await.unwrap();
        assert!(bodies.iter().all(|body| body.is_none()));
        let run = store
            .get_canonical_header_run_sync(number, number, |_, _| false, |_| true)
            .unwrap();
        assert!(run.headers.is_empty());
    }
}

/// Rows staged while the chain was downloaded are not written again, but only seen once the chain
/// is published, with the blocks that came after them.
#[tokio::test]
async fn a_chain_staged_during_the_download_is_published() {
    let headers = header_chain_at(5, CRASH_BLOCKS);
    let dir = tempfile::tempdir().unwrap();
    let store = open(dir.path()).await;
    store.add_block_headers_sync(headers.clone()).unwrap();
    store
        .add_block_body(headers[0].hash(), BlockBody::default())
        .await
        .unwrap();
    assert!(!stage(&store, &headers[1..10]), "a gap above the head");
    assert_eq!(canonical_rows(&store), 0);
    // A sync that starts over stages the same rows again.
    assert!(stage(&store, &headers[..700]));
    assert!(stage(&store, &headers[..6_000]));
    assert!(stage(&store, &headers[6_000..12_000]));
    assert!(!stage(&store, &headers[12_100..12_200]), "a gap");
    assert!(stage(&store, &headers[..6_000]));
    assert!(stage(&store, &headers[6_000..12_000]));
    assert_eq!(canonical_rows(&store), 12_000);
    assert_hidden(&store, &headers).await;

    // Writing this row again would fail.
    let written = headers[100].hash();
    canonical_staging::FAIL_AT.lock().unwrap().push(written);
    publish_with_pivot(&store, &headers).await.unwrap();
    assert_eq!(marker(&store), None);
    assert_eq!(canonical_rows(&store), CRASH_BLOCKS as usize);
    for header in headers.iter().step_by(1_111).chain(headers.last()) {
        let hash = store.get_canonical_block_hash_sync(header.number).unwrap();
        assert_eq!(hash, Some(header.hash()));
    }
    store.shutdown().await.unwrap();
    drop(store);
    let store = open(dir.path()).await;
    assert_eq!(store.get_latest_block_number().unwrap(), CRASH_BLOCKS);
    assert_eq!(canonical_rows(&store), CRASH_BLOCKS as usize);
}

/// Neither the rows of another chain nor more of them than the published chain has may stay.
#[tokio::test]
async fn rows_staged_for_another_chain_are_replaced() {
    let published = header_chain_at(6, 7_000);
    let other = header_chain_at(7, CRASH_BLOCKS);
    let mut forked = published[..6_500].to_vec();
    forked.extend_from_slice(&other[6_500..6_800]);
    // Also longer than the published one, but the same up to there.
    let short = header_chain_at(6, 6_900);
    for (staged, publish) in [
        (&other, &published),
        (&forked, &published),
        (&published, &short),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let store = open(dir.path()).await;
        store.add_block_headers_sync(publish.clone()).unwrap();
        assert!(stage(&store, staged));
        publish_with_pivot(&store, publish).await.unwrap();
        assert_eq!(marker(&store), None);
        assert_eq!(canonical_rows(&store), publish.len());
        for header in publish.iter().step_by(499) {
            let hash = store.get_canonical_block_hash_sync(header.number).unwrap();
            assert_eq!(hash, Some(header.hash()));
        }
    }
}

/// The last rows can be taken back, if they turn out to be of another chain, and replaced, also by the next
/// process.
#[tokio::test]
async fn the_last_rows_staged_during_a_download_can_be_cut() {
    let headers = header_chain_at(23, CRASH_BLOCKS);
    let hashes: Vec<_> = headers.iter().map(|header| header.hash()).collect();
    let dir = tempfile::tempdir().unwrap();
    let store = open(dir.path()).await;
    store.add_block_headers_sync(headers.clone()).unwrap();
    let cut = |store: &Store, last: u64, chain: &[H256]| {
        store.cut_staged_canonical_hashes(last, chain).unwrap()
    };
    assert!(!cut(&store, 5, &hashes), "there are none");

    assert!(stage(&store, &headers[..3_000]));
    let mut other = hashes.clone();
    other[1_999] = H256::repeat_byte(1);
    assert!(!cut(&store, 2_000, &other), "another chain");
    assert!(!cut(&store, 2_000, &hashes[..1_999]), "too short");
    assert!(!cut(&store, 3_000, &hashes), "nothing to delete");
    assert!(!cut(&store, 0, &hashes), "all of them");
    assert_eq!(canonical_rows(&store), 3_000);

    assert!(cut(&store, 2_000, &hashes[..2_500]));
    assert_eq!(store.staged_canonical_tip(), Some((2_000, hashes[1_999])));
    assert_eq!(canonical_rows(&store), 2_000);
    assert_hidden(&store, &headers).await;
    store.shutdown().await.unwrap();
    drop(store);

    let store = open(dir.path()).await;
    assert_eq!(store.staged_canonical_tip(), Some((2_000, hashes[1_999])));
    let (first, staged) = store
        .staged_canonical_hashes(2_000, hashes[1_999])
        .unwrap()
        .unwrap();
    assert_eq!((first, &staged[..]), (1, &hashes[..2_000]));
    assert!(stage(&store, &headers[2_000..6_000]));
    publish_with_pivot(&store, &headers).await.unwrap();
    assert_eq!(marker(&store), None);
    assert_eq!(canonical_rows(&store), CRASH_BLOCKS as usize);
}

/// A restart keeps the rows of a download, and the next process goes on from them.
#[tokio::test]
async fn a_restart_keeps_rows_staged_during_a_download() {
    let headers = header_chain_at(8, CRASH_BLOCKS);
    let other = header_chain_at(15, CRASH_BLOCKS);
    let dir = tempfile::tempdir().unwrap();
    let store = open(dir.path()).await;
    store.add_block_headers_sync(headers.clone()).unwrap();
    assert!(stage(&store, &headers[..7_000]));
    store.shutdown().await.unwrap();
    drop(store);

    let store = open(dir.path()).await;
    let tip = headers[6_999].hash();
    assert_eq!(store.staged_canonical_tip(), Some((7_000, tip)));
    assert_hidden(&store, &headers).await;
    // Neither a gap, nor other blocks, nor a block that is not linked to the last row.
    assert!(!stage(&store, &headers[7_100..7_200]));
    assert!(!stage(&store, &other[6_900..7_100]));
    assert!(!stage(&store, &other[7_000..7_100]));
    assert_eq!(store.staged_canonical_tip(), Some((7_000, tip)));
    assert_eq!(canonical_rows(&store), 7_000);
    let staged = |number: usize, chain: &[BlockHeader]| {
        store
            .staged_canonical_hashes(number as u64, chain[number - 1].hash())
            .unwrap()
    };
    assert_eq!(staged(6_500, &other), None);
    assert_eq!(staged(7_001, &headers), None);
    // The checkpoint of the download may be behind the rows, also before they were checked.
    assert!(stage(&store, &headers[6_400..9_000]));
    for number in [6_500, 1, 9_000] {
        let (first, hashes) = staged(number, &headers).unwrap();
        assert_eq!(first, 1);
        let expected: Vec<_> = headers[..number].iter().map(|h| h.hash()).collect();
        assert_eq!(hashes, expected);
    }
    // Writing this row again would fail.
    let written = headers[100].hash();
    canonical_staging::FAIL_AT.lock().unwrap().push(written);
    publish_with_pivot(&store, &headers).await.unwrap();
    assert_eq!(marker(&store), None);
    assert_eq!(store.staged_canonical_tip(), None);
    assert_eq!(canonical_rows(&store), CRASH_BLOCKS as usize);
    store.shutdown().await.unwrap();
    drop(store);
    let store = open(dir.path()).await;
    assert_eq!(store.get_latest_block_number().unwrap(), CRASH_BLOCKS);
    assert_eq!(canonical_rows(&store), CRASH_BLOCKS as usize);
}

/// A reader whose view of the database is from before the rows were deleted.
#[tokio::test]
async fn rows_stay_hidden_from_old_views_when_they_are_deleted() {
    let headers = header_chain_at(18, CRASH_BLOCKS);
    let dir = tempfile::tempdir().unwrap();
    let store = open(dir.path()).await;
    store.add_block_headers_sync(headers.clone()).unwrap();
    assert!(stage(&store, &headers[..6_000]));
    let view = store.backend_for_test().begin_read().unwrap();
    store.discard_staged_canonical_hashes().unwrap();
    assert_eq!(canonical_rows(&store), 0);
    let row = view.get(CANONICAL_BLOCK_HASHES, &400u64.to_le_bytes());
    assert!(row.unwrap().is_some(), "the view is older");
    let genesis = Genesis::default().get_block().header;
    let hash = store.canonical_hash_in(view.as_ref(), &genesis, 400);
    assert_eq!(hash.unwrap(), None);
    // The chain can still be staged and published.
    assert!(stage(&store, &headers[..6_000]));
    publish_pivot(&store, &headers).await.unwrap();
    let hash = store.get_canonical_block_hash_sync(400).unwrap();
    assert_eq!(hash, Some(headers[399].hash()));
}

/// The publication's commit reports an error although it was written. The chain is canonical then,
/// and none of it may stay hidden.
#[tokio::test]
async fn an_ambiguous_publication_of_download_rows_shows_them() {
    let headers = header_chain_at(19, CRASH_BLOCKS);
    let dir = tempfile::tempdir().unwrap();
    let store = open(dir.path()).await;
    store.add_block_headers_sync(headers.clone()).unwrap();
    assert!(stage(&store, &headers[..12_000]));
    let head = headers.last().unwrap().hash();
    canonical_staging::FAIL_AFTER_COMMIT
        .lock()
        .unwrap()
        .push(head);
    publish_pivot(&store, &headers).await.unwrap();
    for header in headers.iter().step_by(1_111).chain(headers.last()) {
        let hash = store.get_canonical_block_hash_sync(header.number).unwrap();
        assert_eq!(hash, Some(header.hash()), "block {}", header.number);
    }
}

/// Publishing right after a restart, without reading the rows first.
#[tokio::test]
async fn a_restart_before_the_publication_is_harmless() {
    let headers = header_chain_at(16, CRASH_BLOCKS);
    let dir = tempfile::tempdir().unwrap();
    let store = open(dir.path()).await;
    store.add_block_headers_sync(headers.clone()).unwrap();
    assert!(stage(&store, &headers));
    store.shutdown().await.unwrap();
    drop(store);
    recover(dir.path(), &headers, false, "staged during the download").await;
}

/// Damage in any byte of a row must be found when the rows are read again.
#[tokio::test]
async fn a_row_damaged_in_any_part_is_not_resumed() {
    let headers = header_chain_at(20, 50);
    let tip = (50, headers[49].hash());
    for byte in 0..32 {
        let dir = tempfile::tempdir().unwrap();
        let store = open(dir.path()).await;
        store.add_block_headers_sync(headers.clone()).unwrap();
        assert!(stage(&store, &headers));
        let mut hash = headers[24].hash();
        hash.0[byte] ^= 1;
        let mut tx = store.backend_for_test().begin_write().unwrap();
        let row = 25u64.to_le_bytes();
        tx.put(CANONICAL_BLOCK_HASHES, &row, &hash.encode_to_vec())
            .unwrap();
        tx.commit().unwrap();
        drop(tx);
        store.shutdown().await.unwrap();
        drop(store);
        let store = open(dir.path()).await;
        let staged = store.staged_canonical_hashes(tip.0, tip.1).unwrap();
        assert_eq!(staged, None, "byte {byte}");
    }
}

/// Rows that are not all there, or do not follow the head any more, must not be taken for a chain
/// that was checked.
#[tokio::test]
async fn damaged_or_outdated_download_rows_are_not_resumed() {
    let headers = header_chain_at(17, CRASH_BLOCKS);
    let tip = (6_000, headers[5_999].hash());
    for case in ["missing row", "other row", "bad record", "other marker"] {
        let dir = tempfile::tempdir().unwrap();
        let store = open(dir.path()).await;
        store.add_block_headers_sync(headers.clone()).unwrap();
        assert!(stage(&store, &headers[..6_000]));
        let mut tx = store.backend_for_test().begin_write().unwrap();
        let row = 3_000u64.to_le_bytes();
        match case {
            "missing row" => tx.delete(CANONICAL_BLOCK_HASHES, &row).unwrap(),
            "other row" => tx
                .put(CANONICAL_BLOCK_HASHES, &row, &tip.1.encode_to_vec())
                .unwrap(),
            "bad record" => tx
                .put(MISC_VALUES, canonical_staging::EARLY_ROWS_KEY, b"short")
                .unwrap(),
            _ => StagingMarker {
                first: 1,
                last: 6_001,
            }
            .write(tx.as_mut())
            .unwrap(),
        }
        tx.commit().unwrap();
        drop(tx);
        store.shutdown().await.unwrap();
        drop(store);

        let store = open(dir.path()).await;
        assert_eq!(
            store.staged_canonical_hashes(tip.0, tip.1).unwrap(),
            None,
            "{case}"
        );
        assert_eq!(store.staged_canonical_tip(), None, "{case}");
        assert_hidden(&store, &headers).await;
        publish_pivot(&store, &headers).await.unwrap();
        assert_eq!(canonical_rows(&store), CRASH_BLOCKS as usize, "{case}");
        for header in headers.iter().step_by(499) {
            let hash = store.get_canonical_block_hash_sync(header.number).unwrap();
            assert_eq!(hash, Some(header.hash()), "{case}");
        }
    }
}

/// A process that dies while it stages rows during the download, or while it publishes with them.
#[tokio::test]
async fn a_crash_with_rows_staged_during_a_download_never_shows_a_partial_chain() {
    let headers = header_chain(CRASH_BLOCKS);
    let base = tempfile::tempdir().unwrap();
    datadir_before_publication(base.path(), &headers).await;
    for (crash_at, published, kept) in [
        ("canonical-stage-before-write:2", false, 4_000),
        ("canonical-stage-after-write:2", false, 8_000),
        // The rows that the publication adds.
        ("canonical-stage-before-write:4", false, 12_000),
        ("canonical-stage-after-write:4", false, 0),
        ("forkchoice-before-write:1", false, 0),
        ("forkchoice-after-write:1", true, 0),
    ] {
        let dir = tempfile::tempdir().unwrap();
        copy_dir(base.path(), dir.path());
        let mut command = child("publication_child", dir.path(), crash_at);
        command.env(CRASH_EARLY, "1");
        crash_child(command, crash_at);
        let reopened = tempfile::tempdir().unwrap();
        copy_dir(dir.path(), reopened.path());
        let tip = open(reopened.path()).await.staged_canonical_tip();
        assert_eq!(tip.map_or(0, |(tip, _)| tip), kept, "{crash_at}");
        recover(
            dir.path(),
            &headers,
            published,
            &format!("early, {crash_at}"),
        )
        .await;
    }
}

/// The head moves up and back, or down, after rows were staged above it. That deletes or leaves out
/// some rows, so the publication must not take the staged ones for the whole chain.
#[tokio::test]
async fn staged_rows_are_not_reused_once_the_head_has_moved() {
    for (delay, moves, staged_from) in [(12, [5, 0], 1), (13, [5, 3], 6)] {
        let headers = header_chain_at(delay, CRASH_BLOCKS);
        let mut store = Store::new("", EngineType::InMemory).unwrap();
        store.add_initial_state(Genesis::default()).await.unwrap();
        store.add_block_headers_sync(headers.clone()).unwrap();
        let genesis = Genesis::default().get_block().hash();
        let hash = |number: u64| match number {
            0 => genesis,
            number => headers[usize::try_from(number).unwrap() - 1].hash(),
        };
        let staged = &headers[staged_from - 1..6_000];
        if staged_from == 1 {
            assert!(stage(&store, staged));
        }
        for to in moves {
            let from = store.get_latest_block_number().unwrap();
            let moved = from != to;
            let chain = (from + 1..=to).map(|number| (number, hash(number)));
            store
                .forkchoice_update(chain.collect(), to, hash(to), None, None)
                .await
                .unwrap();
            if moved {
                // Else a restart would take the rows for a complete chain.
                let key = canonical_staging::EARLY_ROWS_KEY.to_vec();
                assert_eq!(store.read(MISC_VALUES, key).unwrap(), None);
            }
            if to == 5 && staged_from == 6 {
                assert!(stage(&store, staged));
            }
        }
        let head = headers.last().unwrap();
        let chain = headers.iter().map(|h| (h.number, h.hash()));
        let above = chain.filter(|(number, _)| *number > moves[1]).collect();
        store
            .forkchoice_update(above, head.number, head.hash(), None, None)
            .await
            .unwrap();
        assert_eq!(marker(&store), None);
        assert_eq!(canonical_rows(&store), CRASH_BLOCKS as usize);
        for header in &headers {
            let stored = store.get_canonical_block_hash_sync(header.number).unwrap();
            assert_eq!(stored, Some(header.hash()), "block {}", header.number);
        }
    }
}

/// Reads and forkchoice updates go on while rows are staged.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn nothing_sees_rows_while_they_are_staged() {
    let headers = header_chain_at(14, CRASH_BLOCKS);
    let dir = tempfile::tempdir().unwrap();
    let store = open(dir.path()).await;
    store.add_block_headers_sync(headers.clone()).unwrap();
    // The first batch is staged right after a read has found that nothing is hidden.
    let (racing, batch) = (store.clone(), headers[..500].to_vec());
    let mut staged = false;
    crate::store::set_canonical_read_after_gen_hook(Some(Box::new(move || {
        if !std::mem::replace(&mut staged, true) {
            assert!(stage(&racing, &batch));
        }
    })));
    assert_eq!(store.get_canonical_block_hash_sync(400).unwrap(), None);
    crate::store::set_canonical_read_after_gen_hook(None);
    assert_eq!(canonical_rows(&store), 500);

    let done = std::sync::atomic::AtomicBool::new(false);
    std::thread::scope(|scope| {
        for reader in 0..3 {
            let (store, done) = (&store, &done);
            scope.spawn(move || {
                let mut number = reader;
                while !done.load(std::sync::atomic::Ordering::Relaxed) {
                    number = (number + 7) % CRASH_BLOCKS;
                    let block = number + 1;
                    assert_eq!(store.get_canonical_block_hash_sync(block).unwrap(), None);
                    let row = store.get_canonical_block_hash_no_cache(block).unwrap();
                    assert_eq!(row, None);
                }
            });
        }
        for _ in 0..20 {
            for batch in headers.chunks(500) {
                assert!(stage(&store, batch));
            }
        }
        done.store(true, std::sync::atomic::Ordering::Relaxed);
    });
    let genesis = Genesis::default().get_block().hash();
    let update = store.forkchoice_update(vec![], 0, genesis, None, None);
    update.await.unwrap();
    publish_with_pivot(&store, &headers).await.unwrap();
    assert_eq!(canonical_rows(&store), CRASH_BLOCKS as usize);
}

/// Another forkchoice update, such as one of a full sync that takes over, moves the head without
/// the staged rows. They stay hidden, and no more of them are written over canonical ones.
#[tokio::test]
async fn staged_rows_stay_hidden_when_another_chain_becomes_canonical() {
    let other = header_chain_at(9, CRASH_BLOCKS);
    let headers = header_chain_at(10, CRASH_BLOCKS);
    let mut store = Store::new("", EngineType::InMemory).unwrap();
    store.add_initial_state(Genesis::default()).await.unwrap();
    store.add_block_headers_sync(headers.clone()).unwrap();
    assert!(stage(&store, &other[..6_000]));
    let head = &headers[9];
    // A failed update leaves the staged rows alone.
    store
        .forkchoice_update(vec![(11, other[10].hash())], 10, head.hash(), None, None)
        .await
        .unwrap_err();
    assert_eq!(canonical_rows(&store), 6_000);
    let chain = headers[..10].iter().map(|h| (h.number, h.hash())).collect();
    store
        .forkchoice_update(chain, 10, head.hash(), None, None)
        .await
        .unwrap();
    assert!(!stage(&store, &other[6_000..6_100]));
    assert!(!stage(&store, &other[..6_100]));
    let hash = |number| store.get_canonical_block_hash_sync(number).unwrap();
    assert_eq!(hash(1), Some(headers[0].hash()));
    assert_eq!(hash(10), Some(head.hash()));
    assert_eq!(hash(11), None);
    assert_eq!(hash(6_000), None);

    // A publication from there on replaces them.
    let chain = headers[10..].iter().map(|h| (h.number, h.hash())).collect();
    let head = headers.last().unwrap();
    store
        .forkchoice_update(chain, head.number, head.hash(), None, None)
        .await
        .unwrap();
    assert_eq!(marker(&store), None);
    assert_eq!(canonical_rows(&store), CRASH_BLOCKS as usize);
    for number in [1, 11, 5_999, 6_000, 6_001, CRASH_BLOCKS] {
        let expected = headers[usize::try_from(number).unwrap() - 1].hash();
        let stored = store.get_canonical_block_hash_sync(number).unwrap();
        assert_eq!(stored, Some(expected));
    }
}

/// Startup moves the head down when block data is missing, here by more rows than a batch holds.
#[tokio::test]
async fn a_head_moved_far_down_takes_its_canonical_rows_with_it() {
    let headers = header_chain(CRASH_BLOCKS);
    let base = tempfile::tempdir().unwrap();
    datadir_before_publication(base.path(), &headers).await;
    let store = open(base.path()).await;
    publish_pivot(&store, &headers).await.unwrap();
    let mut tx = store.backend_for_test().begin_write().unwrap();
    crate::store::write_flushed_upto(tx.as_mut(), 0).unwrap();
    tx.commit().unwrap();
    drop(tx);
    store.shutdown().await.unwrap();
    drop(store);
    for crash_at in [
        "never",
        "anchor-after-write:1",
        "canonical-discard-after-write:2",
    ] {
        let dir = tempfile::tempdir().unwrap();
        copy_dir(base.path(), dir.path());
        if crash_at != "never" {
            crash(dir.path(), crash_at);
        }
        let store = open(dir.path()).await;
        assert_eq!(store.get_latest_block_number().unwrap(), 0, "{crash_at}");
        assert_eq!(canonical_rows(&store), 0, "{crash_at}");
        assert_eq!(marker(&store), None, "{crash_at}");
    }
}

/// A forkchoice update to a much lower head, also when its commit reports an error although it was
/// written.
#[tokio::test]
async fn a_rewind_larger_than_a_batch_leaves_no_canonical_rows_above_the_head() {
    for (delay, ambiguous) in [(2, false), (3, true)] {
        let headers = header_chain_at(delay, CRASH_BLOCKS);
        let mut store = Store::new("", EngineType::InMemory).unwrap();
        store.add_initial_state(Genesis::default()).await.unwrap();
        store.add_block_headers_sync(headers.clone()).unwrap();
        let chain = headers.iter().map(|h| (h.number, h.hash())).collect();
        let head = headers.last().unwrap();
        store
            .forkchoice_update(chain, head.number, head.hash(), None, None)
            .await
            .unwrap();
        assert_eq!(canonical_rows(&store), CRASH_BLOCKS as usize);

        let target = &headers[9];
        if ambiguous {
            let mut fail = canonical_staging::FAIL_AFTER_COMMIT.lock().unwrap();
            fail.push(target.hash());
        }
        store
            .forkchoice_update(vec![], target.number, target.hash(), None, None)
            .await
            .unwrap();
        assert_eq!(store.get_latest_block_number().unwrap(), 10);
        assert_eq!(canonical_rows(&store), 10, "ambiguous {ambiguous}");
        assert_eq!(marker(&store), None);
        for number in [11, 5_000, CRASH_BLOCKS] {
            assert_eq!(store.get_canonical_block_hash_sync(number).unwrap(), None);
        }
    }
}

#[test]
fn staging_markers_are_checked_and_end_at_any_height() {
    let store = Store::new("", EngineType::InMemory).unwrap();
    let backend = store.backend_for_test().as_ref();
    let put = |first: u64, last: u64| {
        let mut tx = backend.begin_write().unwrap();
        let marker = [first.to_be_bytes(), last.to_be_bytes()].concat();
        tx.put(
            MISC_VALUES,
            canonical_staging::CANONICAL_STAGING_KEY,
            &marker,
        )
        .unwrap();
        tx.put(CANONICAL_BLOCK_HASHES, &u64::MAX.to_le_bytes(), b"stale")
            .unwrap();
        tx.commit().unwrap();
    };
    put(u64::MAX - 7_000, u64::MAX);
    assert_eq!(canonical_staging::discard(backend).unwrap(), 7_001);
    assert_eq!(canonical_rows(&store), 0);
    assert_eq!(marker(&store), None);
    let mut tx = backend.begin_write().unwrap();
    let head = crate::store::chain_data_key(crate::utils::ChainDataIndex::LatestBlockNumber);
    tx.put(CHAIN_DATA, &head, &u64::MAX.to_le_bytes()).unwrap();
    tx.commit().unwrap();
    put(u64::MAX - 3, u64::MAX);
    assert_eq!(canonical_staging::discard(backend).unwrap(), 0);
    assert_eq!(canonical_rows(&store), 1, "the head's own row");
    put(8, 7);
    assert!(canonical_staging::discard(backend).is_err());
}

/// The commit that moves the head at startup reports an error although it was written. The store
/// must not go on with the old rows and caches, and a restart repairs it.
#[tokio::test]
async fn an_unclear_commit_of_the_startup_head_stops_the_store() {
    let headers = header_chain_at(11, CRASH_BLOCKS);
    let dir = tempfile::tempdir().unwrap();
    let store = open(dir.path()).await;
    store.add_block_headers_sync(headers.clone()).unwrap();
    publish_pivot(&store, &headers).await.unwrap();
    let latest = CRASH_BLOCKS + 7_001;
    let mut tx = store.backend_for_test().begin_write().unwrap();
    for number in CRASH_BLOCKS + 1..=latest {
        let hash = H256::from_low_u64_be(number).encode_to_vec();
        tx.put(CANONICAL_BLOCK_HASHES, &number.to_le_bytes(), &hash)
            .unwrap();
    }
    let head = crate::store::chain_data_key(crate::utils::ChainDataIndex::LatestBlockNumber);
    tx.put(CHAIN_DATA, &head, &latest.to_le_bytes()).unwrap();
    tx.commit().unwrap();
    drop(tx);

    crate::store::FAIL_AFTER_STARTUP_COMMIT.with(|fail| fail.set(true));
    store.reconcile_v2_head_on_startup(true).unwrap_err();
    store.reconcile_v2_head_on_startup(true).unwrap_err();
    store.get_canonical_block_hash_sync(latest).unwrap_err();
    store.check_writes_determinate().unwrap_err();
    drop(store);

    let store = open(dir.path()).await;
    store.reconcile_v2_head_on_startup(true).unwrap();
    assert_eq!(store.get_latest_block_number().unwrap(), CRASH_BLOCKS);
    assert_eq!(canonical_rows(&store), CRASH_BLOCKS as usize);
    assert_eq!(marker(&store), None);
}

/// Startup finds the chain history far ahead of EthrexDB, without the blocks to catch up.
#[tokio::test]
async fn reconciling_far_down_deletes_the_rows_or_stops_the_store() {
    for (ahead, fails) in [(7_001, false), (7_002, true)] {
        let headers = header_chain(CRASH_BLOCKS);
        let dir = tempfile::tempdir().unwrap();
        let store = open(dir.path()).await;
        store.add_block_headers_sync(headers.clone()).unwrap();
        publish_pivot(&store, &headers).await.unwrap();
        let latest = CRASH_BLOCKS + ahead;
        let mut tx = store.backend_for_test().begin_write().unwrap();
        for number in CRASH_BLOCKS + 1..=latest {
            let hash = H256::from_low_u64_be(number).encode_to_vec();
            tx.put(CANONICAL_BLOCK_HASHES, &number.to_le_bytes(), &hash)
                .unwrap();
        }
        let head = crate::store::chain_data_key(crate::utils::ChainDataIndex::LatestBlockNumber);
        tx.put(CHAIN_DATA, &head, &latest.to_le_bytes()).unwrap();
        tx.commit().unwrap();
        drop(tx);

        if fails {
            canonical_staging::FAIL_DISCARD_TO
                .lock()
                .unwrap()
                .push(latest);
        }
        let reconciled = store.reconcile_v2_head_on_startup(true);
        assert_eq!(reconciled.is_err(), fails, "{reconciled:?}");
        if fails {
            // Not even a repetition, which finds both heads equal, may go on with the old rows.
            store.reconcile_v2_head_on_startup(true).unwrap_err();
            store.get_canonical_block_hash_sync(latest).unwrap_err();
            canonical_staging::FAIL_DISCARD_TO
                .lock()
                .unwrap()
                .retain(|last| *last != latest);
        }
        drop(store);
        let store = Store::new(dir.path(), EngineType::EthrexDbPureRust).unwrap();
        assert_eq!(canonical_rows(&store), CRASH_BLOCKS as usize);
        assert_eq!(marker(&store), None);
        let head = store.read(CHAIN_DATA, head).unwrap().unwrap();
        assert_eq!(head, CRASH_BLOCKS.to_le_bytes());
    }
}

/// Stages the canonical rows of Mainnet, then publishes them or deletes them as startup does after
/// a crash right before the head would have moved.
#[test]
#[ignore = "benchmark"]
fn bench_mainnet_publication() {
    let blocks = env("HISTORY_BENCH_BLOCKS", 26_600_000);
    let head_key = crate::store::chain_data_key(crate::utils::ChainDataIndex::LatestBlockNumber);
    for publish in [true, false] {
        let dir = tempfile::tempdir().unwrap();
        let db = EthrexDbChainHistory::open(dir.path(), 32 << 20).unwrap();
        let mut tx = db.begin_write().unwrap();
        tx.put(CHAIN_DATA, &head_key, &0u64.to_le_bytes()).unwrap();
        tx.commit().unwrap();
        // A write batch keeps the directory locked.
        drop(tx);
        let start_written = bytes_written();
        let started = Instant::now();
        let mut seed = 2026;
        let rows = (1..=blocks).map(|number| (number, random_hash(&mut seed)));
        canonical_staging::stage(&db, rows).unwrap();
        let written = bytes_written() - start_written;
        println!(
            "staged {blocks} rows in {:.1} s, {:.2} bytes written per byte",
            started.elapsed().as_secs_f64(),
            written as f64 / (blocks * 41) as f64
        );
        let started = Instant::now();
        if publish {
            let mut tx = db.begin_write().unwrap();
            canonical_staging::publish(tx.as_mut()).unwrap();
            tx.put(CHAIN_DATA, &head_key, &blocks.to_le_bytes())
                .unwrap();
            tx.commit().unwrap();
            db.sync_wal().unwrap();
            println!("moved the head in {:.3} s", started.elapsed().as_secs_f64());
        } else {
            assert_eq!(canonical_staging::discard(&db).unwrap(), blocks);
            println!(
                "deleted the rows in {:.1} s",
                started.elapsed().as_secs_f64()
            );
        }
        let started = Instant::now();
        drop(db);
        let db = EthrexDbChainHistory::open(dir.path(), 32 << 20).unwrap();
        println!("reopened in {:.3} s", started.elapsed().as_secs_f64());
        let view = db.begin_read().unwrap();
        let mut seed = 2026;
        for number in 1..=blocks {
            let hash = random_hash(&mut seed);
            if number % 9_973 == 0 {
                let row = view
                    .get(CANONICAL_BLOCK_HASHES, &number.to_le_bytes())
                    .unwrap();
                assert_eq!(row, publish.then(|| hash.encode_to_vec()));
            }
        }
    }
}

/// After a repack all but the newest headers are in one compact file. The node reads the chain,
/// a second repack keeps the file, and a start can move the head to before all of its blocks.
#[cfg(feature = "ethrexdb")]
#[tokio::test]
async fn a_repacked_chain_has_compact_headers() {
    use crate::integrity::{IntegrityOptions, check_history_read_only};
    use crate::repack::{PageFill, repack_datadir};

    fn compact_files(dir: &Path) -> usize {
        let files = std::fs::read_dir(dir.join(crate::CHAIN_HISTORY_SUBDIR)).unwrap();
        files
            .filter(|file| {
                let bytes = std::fs::read(file.as_ref().unwrap().path()).unwrap();
                bytes.len() > 80 && bytes[bytes.len() - 80..].starts_with(b"EDBA")
            })
            .count()
    }
    fn check(store: &Store, headers: &[BlockHeader], canonical: usize) {
        for (at, header) in headers.iter().enumerate() {
            let (number, hash) = (header.number, header.hash());
            let by_hash = store.get_block_header_by_hash(hash).unwrap();
            assert_eq!(by_hash.as_ref(), Some(header));
            assert_eq!(store.get_block_number_sync(hash).unwrap(), Some(number));
            let expected = (at < canonical).then_some(hash);
            let stored = store.get_canonical_block_hash_sync(number).unwrap();
            assert_eq!(stored, expected, "block {number}");
        }
        assert_eq!(canonical_rows(store), canonical);
    }

    let headers = header_chain(CRASH_BLOCKS);
    let dir = tempfile::tempdir().unwrap();
    let [src, dst, again] = ["src", "dst", "again"].map(|name| dir.path().join(name));
    datadir_before_publication(&src, &headers).await;
    let store = open(&src).await;
    publish_pivot(&store, &headers).await.unwrap();
    store.shutdown().await.unwrap();
    drop(store);

    repack_datadir(&src, &dst, PageFill::default()).unwrap();
    assert_eq!((compact_files(&src), compact_files(&dst)), (0, 1));
    let report = check_history_read_only(&dst, &IntegrityOptions::default()).unwrap();
    assert!(report.is_consistent(), "{report}");

    let all = headers.len();
    repack_datadir(&dst, &again, PageFill::default()).unwrap();
    assert_eq!(compact_files(&again), 1);
    check(&open(&again).await, &headers, all);
    let store = open(&dst).await;
    check(&store, &headers, all);
    let mut tx = store.backend_for_test().begin_write().unwrap();
    crate::store::write_flushed_upto(tx.as_mut(), 0).unwrap();
    tx.commit().unwrap();
    drop(tx);
    store.shutdown().await.unwrap();
    drop(store);
    // This start moves the head back to genesis.
    for _ in 0..2 {
        let store = open(&dst).await;
        assert_eq!(store.get_latest_block_number().unwrap(), 0);
        check(&store, &headers, 0);
        store.shutdown().await.unwrap();
    }
}
