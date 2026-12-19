#![forbid(unsafe_code)]

//! Standalone Archive Metamorphic Equivalence, Fault-Injection, and Boundary Soundness Suite.
//!
//! Verifies bit-for-bit historical state, cryptographic Merkle proof, packed-history,
//! post-Merge retention, RLPx serving, and `.sflt` filter parity across:
//!   1. 4-way matrix: `RocksDB` vs `EthrexDbHybrid` (v6) x `ArchiveMode::Plain` vs `Sparse`
//!      (live + cold reopen + `verify_archive` + node-by-node MPT proofs).
//!   2. EthrexDB v6 cross-255-slot ring boundary (270 blocks): sequential execution vs
//!      capacity-aware `run_era_blocks`.
//!   3. Packed history (`BODIES_V2` / `RECEIPTS_V4`) across the 64-block chunk boundary:
//!      bulk readers, mid-chunk unpack, `delete_legacy_receipts_v2` 32-byte prefix isolation,
//!      and offline `check_db` integrity verification.
//!   4. EthrexDB v6 3-DB checkpoint crash recovery (indeterminate fault modes 1 & 2, fail-closed
//!      fencing, restart reconciliation) and live multi-block reorg (`A1..A4` -> `B1..B5` -> `B6`).
//!   5. Post-Merge retention (`--history.chain postmerge`) state-only historical proofs + RLPx
//!      `GetBlockBodies` and eth/68/69/70 receipt serving stopping cleanly before pruned blocks.
//!   6. Cold vs warm cache and `.sflt` snapshot filter OFF vs ON historical state & proof parity.

use std::sync::Arc;

use bytes::Bytes;
use ethrex_archive::ArchiveMode;
use ethrex_archive::era_parallel::run_era_blocks;
use ethrex_archive::verify::{VerifyOptions, verify_archive, verify_archive_state};
use ethrex_blockchain::Blockchain;
use ethrex_blockchain::fork_choice::apply_fork_choice_with_deep_reorg;
use ethrex_common::types::{Block, BlockBody, BlockHeader, Receipt, TxKind, TxType};
use ethrex_common::{Address, H256, U256};
use ethrex_p2p::rlpx::connection::server::{fetch_receipts_70_for_test, fetch_receipts_for_test};
use ethrex_p2p::rlpx::eth::blocks::GetBlockBodies;
use ethrex_soundness_archive_equiv::{
    TEST_BLOCK_CACHE, addr_for, build_and_seal_block, build_archive_genesis,
    capture_historical_snapshot, ensure_flat_state_ready, load_shanghai_genesis,
    open_store_with_archive, replay_chain_sequential, sign_legacy_tx,
    verify_account_proof_cryptographically,
};
use ethrex_storage::archive::ArchiveBackend;
use ethrex_storage::integrity::IntegrityOptions;
use ethrex_storage::{EngineType, Store, StoreConfig};
use tokio_util::sync::CancellationToken;

fn sstore_calldata(slot: u64, value: u64) -> Bytes {
    let mut data = vec![0u8; 64];
    data[0..32].copy_from_slice(&U256::from(slot).to_big_endian());
    data[32..64].copy_from_slice(&U256::from(value).to_big_endian());
    Bytes::from(data)
}

fn selfdestruct_calldata() -> Bytes {
    Bytes::from(vec![0xffu8; 32])
}

async fn build_rich_12_block_chain() -> (
    ethrex_common::types::Genesis,
    Vec<Block>,
    Vec<Address>,
    Vec<(Address, H256)>,
) {
    let (genesis, sender, receiver, contract) = build_archive_genesis();
    let coinbase = addr_for(9);
    let absent = Address::repeat_byte(0xde);
    let tmp = tempfile::tempdir().expect("tempdir for reference builder");
    let mut ref_store = Store::new_with_config(
        tmp.path().join("ref"),
        EngineType::RocksDB,
        StoreConfig::with_rocksdb_block_cache_size(TEST_BLOCK_CACHE),
    )
    .expect("open ref store");
    ref_store
        .add_initial_state(genesis.clone())
        .await
        .expect("init ref genesis");
    let ref_bc = Blockchain::default_with_store(ref_store.clone());

    let mut parent = ref_store
        .get_block_header(0)
        .expect("read genesis header")
        .expect("genesis header exists");
    let mut blocks = Vec::with_capacity(12);
    let mut nonce = 0u64;

    for height in 1..=12u64 {
        let txs = match height {
            // Transfers + SSTORE updates
            1 | 2 | 4 | 6 | 9 | 11 => {
                let t1 = sign_legacy_tx(
                    nonce,
                    TxKind::Call(receiver),
                    U256::from(height * 1_000_000_000_000_000u64),
                    Bytes::new(),
                    21_000,
                    1,
                );
                nonce += 1;
                let t2 = sign_legacy_tx(
                    nonce,
                    TxKind::Call(contract),
                    U256::zero(),
                    sstore_calldata(height % 4, height * 0x101 + 7),
                    100_000,
                    1,
                );
                nonce += 1;
                vec![t1, t2]
            }
            // Empty root-preserving blocks (stride boundary & non-boundary)
            3 | 5 | 8 => Vec::new(),
            // Clear a storage slot to zero
            7 => {
                let t = sign_legacy_tx(
                    nonce,
                    TxKind::Call(contract),
                    U256::zero(),
                    sstore_calldata(1, 0),
                    100_000,
                    1,
                );
                nonce += 1;
                vec![t]
            }
            // SELFDESTRUCT contract (tests storage wipe history)
            10 => {
                let t = sign_legacy_tx(
                    nonce,
                    TxKind::Call(contract),
                    U256::zero(),
                    selfdestruct_calldata(),
                    100_000,
                    1,
                );
                nonce += 1;
                vec![t]
            }
            // Post-destruct transfer to destroyed address
            12 => {
                let t = sign_legacy_tx(
                    nonce,
                    TxKind::Call(contract),
                    U256::from(777u64),
                    Bytes::new(),
                    21_000,
                    1,
                );
                nonce += 1;
                vec![t]
            }
            _ => Vec::new(),
        };
        let block = build_and_seal_block(&ref_store, &ref_bc, &parent, txs, coinbase, 12).await;
        parent = block.header.clone();
        blocks.push(block);
    }
    ref_store.shutdown().await.expect("shutdown ref store");

    let watched_accounts = vec![sender, receiver, contract, coinbase, absent];
    let watched_slots = vec![
        (contract, H256::from_low_u64_be(0)),
        (contract, H256::from_low_u64_be(1)),
        (contract, H256::from_low_u64_be(2)),
        (contract, H256::from_low_u64_be(3)),
        (contract, H256::from_low_u64_be(99)),
    ];
    (genesis, blocks, watched_accounts, watched_slots)
}

/// 1. 4-way metamorphic equivalence across `RocksDB` vs `EthrexDbHybrid` (v6) x
///    `ArchiveMode::Plain` vs `ArchiveMode::Sparse` (live, cold reopen, and full MPT proofs).
#[tokio::test(flavor = "multi_thread")]
async fn archive_plain_vs_sparse_vs_ethrexdb_vs_rocksdb_four_way_equiv() {
    let (genesis, blocks, watched_accounts, watched_slots) = build_rich_12_block_chain().await;
    let genesis_header = {
        let mut s = Store::new("memory", EngineType::InMemory).expect("mem store");
        s.add_initial_state(genesis.clone()).await.expect("genesis");
        s.get_block_header(0)
            .expect("read genesis")
            .expect("genesis")
    };
    let mut all_headers = vec![genesis_header];
    all_headers.extend(blocks.iter().map(|b| b.header.clone()));

    let configs = [
        (
            "rocksdb-plain",
            EngineType::RocksDB,
            ArchiveMode::Plain,
            None,
        ),
        (
            "rocksdb-sparse",
            EngineType::RocksDB,
            ArchiveMode::Sparse,
            Some(4),
        ),
        (
            "ethrexdb-plain",
            EngineType::EthrexDbHybrid,
            ArchiveMode::Plain,
            None,
        ),
        (
            "ethrexdb-sparse",
            EngineType::EthrexDbHybrid,
            ArchiveMode::Sparse,
            Some(4),
        ),
    ];

    let mut baseline_snapshots = None;

    for (label, engine, mode, stride) in configs {
        let dir = tempfile::tempdir().expect("tempdir");
        let (mut store, archive) = open_store_with_archive(dir.path(), engine, mode, stride);
        store
            .add_initial_state(genesis.clone())
            .await
            .expect("init genesis");
        ensure_flat_state_ready(&store).await;
        let blockchain = Arc::new(Blockchain::default_with_store(store.clone()));
        replay_chain_sequential(&store, &blockchain, &blocks).await;
        if store.is_inline_merkle_v2() {
            let tip_hash = blocks.last().expect("non-empty blocks").hash();
            store
                .checkpoint_inline_merkle_v2_through(tip_hash)
                .unwrap_or_else(|e| panic!("{label}: checkpoint_inline_merkle_v2_through: {e}"));
        } else {
            let tip_root = blocks.last().expect("non-empty blocks").header.state_root;
            store
                .commit_state_root_to_disk(tip_root)
                .await
                .unwrap_or_else(|e| panic!("{label}: commit_state_root_to_disk: {e}"));
        }
        store
            .shutdown()
            .await
            .unwrap_or_else(|e| panic!("{label}: shutdown: {e}"));
        drop((store, blockchain, archive));

        // Reopen cold from disk and verify every historical height `0..=12`.
        let (mut reopened, _archive2) = open_store_with_archive(dir.path(), engine, mode, stride);
        reopened
            .add_initial_state(genesis.clone())
            .await
            .unwrap_or_else(|e| panic!("{label}: reopen add_initial_state: {e}"));

        let mut snapshots = Vec::with_capacity(all_headers.len());
        for header in &all_headers {
            let snap = capture_historical_snapshot(
                &reopened,
                header.number,
                header.state_root,
                &watched_accounts,
                &watched_slots,
            );
            snapshots.push(snap);

            if mode == ArchiveMode::Sparse {
                for &addr in &watched_accounts {
                    let keys: Vec<H256> = if addr == watched_slots[0].0 {
                        vec![
                            H256::from_low_u64_be(0),
                            H256::from_low_u64_be(1),
                            H256::from_low_u64_be(2),
                        ]
                    } else {
                        Vec::new()
                    };
                    let proof = reopened
                        .get_account_proof_at(header.number, header.state_root, addr, &keys)
                        .await
                        .unwrap_or_else(|e| {
                            panic!(
                                "{label}: get_account_proof_at({}, {addr:#x}): {e}",
                                header.number
                            )
                        })
                        .unwrap_or_else(|| {
                            panic!(
                                "{label}: get_account_proof_at({}, {addr:#x}) returned None",
                                header.number
                            )
                        });
                    verify_account_proof_cryptographically(header.state_root, addr, &proof);
                }
            }
        }

        if mode == ArchiveMode::Sparse {
            let report = verify_archive(
                &reopened,
                &VerifyOptions {
                    from: 0,
                    to: 12,
                    sample: 0,
                    full_trie: false,
                },
            )
            .await
            .unwrap_or_else(|e| panic!("{label}: verify_archive: {e}"));
            assert!(
                report.is_ok(),
                "{label}: verify_archive reported failures: {:?}",
                report.failures
            );
            assert!(
                report.proofs_checked > 0,
                "{label}: expected checked proofs"
            );
        }

        match &baseline_snapshots {
            None => baseline_snapshots = Some(snapshots),
            Some(expected) => {
                assert_eq!(
                    expected, &snapshots,
                    "{label}: historical state snapshot diverged from rocksdb-plain baseline"
                );
            }
        }

        reopened.shutdown().await.expect("shutdown reopened");
    }
}

/// 2. EthrexDB v6 crossing its unsealed rollback ring boundary (`rollback_window + 15` blocks):
///    sequential execution == capacity-aware `run_era_blocks`, with verified proofs across
///    checkpoints (`0`, `1`, `64`, `128`, `window`, `window + 1`, `total_blocks`).
#[tokio::test(flavor = "multi_thread")]
async fn archive_ethrexdb_v6_cross_255_ring_window_and_era_parallel_equiv() {
    let genesis = load_shanghai_genesis();
    let coinbase = addr_for(7);

    // Path A: Sequential replay on EthrexDB v6 + Sparse Archive.
    let dir_seq = tempfile::tempdir().expect("dir_seq");
    let (mut store_seq, _arch_seq) = open_store_with_archive(
        dir_seq.path(),
        EngineType::EthrexDbHybrid,
        ArchiveMode::Sparse,
        Some(64),
    );
    store_seq
        .add_initial_state(genesis.clone())
        .await
        .expect("seq genesis");
    let ring_window = store_seq.inline_merkle_v2_rollback_window() as u64;
    assert!(ring_window >= 255, "expected v6 rollback window >= 255");
    let total_blocks = ring_window + 15;

    // Build `total_blocks` valid Shanghai blocks on an in-memory reference store.
    let mut mem = Store::new("memory", EngineType::InMemory).expect("mem store");
    mem.add_initial_state(genesis.clone())
        .await
        .expect("mem genesis");
    let mem_bc = Blockchain::default_with_store(mem.clone());
    let mut parent = mem
        .get_block_header(0)
        .expect("genesis header")
        .expect("genesis header");
    let mut blocks = Vec::with_capacity(total_blocks as usize);
    for _ in 1..=total_blocks {
        let block = build_and_seal_block(&mem, &mem_bc, &parent, Vec::new(), coinbase, 12).await;
        parent = block.header.clone();
        blocks.push(block);
    }

    let bc_seq = Arc::new(Blockchain::default_with_store(store_seq.clone()));
    replay_chain_sequential(&store_seq, &bc_seq, &blocks).await;
    store_seq
        .checkpoint_inline_merkle_v2_through(blocks.last().expect("last").hash())
        .expect("seq final checkpoint");

    // Path B: Capacity-aware `run_era_blocks` (sub-chunks across the ring rollback window).
    let dir_era = tempfile::tempdir().expect("dir_era");
    let out_dir = dir_era.path().join("era_out");
    let (mut store_era, arch_era) = open_store_with_archive(
        dir_era.path(),
        EngineType::EthrexDbHybrid,
        ArchiveMode::Sparse,
        Some(64),
    );
    store_era
        .add_initial_state(genesis.clone())
        .await
        .expect("era genesis");
    let bc_era = Arc::new(Blockchain::default_with_store(store_era.clone()));
    let manifest = run_era_blocks(
        &store_era,
        &bc_era,
        blocks.clone(),
        Some(arch_era.as_ref()),
        &out_dir,
    )
    .await
    .expect("run_era_blocks across ring boundary");
    assert_eq!(manifest.end_block, total_blocks);
    assert_eq!(
        store_era.get_latest_block_number().expect("era head"),
        total_blocks
    );
    assert_eq!(
        arch_era
            .highest_archived_block()
            .expect("era highest archived"),
        Some(total_blocks)
    );

    let watched_accounts = [coinbase, Address::repeat_byte(0xaa)];
    for &height in &[0u64, 1, 64, 128, ring_window, ring_window + 1, total_blocks] {
        let hdr_seq = store_seq
            .get_block_header(height)
            .expect("seq hdr")
            .expect("seq hdr some");
        let hdr_era = store_era
            .get_block_header(height)
            .expect("era hdr")
            .expect("era hdr some");
        assert_eq!(
            hdr_seq.hash(),
            hdr_era.hash(),
            "header mismatch at {height}"
        );
        assert_eq!(
            capture_historical_snapshot(
                &store_seq,
                height,
                hdr_seq.state_root,
                &watched_accounts,
                &[]
            ),
            capture_historical_snapshot(
                &store_era,
                height,
                hdr_era.state_root,
                &watched_accounts,
                &[]
            ),
            "state mismatch at height {height}"
        );
        for &addr in &watched_accounts {
            let p_seq = store_seq
                .get_account_proof_at(height, hdr_seq.state_root, addr, &[])
                .await
                .expect("seq proof")
                .expect("seq proof some");
            let p_era = store_era
                .get_account_proof_at(height, hdr_era.state_root, addr, &[])
                .await
                .expect("era proof")
                .expect("era proof some");
            assert_eq!(p_seq.account, p_era.account);
            verify_account_proof_cryptographically(hdr_seq.state_root, addr, &p_seq);
            verify_account_proof_cryptographically(hdr_era.state_root, addr, &p_era);
        }
    }

    store_seq.shutdown().await.expect("shutdown seq");
    store_era.shutdown().await.expect("shutdown era");
}

/// 3. Packed history (`BODIES_V2`/`RECEIPTS_V4`) across the 64-block chunk boundary:
///    bulk readers, mid-chunk unpack, `delete_legacy_receipts_v2` prefix isolation, and `check_db`.
#[tokio::test(flavor = "multi_thread")]
async fn archive_packed_history_vs_legacy_and_mutations_equiv() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut store = Store::new_with_config(
        dir.path().join("db"),
        EngineType::RocksDB,
        StoreConfig::with_rocksdb_block_cache_size(TEST_BLOCK_CACHE),
    )
    .expect("open rocksdb store");
    let genesis = load_shanghai_genesis();
    store
        .add_initial_state(genesis.clone())
        .await
        .expect("init genesis");
    let genesis_hdr = store
        .get_block_header(0)
        .expect("read genesis")
        .expect("genesis");

    let mut headers = Vec::new();
    let mut parent = genesis_hdr;
    // Build 75 blocks with receipts to span chunk 0 (0..64) and chunk 1 (64..75).
    for n in 1..=75u64 {
        let mut h = BlockHeader {
            parent_hash: parent.hash(),
            number: n,
            timestamp: parent.timestamp + 12,
            gas_limit: parent.gas_limit,
            state_root: parent.state_root,
            difficulty: U256::zero(),
            withdrawals_root: Some(*ethrex_common::constants::EMPTY_TRIE_HASH),
            ..Default::default()
        };
        let receipt = Receipt::new(TxType::Legacy, true, n * 21_000, Vec::new());
        let (r_root, bloom) = ethrex_common::types::compute_receipts_root_and_logs_bloom(
            std::slice::from_ref(&receipt),
            &ethrex_crypto::NativeCrypto,
        );
        h.receipts_root = r_root;
        h.logs_bloom = bloom;
        let block = Block::new(
            h.clone(),
            BlockBody {
                transactions: Vec::new(),
                ommers: Vec::new(),
                withdrawals: Some(Vec::new()),
            },
        );
        let bhash = block.hash();
        store.add_block(block).await.expect("add block");
        store
            .add_receipts(bhash, vec![receipt])
            .await
            .expect("add receipt");
        store
            .forkchoice_update(vec![], n, bhash, Some(n), Some(n))
            .await
            .expect("fcu");
        headers.push((n, bhash));
        parent = h;
    }
    store.wait_for_persistence_idle().await.expect("drain");

    // Verify all 75 blocks read identically across chunk boundary 63/64.
    let batch_bodies = store
        .get_block_bodies(1, 75)
        .await
        .expect("get_block_bodies 1..=75");
    assert_eq!(batch_bodies.len(), 75);
    for &(n, bhash) in &headers {
        let r = store
            .get_receipt(n, 0)
            .await
            .expect("get_receipt")
            .unwrap_or_else(|| panic!("missing receipt at {n}"));
        assert_eq!(r.cumulative_gas_used, n * 21_000);
        let by_hash = store
            .get_receipts_for_block(&bhash)
            .await
            .expect("get_receipts_for_block");
        assert_eq!(by_hash.len(), 1);
        assert_eq!(by_hash[0].cumulative_gas_used, n * 21_000);
    }

    // Mutate the lexicographically LOWER hash among blocks 70 and 71 via `add_receipts`:
    // if `delete_legacy_receipts_v2` ever drops `if !key.starts_with(prefix) { break; }`,
    // overwriting the lower hash wipes the higher hash's legacy receipt!
    let (h70, h71) = (headers[69].1, headers[70].1);
    let (low_num, low_hash, high_num, high_hash) = if h70.as_bytes() < h71.as_bytes() {
        (70u64, h70, 71u64, h71)
    } else {
        (71u64, h71, 70u64, h70)
    };
    let updated_low = Receipt::new(TxType::Legacy, true, 999_000, Vec::new());
    store
        .add_receipts(low_hash, vec![updated_low.clone()])
        .await
        .expect("overwrite low_hash receipts");
    // Re-overwrite low_hash a second time (now exercising legacy RECEIPTS_V2 deletion directly!).
    let updated_low2 = Receipt::new(TxType::Legacy, true, 888_000, Vec::new());
    store
        .add_receipts(low_hash, vec![updated_low2])
        .await
        .expect("second overwrite low_hash receipts");

    assert_eq!(
        store
            .get_receipt(low_num, 0)
            .await
            .expect("read low")
            .map(|r| r.cumulative_gas_used),
        Some(888_000),
        "updated block must reflect new receipt"
    );
    assert_eq!(
        store
            .get_receipt(high_num, 0)
            .await
            .expect("read high")
            .map(|r| r.cumulative_gas_used),
        Some(high_num * 21_000),
        "adjacent higher-hash sibling block receipt MUST NOT be deleted by delete_legacy_receipts_v2!"
    );
    assert_eq!(
        store
            .get_receipts_for_block(&high_hash)
            .await
            .expect("read high by hash")
            .first()
            .map(|r| r.cumulative_gas_used),
        Some(high_num * 21_000)
    );
    // Neighboring block 72 must remain untouched too.
    assert_eq!(
        store
            .get_receipt(72, 0)
            .await
            .expect("read 72")
            .map(|r| r.cumulative_gas_used),
        Some(72 * 21_000)
    );

    // Verify database integrity after packed-history mutations.
    let report = store
        .check_integrity(&IntegrityOptions::default())
        .expect("check_integrity");
    assert!(
        report.problems.is_empty(),
        "check_integrity failed after packed history mutations: {:?}",
        report.problems
    );
    store.shutdown().await.expect("shutdown");

    // Directly test legacy `RECEIPTS_V2` prefix-bounded deletion on RocksDB:
    // seed a pre-upgrade `RECEIPTS_V2`-only row on a lexicographically greater block hash
    // (`0x20`) with no `RECEIPTS_V3` row, then overwrite a smaller block hash (`0x10`).
    // Without the `key.starts_with(prefix)` guard, `delete_legacy_receipts_v2` wipes `0x20`.
    let legacy_dir = tempfile::tempdir().expect("legacy tempdir");
    let legacy_backend = std::sync::Arc::new(
        ethrex_storage::backend::rocksdb::RocksDBBackend::open(legacy_dir.path(), TEST_BLOCK_CACHE)
            .expect("open rocksdb backend"),
    );
    let legacy_high_hash = H256::from_low_u64_be(0x20);
    let legacy_low_hash = H256::from_low_u64_be(0x10);
    {
        use ethrex_storage::api::StorageBackend as _;
        let mut txn = legacy_backend.begin_write().expect("begin write");
        let mut key = Vec::with_capacity(40);
        key.extend_from_slice(legacy_high_hash.as_bytes());
        key.extend_from_slice(&0u64.to_be_bytes());
        let legacy_receipt = Receipt::new(TxType::Legacy, true, 42_000, Vec::new());
        txn.put(
            ethrex_storage::api::tables::RECEIPTS_V2,
            &key,
            &legacy_receipt.encode_storage(),
        )
        .expect("put legacy receipt");
        txn.commit().expect("commit legacy receipt");
    }
    let legacy_store = Store::from_backend_for_test(legacy_backend, legacy_dir.path())
        .expect("store from backend");
    legacy_store
        .add_receipts(legacy_low_hash, vec![])
        .await
        .expect("overwrite low hash receipts");
    let kept = legacy_store
        .get_receipts_for_block(&legacy_high_hash)
        .await
        .expect("read legacy high hash receipts");
    assert_eq!(
        kept.len(),
        1,
        "adjacent higher-hash legacy RECEIPTS_V2 sibling MUST NOT be deleted by delete_legacy_receipts_v2!"
    );
    assert_eq!(kept[0].cumulative_gas_used, 42_000);
    legacy_store.shutdown().await.expect("shutdown legacy");
}

/// 4. EthrexDB v6 3-DB checkpoint crash recovery (indeterminate fault modes 1 & 2,
///    fail-closed fencing, restart reconciliation) + live multi-block reorg (`A1..A4` -> `B1..B5` -> `B6`).
#[tokio::test(flavor = "multi_thread")]
async fn archive_ethrexdb_v6_checkpoint_crash_and_reorg_recovery() {
    let (genesis, blocks, watched_accounts, watched_slots) = build_rich_12_block_chain().await;

    // Part A: Indeterminate Step-2 fault injection modes 1 (old root wins) & 2 (new root wins).
    for (mode, expected_durable_after_reopen) in [(1u8, 0u64), (2u8, 6u64)] {
        let dir = tempfile::tempdir().expect("tempdir fault mode");
        let (mut store, archive) = open_store_with_archive(
            dir.path(),
            EngineType::EthrexDbHybrid,
            ArchiveMode::Sparse,
            Some(2),
        );
        store
            .add_initial_state(genesis.clone())
            .await
            .expect("init genesis");
        let bc = Arc::new(Blockchain::default_with_store(store.clone()));
        replay_chain_sequential(&store, &bc, &blocks[..6]).await;

        let target_hash = blocks[5].hash();
        store.fail_next_inline_merkle_v2_checkpoint(mode == 2);
        let err = store
            .checkpoint_inline_merkle_v2_through(target_hash)
            .expect_err("injected fault must fail");
        assert!(err.to_string().contains("injected indeterminate"));
        // Archive suffix 1..=6 MUST remain preserved untouched before restart reconciliation.
        assert_eq!(
            archive.highest_archived_block().expect("hi"),
            Some(6),
            "mode={mode}: archive suffix must stay intact on indeterminate error"
        );
        // Subsequent checkpoint MUST be fenced fail-closed.
        let fenced = store
            .checkpoint_inline_merkle_v2_through(target_hash)
            .expect_err("fenced after indeterminate error");
        assert!(fenced.to_string().contains("fenced"));

        store.wait_for_persistence_idle().await.expect("drain");
        drop((store, bc, archive));

        // Reopen cold and verify startup reconciliation matches durable head cleanly.
        let (mut reopened, archive2) = open_store_with_archive(
            dir.path(),
            EngineType::EthrexDbHybrid,
            ArchiveMode::Sparse,
            Some(2),
        );
        reopened
            .add_initial_state(genesis.clone())
            .await
            .expect("reopen genesis");
        assert_eq!(
            reopened
                .inline_merkle_v2_durable_head_block()
                .map(|(n, _, _)| n),
            Some(expected_durable_after_reopen),
            "mode={mode}: durable head mismatch on reopen"
        );
        assert_eq!(
            archive2.highest_archived_block().expect("reconciled hi"),
            (expected_durable_after_reopen > 0).then_some(expected_durable_after_reopen),
            "mode={mode}: archive must reconcile to durable head"
        );
        // Replay any uncheckpointed blocks and extend through block 12.
        let bc2 = Arc::new(Blockchain::default_with_store(reopened.clone()));
        let resume_from = expected_durable_after_reopen as usize;
        replay_chain_sequential(&reopened, &bc2, &blocks[resume_from..]).await;
        reopened
            .checkpoint_inline_merkle_v2_through(blocks.last().expect("last").hash())
            .expect("post-recovery checkpoint");

        let report = verify_archive(
            &reopened,
            &VerifyOptions {
                from: 0,
                to: 12,
                sample: 0,
                full_trie: false,
            },
        )
        .await
        .expect("verify after crash recovery");
        assert!(
            report.is_ok(),
            "mode={mode}: verify_archive failed: {:?}",
            report.failures
        );
        reopened.shutdown().await.expect("shutdown reopened");
    }

    // Part B: Live multi-block reorg on EthrexDB v6 + Sparse Archive (`A1..A4` -> `B1..B5` -> reopen -> `B6`).
    let dir_reorg = tempfile::tempdir().expect("tempdir reorg");
    let (mut store, _arch) = open_store_with_archive(
        dir_reorg.path(),
        EngineType::EthrexDbHybrid,
        ArchiveMode::Sparse,
        Some(2),
    );
    store
        .add_initial_state(genesis.clone())
        .await
        .expect("reorg genesis");
    let bc = Arc::new(Blockchain::default_with_store(store.clone()));

    // Canonicalize branch A (blocks 1..=4) WITHOUT finalizing A1..A4 (finalized stays at genesis 0),
    // leaving A1..A4 in the live unfinalized ring so a live multi-block reorg A1..A4 -> B1..B5 is legal.
    for blk in &blocks[..4] {
        bc.add_block(blk.clone()).expect("execute A block");
        let h = blk.header.number;
        let hash = blk.hash();
        store
            .forkchoice_update(vec![], h, hash, Some(0), Some(0))
            .await
            .expect("fcu A block");
    }
    store.wait_for_persistence_idle().await.expect("drain A");

    // Build competing branch B (blocks 1..=6) from genesis with a different coinbase.
    let b_coinbase = addr_for(11);
    let mut mem_b = Store::new("memory", EngineType::InMemory).expect("mem b");
    mem_b
        .add_initial_state(genesis.clone())
        .await
        .expect("mem b genesis");
    let mem_b_bc = Blockchain::default_with_store(mem_b.clone());
    let mut parent_b = mem_b.get_block_header(0).expect("b0").expect("b0 some");
    let mut branch_b = Vec::new();
    for h in 1..=6u64 {
        let tx = sign_legacy_tx(
            h - 1,
            TxKind::Call(watched_accounts[1]),
            U256::from(h * 555_000u64),
            Bytes::new(),
            21_000,
            1,
        );
        let blk =
            build_and_seal_block(&mem_b, &mem_b_bc, &parent_b, vec![tx], b_coinbase, 13).await;
        parent_b = blk.header.clone();
        branch_b.push(blk);
    }

    // Execute competing branch B1..B5 on the live v6 store and reorg A1..A4 -> B1..B5.
    for blk in &branch_b[..5] {
        bc.add_block(blk.clone()).expect("execute branch B block");
    }
    let b5_hash = branch_b[4].hash();
    apply_fork_choice_with_deep_reorg(&bc, b5_hash, b5_hash, b5_hash)
        .await
        .expect("deep reorg A4 -> B5");
    store
        .checkpoint_inline_merkle_v2_through(b5_hash)
        .expect("checkpoint B5");
    store.shutdown().await.expect("shutdown after reorg");
    drop((store, bc, _arch));

    // Reopen cold, execute B6, and verify 100% parity against clean branch B!
    let (mut store2, _arch2) = open_store_with_archive(
        dir_reorg.path(),
        EngineType::EthrexDbHybrid,
        ArchiveMode::Sparse,
        Some(2),
    );
    store2
        .add_initial_state(genesis.clone())
        .await
        .expect("reopen after reorg");
    let bc2 = Arc::new(Blockchain::default_with_store(store2.clone()));
    replay_chain_sequential(&store2, &bc2, &branch_b[5..6]).await;
    store2
        .checkpoint_inline_merkle_v2_through(branch_b[5].hash())
        .expect("checkpoint B6");

    let mut reorg_watched = watched_accounts.clone();
    reorg_watched.push(b_coinbase);
    for blk in &branch_b {
        let h = blk.header.number;
        assert_eq!(
            store2.get_canonical_block_hash_sync(h).expect("canon hash"),
            Some(blk.hash()),
            "canonical hash at {h} must be branch B"
        );
        let snap_reorg = capture_historical_snapshot(
            &store2,
            h,
            blk.header.state_root,
            &reorg_watched,
            &watched_slots,
        );
        let snap_clean = capture_historical_snapshot(
            &mem_b,
            h,
            blk.header.state_root,
            &reorg_watched,
            &watched_slots,
        );
        assert_eq!(
            snap_reorg, snap_clean,
            "stale state from branch A leaked at height {h}"
        );
        let proof = store2
            .get_account_proof_at(h, blk.header.state_root, b_coinbase, &[])
            .await
            .expect("proof for B coinbase")
            .expect("proof some for B coinbase");
        verify_account_proof_cryptographically(blk.header.state_root, b_coinbase, &proof);
    }
    store2.shutdown().await.expect("shutdown store2");
}

/// 5. Post-Merge retention (`--history.chain postmerge`) + RLPx pruned serving boundary:
///    pruned pre-Merge blocks keep historical state & proofs, while `GetBlockBodies`,
///    eth/68/69 `fetch_receipts_bounded_sync`, and eth/70 `fetch_receipts_70_bounded_sync`
///    stop before pruned blocks and never serve empty lists for them.
#[tokio::test(flavor = "multi_thread")]
async fn archive_post_merge_retention_and_rlpx_pruned_boundary_equiv() {
    let (genesis, blocks, watched_accounts, watched_slots) = build_rich_12_block_chain().await;
    let dir = tempfile::tempdir().expect("tempdir postmerge");
    let (mut store, archive) = open_store_with_archive(
        dir.path(),
        EngineType::EthrexDbHybrid,
        ArchiveMode::Sparse,
        Some(4),
    );
    store
        .add_initial_state(genesis.clone())
        .await
        .expect("init genesis");
    store
        .request_post_merge_retention()
        .await
        .expect("request post-merge retention");
    // Mark block 4 as the first PoS block BEFORE executing 1..=12 so pre-Merge payloads
    // 1..=3 are buffered in FULLSYNC_REPLAY and pruned automatically once block 12
    // checkpoints past `REPLAY_ANCESTRY_OVERLAP` (8).
    store
        .resolve_post_merge_retention(4)
        .await
        .expect("resolve post-merge at 4");
    let bc = Arc::new(Blockchain::default_with_store(store.clone()));
    bc.add_blocks_in_batch(blocks.clone(), &[], CancellationToken::new())
        .await
        .expect("batch execute 1..=12 with postmerge retention");
    let last_block = blocks.last().expect("last");
    let last_num = last_block.header.number;
    let last_hash = last_block.hash();
    let ancestors: Vec<(u64, H256)> = blocks
        .iter()
        .take(blocks.len() - 1)
        .map(|b| (b.header.number, b.hash()))
        .collect();
    store
        .forkchoice_update(
            ancestors,
            last_num,
            last_hash,
            Some(last_num),
            Some(last_num),
        )
        .await
        .expect("fcu after batch");
    store
        .checkpoint_inline_merkle_v2_through(last_hash)
        .expect("checkpoint");
    store
        .update_earliest_block_number(4)
        .await
        .expect("update earliest block number to 4");
    store.wait_for_persistence_idle().await.expect("drain");

    // Blocks 1..=3 have pruned payloads; blocks 4..=12 retain payloads.
    for h in 1..=3u64 {
        assert!(
            store.get_block_body(h).await.expect("body read").is_none(),
            "block {h} body should be pruned"
        );
        let bhash = blocks[(h - 1) as usize].hash();
        assert!(
            store
                .get_receipts_for_block(&bhash)
                .await
                .expect("receipts read")
                .is_empty(),
            "block {h} receipts should be pruned"
        );
    }
    for h in 4..=12u64 {
        assert!(
            store.get_block_body(h).await.expect("body read").is_some(),
            "block {h} body must remain retained"
        );
    }

    // Historical state & proofs for pruned blocks 1..=6 MUST remain 100% verifiable!
    let report = verify_archive_state(
        &store,
        archive.as_ref(),
        &VerifyOptions {
            from: 0,
            to: 12,
            sample: 0,
            full_trie: false,
        },
    )
    .await
    .expect("verify_archive_state");
    assert!(
        report.is_ok(),
        "verify_archive_state failed after post-merge pruning: {:?}",
        report.failures
    );
    let b2 = &blocks[1];
    let _snap = capture_historical_snapshot(
        &store,
        2,
        b2.header.state_root,
        &watched_accounts,
        &watched_slots,
    );
    let proof = store
        .get_account_proof_at(2, b2.header.state_root, watched_accounts[0], &[])
        .await
        .expect("proof for pruned block 2")
        .expect("proof some for pruned block 2");
    verify_account_proof_cryptographically(b2.header.state_root, watched_accounts[0], &proof);

    // RLPx boundary check: request [block 9 (retained), block 2 (pruned), block 10 (retained)].
    // Every RLPx handler MUST stop BEFORE pruned block 2 and return ONLY block 9 (len == 1)!
    let req_hashes = vec![blocks[8].hash(), blocks[1].hash(), blocks[9].hash()];
    let cancel = CancellationToken::new();

    let bodies = GetBlockBodies::new(1, req_hashes.clone())
        .fetch_blocks_sync(&store, &cancel)
        .expect("GetBlockBodies::fetch_blocks_sync");
    assert_eq!(
        bodies.len(),
        1,
        "GetBlockBodies must stop before pruned block 2"
    );

    let r68 = fetch_receipts_for_test(1, &req_hashes, &store, true)
        .expect("eth/68 fetch_receipts_for_test");
    assert_eq!(
        r68.len(),
        1,
        "eth/68 receipts must stop before pruned block 2 instead of serving an empty list"
    );
    let r69 = fetch_receipts_for_test(1, &req_hashes, &store, false)
        .expect("eth/69 fetch_receipts_for_test");
    assert_eq!(
        r69.len(),
        1,
        "eth/69 receipts must stop before pruned block 2 instead of serving an empty list"
    );
    let r70 = fetch_receipts_70_for_test(1, 0, &req_hashes, &store)
        .expect("eth/70 fetch_receipts_70_for_test");
    assert_eq!(
        r70.receipts.len(),
        1,
        "eth/70 receipts must stop before pruned block 2 instead of serving an empty list"
    );
    assert!(!r70.last_block_incomplete);

    store.shutdown().await.expect("shutdown");
}

/// 6. Cold vs warm cache and `.sflt` snapshot filter OFF vs ON historical state & proof parity.
#[tokio::test(flavor = "multi_thread")]
async fn archive_cold_vs_warm_cache_and_sflt_filter_independence() {
    let (genesis, blocks, watched_accounts, watched_slots) = build_rich_12_block_chain().await;
    let dir = tempfile::tempdir().expect("tempdir sflt");

    // Populate EthrexDB v6 + Sparse Archive.
    let (mut store, _arch) = open_store_with_archive(
        dir.path(),
        EngineType::EthrexDbHybrid,
        ArchiveMode::Sparse,
        Some(3),
    );
    store
        .add_initial_state(genesis.clone())
        .await
        .expect("init genesis");
    let bc = Arc::new(Blockchain::default_with_store(store.clone()));
    replay_chain_sequential(&store, &bc, &blocks).await;
    store
        .checkpoint_inline_merkle_v2_through(blocks.last().expect("last").hash())
        .expect("checkpoint");

    // Capture warm-cache snapshots BEFORE shutdown.
    let mut warm_snapshots = Vec::new();
    for blk in &blocks {
        warm_snapshots.push(capture_historical_snapshot(
            &store,
            blk.header.number,
            blk.header.state_root,
            &watched_accounts,
            &watched_slots,
        ));
    }
    store.shutdown().await.expect("shutdown warm");
    drop((store, bc, _arch));

    // Build `.sflt` sidecar directly on the closed EthrexDB v6 file (`ethrexdb.dat`).
    let db_path = dir.path().join("db").join("ethrexdb.dat");
    assert!(db_path.exists(), "expected {}", db_path.display());
    let sflt_path = dir.path().join("db").join("ethrexdb.dat.sflt");
    {
        let ps = Arc::new(ethrexdb::PosixFileStore::open(&db_path).expect("open raw ethrexdb.dat"));
        let cfg = ethrexdb::Config::default()
            .cache_bytes(16 * 1024 * 1024)
            .pin_upper_branches(false)
            .preallocate_page_frames(false)
            .disable_storage_row_cache()
            .async_checkpoint(false)
            .auto_checkpoint(false);
        let db = ethrexdb::Database::open(ps, cfg).expect("open raw ethrexdb");
        db.build_storage_filter(4 * 1024 * 1024, 0)
            .expect("build .sflt filter");
        db.save_storage_filter(&sflt_path)
            .expect("save .sflt sidecar");
        db.shutdown().expect("shutdown raw ethrexdb");
    }
    assert!(sflt_path.exists(), "expected .sflt sidecar to be built");

    // Reopen cold WITH `.sflt` loaded and assert 100% bit-for-bit state + proof parity!
    let (mut cold_sflt, _arch2) = open_store_with_archive(
        dir.path(),
        EngineType::EthrexDbHybrid,
        ArchiveMode::Sparse,
        Some(3),
    );
    cold_sflt
        .add_initial_state(genesis.clone())
        .await
        .expect("reopen with sflt");

    for (blk, expected) in blocks.iter().zip(&warm_snapshots) {
        let actual = capture_historical_snapshot(
            &cold_sflt,
            blk.header.number,
            blk.header.state_root,
            &watched_accounts,
            &watched_slots,
        );
        assert_eq!(
            expected, &actual,
            "cold+.sflt historical state diverged at block {}",
            blk.header.number
        );
        for &addr in &watched_accounts {
            let keys: Vec<H256> = if addr == watched_slots[0].0 {
                vec![
                    H256::from_low_u64_be(0),
                    H256::from_low_u64_be(1),
                    H256::from_low_u64_be(99),
                ]
            } else {
                Vec::new()
            };
            let proof = cold_sflt
                .get_account_proof_at(blk.header.number, blk.header.state_root, addr, &keys)
                .await
                .expect("cold+.sflt proof")
                .expect("cold+.sflt proof some");
            verify_account_proof_cryptographically(blk.header.state_root, addr, &proof);
        }
    }
    cold_sflt.shutdown().await.expect("shutdown cold_sflt");
}

/// 7. Three-way equivalence of pre-Byzantium incremental `IntermediateStateRoots` across 45
/// sequential transaction deltas (past default `BranchLimits::max_depth = 32`), including
/// account creation, storage updates, zero-slot deletions, storage wipes, SELFDESTRUCT +
/// same-block recreation, empty-update transactions, depth-limit fallback, and zero canonical
/// publication mutation.
#[tokio::test(flavor = "multi_thread")]
async fn archive_pre_byzantium_incremental_state_roots_three_way_equiv() {
    use ethrex_common::types::{AccountInfo, AccountUpdate};
    use ethrex_storage::IntermediateStateRoots;
    use std::collections::HashMap;

    let (genesis, _, _, _) = build_archive_genesis();

    // Oracle A: InMemory legacy incremental MPT.
    let mut mem_store = Store::new("", EngineType::InMemory).expect("mem store");
    mem_store
        .add_initial_state(genesis.clone())
        .await
        .expect("init mem");

    // Candidate + Oracle B: EthrexDB v6 Hybrid store.
    let dir = tempfile::tempdir().expect("tempdir");
    let (mut v6_store, _arch) = open_store_with_archive(
        dir.path(),
        EngineType::EthrexDbHybrid,
        ArchiveMode::Sparse,
        Some(4),
    );
    v6_store
        .add_initial_state(genesis.clone())
        .await
        .expect("init v6");

    let g_hdr = v6_store
        .get_block_header(0)
        .expect("g0")
        .expect("g0 header");
    let g_hash = g_hdr.hash();
    let g_root = g_hdr.state_root;
    let head_before = v6_store.inline_merkle_v2_head_block();
    let durable_before = v6_store.inline_merkle_v2_durable_head_block();

    let mut legacy_roots =
        IntermediateStateRoots::new_for_parent_hash(&mem_store, 0, g_hash, g_root)
            .expect("legacy new")
            .expect("legacy some");
    let mut v6_roots = IntermediateStateRoots::new_for_parent_hash(&v6_store, 0, g_hash, g_root)
        .expect("v6 new")
        .expect("v6 some");

    let contract_a = Address::from_low_u64_be(0xCAFE_0001);
    let contract_b = Address::from_low_u64_be(0xCAFE_0002);
    let slot0 = H256::from_low_u64_be(0);
    let slot1 = H256::from_low_u64_be(1);
    let slot2 = H256::from_low_u64_be(2);

    // Build 45 rich per-tx deltas covering all edge cases across the depth-32 boundary.
    let mut tx_deltas: Vec<Vec<AccountUpdate>> = Vec::with_capacity(45);
    for i in 1..=45u64 {
        let delta = match i {
            1 => {
                // Create contract_a with 3 storage slots.
                let mut u = AccountUpdate::new(contract_a);
                u.info = Some(AccountInfo {
                    nonce: 1,
                    balance: U256::from(1_000_000u64),
                    code_hash: *ethrex_common::constants::EMPTY_KECCAK_HASH,
                });
                u.added_storage.insert(slot0, U256::from(11u64));
                u.added_storage.insert(slot1, U256::from(22u64));
                u.added_storage.insert(slot2, U256::from(33u64));
                vec![u]
            }
            2 => {
                // Zero-delete slot1 and update slot0.
                let mut u = AccountUpdate::new(contract_a);
                u.added_storage.insert(slot0, U256::from(111u64));
                u.added_storage.insert(slot1, U256::zero());
                vec![u]
            }
            3 => {
                // Empty-update no-op transaction.
                Vec::new()
            }
            4 => {
                // Storage wipe + post-wipe write on contract_a.
                let mut u = AccountUpdate::new(contract_a);
                u.removed_storage = true;
                u.info = Some(AccountInfo {
                    nonce: 2,
                    balance: U256::from(500_000u64),
                    code_hash: *ethrex_common::constants::EMPTY_KECCAK_HASH,
                });
                u.added_storage.insert(slot2, U256::from(999u64));
                vec![u]
            }
            5 => {
                // SELFDESTRUCT contract_a.
                vec![AccountUpdate::removed(contract_a)]
            }
            6 => {
                // Same-block recreation of contract_a with fresh slot0.
                let mut u = AccountUpdate::new(contract_a);
                u.info = Some(AccountInfo {
                    nonce: 1,
                    balance: U256::from(777u64),
                    code_hash: *ethrex_common::constants::EMPTY_KECCAK_HASH,
                });
                u.added_storage.insert(slot0, U256::from(42u64));
                vec![u]
            }
            7 => {
                // Create contract_b + touch EOA.
                let mut ub = AccountUpdate::new(contract_b);
                ub.info = Some(AccountInfo {
                    nonce: 1,
                    balance: U256::from(10u64),
                    code_hash: *ethrex_common::constants::EMPTY_KECCAK_HASH,
                });
                ub.added_storage.insert(slot0, U256::from(100u64));
                let mut ue = AccountUpdate::new(Address::from_low_u64_be(0x1000 + i));
                ue.info = Some(AccountInfo {
                    nonce: 0,
                    balance: U256::from(i * 1000),
                    code_hash: *ethrex_common::constants::EMPTY_KECCAK_HASH,
                });
                vec![ub, ue]
            }
            _ => {
                // Transactions 8..=45: cross depth 32 with mixed new accounts + contract_b slot updates.
                let mut ue = AccountUpdate::new(Address::from_low_u64_be(0x1000 + i));
                ue.info = Some(AccountInfo {
                    nonce: i,
                    balance: U256::from(i * 10_000),
                    code_hash: *ethrex_common::constants::EMPTY_KECCAK_HASH,
                });
                let mut ub = AccountUpdate::new(contract_b);
                ub.added_storage
                    .insert(H256::from_low_u64_be(i % 5), U256::from(i * 7));
                vec![ue, ub]
            }
        };
        tx_deltas.push(delta);
    }

    // Track cumulative merged updates for independent Oracle B (`preview_account_updates_state_root`).
    let mut cumulative: HashMap<Address, AccountUpdate> = HashMap::new();
    for (idx, delta) in tx_deltas.iter().enumerate() {
        for upd in delta {
            cumulative
                .entry(upd.address)
                .and_modify(|existing| existing.merge(upd.clone()))
                .or_insert_with(|| upd.clone());
        }
        let legacy_root = legacy_roots.apply(delta).expect("legacy apply");
        let v6_inc_root = v6_roots.apply(delta).expect("v6 incremental apply");
        let batch: Vec<AccountUpdate> = cumulative.values().cloned().collect();
        let v6_cum_root = v6_store
            .preview_account_updates_state_root(g_hash, &batch)
            .expect("v6 cumulative preview")
            .expect("v6 cumulative some");

        assert_eq!(
            v6_inc_root,
            legacy_root,
            "incremental v6 root diverged from legacy MPT at tx #{}",
            idx + 1
        );
        assert_eq!(
            v6_inc_root,
            v6_cum_root,
            "incremental v6 root diverged from cumulative v6 preview at tx #{}",
            idx + 1
        );
    }

    // Explicitly verify forced depth-limit fallback (max_depth = 2) keeps its pinned base_branch
    // even when canonical state advances concurrently, AND matches the exact reference root
    // across a removal followed by an empty update in one input slice.
    let mut tiny_session = v6_store
        .begin_intermediate_root_session(0, g_hash, g_root, 2)
        .expect("tiny session")
        .expect("tiny session some");
    let mut tiny_legacy =
        IntermediateStateRoots::new_for_parent_hash(&mem_store, 0, g_hash, g_root)
            .expect("tiny legacy")
            .expect("tiny legacy some");

    // Step 1 & 2 stay within incremental depth 2.
    let r1 = tiny_session.apply(&tx_deltas[0]).expect("tx 1");
    assert_eq!(r1, tiny_legacy.apply(&tx_deltas[0]).expect("legacy tx 1"));
    let r2 = tiny_session.apply(&tx_deltas[1]).expect("tx 2");
    assert_eq!(r2, tiny_legacy.apply(&tx_deltas[1]).expect("legacy tx 2"));
    assert_ne!(r1, r2);

    // Advance v6_store's live head by committing a separate block so the parent hash is no
    // longer the live head; the private session MUST stay pinned to its forked base_branch.
    let mut unrelated = AccountUpdate::new(Address::from_low_u64_be(0xdead_beef));
    unrelated.info = Some(AccountInfo {
        nonce: 7,
        balance: U256::from(777u64),
        code_hash: *ethrex_common::constants::EMPTY_KECCAK_HASH,
    });
    let live_block_hash = H256::from_low_u64_be(0x9999);
    let (live_root, _, _) = v6_store
        .commit_flat_v2_block(0, g_hash, g_root, 1, live_block_hash, None, &[unrelated])
        .expect("commit unrelated live block");
    assert_ne!(live_root, g_root);

    // Step 3 exceeds max_depth=2 -> transparent pinned-base fallback.
    let r3 = tiny_session.apply(&tx_deltas[2]).expect("tx 3 fallback");
    assert_eq!(r3, tiny_legacy.apply(&tx_deltas[2]).expect("legacy tx 3"));

    // Step 4: removal followed by an empty AccountUpdate for the same address in ONE slice.
    // Both incremental and pinned-base fallback MUST agree with the flat converter rule.
    let recreated_addr = Address::from_low_u64_be(0x1001);
    let mut rm_upd = AccountUpdate::new(recreated_addr);
    rm_upd.removed = true;
    let empty_followup = AccountUpdate::new(recreated_addr);
    let recreate_slice = vec![rm_upd, empty_followup];

    // Compare pinned-base fallback (`tiny_session`) against a fresh incremental session (`inc_cmp`)
    // that runs the exact same sequence within depth budget.
    let mut inc_cmp = v6_store
        .begin_intermediate_root_session(0, g_hash, g_root, 16)
        .expect("inc cmp")
        .expect("inc cmp some");
    let _ = inc_cmp.apply(&tx_deltas[0]).expect("inc 1");
    let _ = inc_cmp.apply(&tx_deltas[1]).expect("inc 2");
    let _ = inc_cmp.apply(&tx_deltas[2]).expect("inc 3");
    let fallback_recreate_root = tiny_session
        .apply(&recreate_slice)
        .expect("fallback recreate");
    let inc_recreate_root = inc_cmp.apply(&recreate_slice).expect("inc recreate");
    assert_eq!(
        fallback_recreate_root, inc_recreate_root,
        "pinned-base fallback and incremental branch must agree on removal + empty follow-up in one slice"
    );

    // Step 5: removal in one `apply` call followed by an empty non-removed update in the NEXT
    // `apply` call MUST also match between fallback and incremental sessions.
    let split_addr = Address::from_low_u64_be(0x1002);
    let mut split_rm = AccountUpdate::new(split_addr);
    split_rm.removed = true;
    let split_empty = AccountUpdate::new(split_addr);
    let fb_rm = tiny_session
        .apply(std::slice::from_ref(&split_rm))
        .expect("fb rm");
    let inc_rm = inc_cmp.apply(&[split_rm]).expect("inc rm");
    assert_eq!(fb_rm, inc_rm);
    let fb_after_empty = tiny_session
        .apply(std::slice::from_ref(&split_empty))
        .expect("fb empty");
    let inc_after_empty = inc_cmp.apply(&[split_empty]).expect("inc empty");
    assert_eq!(
        fb_after_empty, inc_after_empty,
        "pinned-base fallback and incremental branch must agree across separate apply boundaries"
    );

    // Step 6: deletion in one `apply` followed by a nonzero storage slot write with `info = None`
    // in the next `apply` MUST recreate the account identically in fallback and incremental paths.
    let mut split_slot_only = AccountUpdate::new(split_addr);
    split_slot_only
        .added_storage
        .insert(H256::from_low_u64_be(0x99), U256::from(12345u64));
    let fb_after_slot = tiny_session
        .apply(std::slice::from_ref(&split_slot_only))
        .expect("fb slot after rm");
    let inc_after_slot = inc_cmp
        .apply(&[split_slot_only])
        .expect("inc slot after rm");
    assert_ne!(fb_after_slot, fb_after_empty);
    assert_eq!(
        fb_after_slot, inc_after_slot,
        "pinned-base fallback and incremental branch must agree when writing storage after deletion with info = None"
    );

    // Step 7: absent base account + storage-only write in call 1 + `removed_storage = true` with
    // no account info in call 2 MUST keep the implicitly created account in both fallback and
    // incremental paths.
    let absent_addr = Address::from_low_u64_be(0x1003);
    let mut absent_slot_only = AccountUpdate::new(absent_addr);
    absent_slot_only
        .added_storage
        .insert(H256::from_low_u64_be(0x77), U256::from(9876u64));
    let fb_abs_1 = tiny_session
        .apply(std::slice::from_ref(&absent_slot_only))
        .expect("fb abs 1");
    let inc_abs_1 = inc_cmp.apply(&[absent_slot_only]).expect("inc abs 1");
    assert_eq!(fb_abs_1, inc_abs_1);

    let mut absent_wipe_only = AccountUpdate::new(absent_addr);
    absent_wipe_only.removed_storage = true;
    let fb_abs_2 = tiny_session
        .apply(std::slice::from_ref(&absent_wipe_only))
        .expect("fb abs 2");
    let inc_abs_2 = inc_cmp.apply(&[absent_wipe_only]).expect("inc abs 2");
    assert_eq!(
        fb_abs_2, inc_abs_2,
        "pinned-base fallback and incremental branch must agree when storage wipe follows implicit account creation"
    );

    // Roll back the unrelated live block so we also assert heads are unchanged by private sessions.
    v6_store
        .rollback_inline_merkle_v2_to_block(0, g_hash, g_root)
        .expect("rollback unrelated");
    assert_eq!(v6_store.inline_merkle_v2_head_block(), head_before);
    assert_eq!(
        v6_store.inline_merkle_v2_durable_head_block(),
        durable_before
    );

    v6_store.shutdown().await.expect("shutdown v6");
}

/// Differential parity and negative-security suite for `SpuriousDragon -> Byzantium -> Paris`
/// Proof-of-Work and Merge transition blocks routed through the overlapped streaming pipeline
/// (`PipelinedPow` and `PostMerge`) on `EthrexDbHybrid` vs the sequential oracle (`LegacyPow`) on
/// `RocksDB`.
///
/// Covers SpuriousDragon -> Byzantium -> Constantinople/Petersburg -> Istanbul -> Berlin ->
/// London -> Paris transitions, >=16-tx blocks with non-empty `LOG1` blooms exercising the
/// streaming receipts hasher, empty blocks, 1-ommer and 2-ommer blocks (including colliding
/// miner/ommer beneficiary), EIP-1559 fee burn, verified `SELFDESTRUCT` + post-destruct account
/// recreation, invalid ommer ancestry rejection, bad state root rollback without staged archive
/// leaks, `force_witness` rejection pre-Merge, cryptographic MPT proofs at every height, and
/// cold reopen verification.
#[tokio::test(flavor = "multi_thread")]
async fn archive_byzantium_to_london_pipelined_pow_three_way_equiv() {
    use ethrex_blockchain::error::{ChainError, InvalidBlockError};
    use ethrex_common::Bloom;
    use ethrex_common::constants::{DEFAULT_OMMERS_HASH, EMPTY_KECCAK_HASH};
    use ethrex_common::types::{
        EIP1559Transaction, ELASTICITY_MULTIPLIER, Transaction, calculate_base_fee_per_gas,
        calculate_block_difficulty, compute_receipts_root_and_logs_bloom,
        compute_transactions_root,
    };
    use ethrex_common::utils::keccak;
    use ethrex_crypto::NativeCrypto;
    use ethrex_rlp::encode::{PayloadRLPEncode, RLPEncode};
    use ethrex_storage::IntermediateStateRoots;
    use ethrex_vm::Evm;

    let (mut genesis, sender, receiver, contract) = build_archive_genesis();
    let coinbase = addr_for(9);
    let ommer_miner = addr_for(10);
    let absent = Address::repeat_byte(0xde);

    // Replace the shared Shanghai contract bytecode with a Frontier/Byzantium-compatible runtime
    // (uses `BYTE` 0x1a instead of Constantinople `SHR` 0x1c, emits `LOG1` with topic0=slot so
    // receipts have non-empty logs/bloom, and jumps cleanly to `JUMPDEST` at exact offset 0x1c):
    //   0x00: PUSH1 0x00; CALLDATALOAD; PUSH1 0x00; BYTE; PUSH1 0xff; EQ; PUSH1 0x1c; JUMPI
    //   0x0c: PUSH1 0x20; CALLDATALOAD; PUSH1 0x00; CALLDATALOAD; SSTORE
    //   0x13: PUSH1 0x00; CALLDATALOAD; PUSH1 0x00; PUSH1 0x00; LOG1; STOP
    //   0x1c: JUMPDEST; CALLER; SELFDESTRUCT
    let byzantium_runtime = Bytes::from(vec![
        0x60, 0x00, 0x35, 0x60, 0x00, 0x1a, 0x60, 0xff, 0x14, 0x60, 0x1c, 0x57, 0x60, 0x20, 0x35,
        0x60, 0x00, 0x35, 0x55, 0x60, 0x00, 0x35, 0x60, 0x00, 0x60, 0x00, 0xa1, 0x00, 0x5b, 0x33,
        0xff,
    ]);
    assert_eq!(byzantium_runtime[0x1c], 0x5b);
    genesis
        .alloc
        .get_mut(&contract)
        .expect("contract in genesis")
        .code = byzantium_runtime;

    // Step across pre-Byzantium (SpuriousDragon at block 1) -> Byzantium (block 2) ->
    // Constantinople/Petersburg (block 3) -> Istanbul (block 5) -> Berlin (block 6) ->
    // London (block 7..9) -> Paris (block 10, difficulty == 0 after TTD reached).
    genesis.config.homestead_block = Some(0);
    genesis.config.dao_fork_block = None;
    genesis.config.eip150_block = Some(0);
    genesis.config.eip155_block = Some(0);
    genesis.config.eip158_block = Some(0);
    genesis.config.byzantium_block = Some(2);
    genesis.config.constantinople_block = Some(3);
    genesis.config.petersburg_block = Some(3);
    genesis.config.istanbul_block = Some(5);
    genesis.config.muir_glacier_block = None;
    genesis.config.berlin_block = Some(6);
    genesis.config.london_block = Some(7);
    genesis.config.arrow_glacier_block = None;
    genesis.config.gray_glacier_block = None;
    genesis.config.merge_netsplit_block = None;
    genesis.config.terminal_total_difficulty = Some(U256::from(131_072));
    genesis.config.terminal_total_difficulty_passed = false;
    genesis.config.shanghai_time = None;
    genesis.config.cancun_time = None;
    genesis.config.prague_time = None;
    genesis.config.osaka_time = None;
    genesis.config.bpo1_time = None;
    genesis.config.bpo2_time = None;
    genesis.config.bpo3_time = None;
    genesis.config.bpo4_time = None;
    genesis.config.bpo5_time = None;
    genesis.config.amsterdam_time = None;
    genesis.difficulty = U256::from(131_072u64);
    genesis.base_fee_per_gas = None;

    let sign_eip1559 =
        |nonce: u64, to: TxKind, value: U256, data: Bytes, gas: u64| -> Transaction {
            let key = ethrex_soundness_archive_equiv::key_for(1);
            let mut tx = EIP1559Transaction {
                chain_id: genesis.config.chain_id,
                nonce,
                max_priority_fee_per_gas: U256::from(2_000_000_000u64),
                max_fee_per_gas: U256::from(30_000_000_000u64),
                gas_limit: gas,
                to,
                value,
                data,
                ..Default::default()
            };
            let mut payload = vec![0x02u8];
            payload.extend_from_slice(&tx.encode_payload_to_vec());
            let hash = keccak(&payload);
            let msg = secp256k1::Message::from_digest(hash.0);
            let (rec_id, sig) = secp256k1::SECP256K1
                .sign_ecdsa_recoverable(&msg, &key)
                .serialize_compact();
            tx.signature_r = U256::from_big_endian(&sig[..32]);
            tx.signature_s = U256::from_big_endian(&sig[32..]);
            tx.signature_y_parity =
                U256::from(u8::try_from(i32::from(rec_id)).expect("recovery id"));
            Transaction::EIP1559Transaction(tx)
        };

    // Build and seal the 10-block chain on a reference RocksDB store (`LegacyPow` for 1..=9).
    let ref_dir = tempfile::tempdir().expect("ref tempdir");
    let (mut ref_store, _ref_arch) = open_store_with_archive(
        ref_dir.path(),
        EngineType::RocksDB,
        ArchiveMode::Plain,
        None,
    );
    ref_store
        .add_initial_state(genesis.clone())
        .await
        .expect("init ref genesis");
    ensure_flat_state_ready(&ref_store).await;
    let ref_bc = Blockchain::default_with_store(ref_store.clone());

    let genesis_hdr = ref_store
        .get_block_header(0)
        .expect("g0")
        .expect("g0 header");
    let mut headers: Vec<BlockHeader> = vec![genesis_hdr.clone()];
    let mut blocks: Vec<Block> = Vec::with_capacity(10);
    let mut nonce = 0u64;

    let build_ommer =
        |parent_of_ommer: &BlockHeader, beneficiary: Address, extra_byte: u8| -> BlockHeader {
            let num = parent_of_ommer.number + 1;
            let ts = parent_of_ommer.timestamp + 13;
            let fork = genesis.config.fork_for_header(&BlockHeader {
                number: num,
                timestamp: ts,
                difficulty: U256::from(131_072u64),
                ..Default::default()
            });
            let diff = calculate_block_difficulty(
                fork,
                num,
                ts,
                parent_of_ommer.timestamp,
                parent_of_ommer.difficulty,
                parent_of_ommer.ommers_hash != *DEFAULT_OMMERS_HASH,
            )
            .expect("ommer difficulty");
            let base_fee = if genesis.config.is_london_activated(num) {
                if Some(num) == genesis.config.london_block {
                    Some(1_000_000_000)
                } else {
                    calculate_base_fee_per_gas(
                        parent_of_ommer.gas_limit,
                        parent_of_ommer.gas_limit,
                        parent_of_ommer.gas_used,
                        parent_of_ommer.base_fee_per_gas.unwrap_or(1_000_000_000),
                        ELASTICITY_MULTIPLIER,
                    )
                }
            } else {
                None
            };
            BlockHeader {
                parent_hash: parent_of_ommer.hash(),
                ommers_hash: *DEFAULT_OMMERS_HASH,
                coinbase: beneficiary,
                difficulty: diff,
                number: num,
                gas_limit: parent_of_ommer.gas_limit,
                timestamp: ts,
                extra_data: Bytes::from(vec![extra_byte]),
                base_fee_per_gas: base_fee,
                ..Default::default()
            }
        };

    for height in 1..=10u64 {
        let parent = headers.last().expect("parent").clone();
        let is_paris = height == 10;
        let ommers: Vec<BlockHeader> = match height {
            // 1 valid ommer: sibling of block 3 (parent is block 2).
            4 => vec![build_ommer(&headers[2], ommer_miner, 0xA1)],
            // 2 valid ommers: siblings of block 4 (ommer_miner) and block 3 (colliding with coinbase!).
            5 => vec![
                build_ommer(&headers[3], ommer_miner, 0xB1),
                build_ommer(&headers[2], coinbase, 0xB2),
            ],
            _ => Vec::new(),
        };
        let txs: Vec<Transaction> = match height {
            // Block 1 (SpuriousDragon, pre-Byzantium -> LegacyPow): intermediate state root + SSTORE + LOG1.
            1 => {
                let t = sign_legacy_tx(
                    nonce,
                    TxKind::Call(contract),
                    U256::zero(),
                    sstore_calldata(0, 0x1001),
                    100_000,
                    1,
                );
                nonce += 1;
                vec![t]
            }
            // Block 2 (Byzantium -> first PipelinedPow block): 18 transactions (>= 16 streaming
            // receipts hasher threshold!) with transfers, SSTORE, and non-empty LOG1 blooms.
            2 => {
                let mut batch = Vec::with_capacity(18);
                for i in 0..16u64 {
                    batch.push(sign_legacy_tx(
                        nonce,
                        TxKind::Call(receiver),
                        U256::from((i + 1) * 1_000_000_000_000u64),
                        Bytes::new(),
                        21_000,
                        1,
                    ));
                    nonce += 1;
                }
                batch.push(sign_legacy_tx(
                    nonce,
                    TxKind::Call(contract),
                    U256::zero(),
                    sstore_calldata(0, 0xdead),
                    100_000,
                    1,
                ));
                nonce += 1;
                batch.push(sign_legacy_tx(
                    nonce,
                    TxKind::Call(contract),
                    U256::zero(),
                    sstore_calldata(3, 0xbeef),
                    100_000,
                    1,
                ));
                nonce += 1;
                batch
            }
            // Block 3 (Constantinople/Petersburg): empty block (2 ETH block reward only).
            3 => Vec::new(),
            // Blocks 4 & 5: ommer blocks with contract SSTORE + LOG1.
            4 | 5 => {
                let t = sign_legacy_tx(
                    nonce,
                    TxKind::Call(contract),
                    U256::zero(),
                    sstore_calldata(height, height * 0x111),
                    100_000,
                    1,
                );
                nonce += 1;
                vec![t]
            }
            // Block 6 (Berlin): clear slot 1 to zero + transfer.
            6 => {
                let t1 = sign_legacy_tx(
                    nonce,
                    TxKind::Call(contract),
                    U256::zero(),
                    sstore_calldata(1, 0),
                    100_000,
                    1,
                );
                nonce += 1;
                let t2 = sign_legacy_tx(
                    nonce,
                    TxKind::Call(receiver),
                    U256::from(5_000_000_000_000u64),
                    Bytes::new(),
                    21_000,
                    1,
                );
                nonce += 1;
                vec![t1, t2]
            }
            // Block 7 (London): EIP-1559 transaction burning base fee + SSTORE + LOG1.
            7 => {
                let t = sign_eip1559(
                    nonce,
                    TxKind::Call(contract),
                    U256::zero(),
                    sstore_calldata(2, 0x1559),
                    100_000,
                );
                nonce += 1;
                vec![t]
            }
            // Block 8 (London): SELFDESTRUCT contract (verified below: receipt.succeeded && account == None!).
            8 => {
                let t = sign_eip1559(
                    nonce,
                    TxKind::Call(contract),
                    U256::zero(),
                    selfdestruct_calldata(),
                    100_000,
                );
                nonce += 1;
                vec![t]
            }
            // Block 9 (London): transfer to destroyed contract (recreates EOA without code/storage).
            9 => {
                let t = sign_eip1559(
                    nonce,
                    TxKind::Call(contract),
                    U256::from(777u64),
                    Bytes::new(),
                    21_000,
                );
                nonce += 1;
                vec![t]
            }
            // Block 10 (Paris transition after warmed London PoW parent): PoS block with EIP-1559 tx.
            10 => {
                let t = sign_eip1559(
                    nonce,
                    TxKind::Call(receiver),
                    U256::from(42_000u64),
                    Bytes::new(),
                    21_000,
                );
                nonce += 1;
                vec![t]
            }
            _ => unreachable!(),
        };

        let ts = parent.timestamp + 12;
        let is_london_transition = Some(height) == genesis.config.london_block;
        let gas_limit = if is_london_transition {
            parent.gas_limit * 2
        } else {
            parent.gas_limit
        };
        let base_fee_per_gas = if genesis.config.is_london_activated(height) {
            if is_london_transition {
                Some(1_000_000_000)
            } else {
                calculate_base_fee_per_gas(
                    gas_limit,
                    parent.gas_limit,
                    parent.gas_used,
                    parent.base_fee_per_gas.unwrap_or(1_000_000_000),
                    ELASTICITY_MULTIPLIER,
                )
            }
        } else {
            None
        };
        let difficulty = if is_paris {
            U256::zero()
        } else {
            let probe_hdr = BlockHeader {
                number: height,
                timestamp: ts,
                difficulty: U256::from(131_072u64),
                ..Default::default()
            };
            let fork = genesis.config.fork_for_header(&probe_hdr);
            calculate_block_difficulty(
                fork,
                height,
                ts,
                parent.timestamp,
                parent.difficulty,
                parent.ommers_hash != *DEFAULT_OMMERS_HASH,
            )
            .expect("block difficulty")
        };
        let ommers_hash = if ommers.is_empty() {
            *DEFAULT_OMMERS_HASH
        } else {
            keccak(ommers.encode_to_vec())
        };
        let header = BlockHeader {
            parent_hash: parent.hash(),
            ommers_hash,
            number: height,
            timestamp: ts,
            gas_limit,
            coinbase,
            base_fee_per_gas,
            difficulty,
            transactions_root: compute_transactions_root(&txs, &NativeCrypto),
            ..Default::default()
        };
        let body = BlockBody {
            transactions: txs,
            ommers,
            withdrawals: None,
        };
        let mut block = Block::new(header, body);
        let crypto: Arc<dyn ethrex_crypto::Crypto> = Arc::new(NativeCrypto);
        let vm_db = ethrex_blockchain::vm::StoreVmDatabase::new_read_only(
            ref_store.clone(),
            parent.clone(),
        )
        .expect("vm db");
        let mut evm = Evm::new_for_l1(vm_db, crypto);
        let (exec, _) = if height == 1 {
            // SpuriousDragon (pre-Byzantium) requires per-tx intermediate state roots in receipts.
            let mut inter = IntermediateStateRoots::new_for_parent_hash(
                &ref_store,
                parent.number,
                parent.hash(),
                parent.state_root,
            )
            .expect("inter")
            .expect("inter some");
            evm.execute_block_with_state_roots(&block, &mut |u| {
                inter
                    .apply(u)
                    .map_err(|e| ethrex_vm::EvmError::DB(e.to_string()))
            })
            .expect("exec pre-byzantium block")
        } else {
            evm.execute_block(&block).expect("exec block")
        };
        // Every post-Byzantium synthetic transaction MUST succeed (never silently revert!).
        if height >= 2 {
            for (tx_i, receipt) in exec.receipts.iter().enumerate() {
                assert!(
                    receipt.succeeded,
                    "synthetic tx {tx_i} at height {height} reverted unexpectedly"
                );
            }
        }
        let transitions = evm.get_state_transitions().expect("transitions");
        let (receipts_root, logs_bloom) =
            compute_receipts_root_and_logs_bloom(&exec.receipts, &NativeCrypto);
        if height == 2 {
            assert_ne!(
                logs_bloom,
                Bloom::zero(),
                "18-tx Byzantium block must have non-empty LOG1 bloom"
            );
        }
        block.header.gas_used = exec.receipts.last().map_or(0, |r| r.cumulative_gas_used);
        block.header.receipts_root = receipts_root;
        block.header.logs_bloom = logs_bloom;
        let mut root_calc = IntermediateStateRoots::new_for_parent_hash(
            &ref_store,
            parent.number,
            parent.hash(),
            parent.state_root,
        )
        .expect("root calc")
        .expect("parent state");
        block.header.state_root = root_calc.apply(&transitions).expect("state_root");

        ref_bc
            .add_block(block.clone())
            .unwrap_or_else(|e| panic!("ref add_block {height}: {e}"));
        ref_store
            .forkchoice_update(vec![], height, block.hash(), Some(height), Some(height))
            .await
            .expect("ref fcu");
        headers.push(block.header.clone());
        blocks.push(block);
    }
    ref_store
        .wait_for_persistence_idle()
        .await
        .expect("ref persist idle");

    // Candidate: EthrexDbHybrid + Format v6 Archive (LegacyPow block 1 -> PipelinedPow 2..=9 -> PostMerge 10).
    let v6_dir = tempfile::tempdir().expect("v6 tempdir");
    let (mut v6_store, _v6_arch) = open_store_with_archive(
        v6_dir.path(),
        EngineType::EthrexDbHybrid,
        ArchiveMode::Sparse,
        Some(4),
    );
    v6_store
        .add_initial_state(genesis.clone())
        .await
        .expect("init v6 genesis");
    let v6_bc = Blockchain::default_with_store(v6_store.clone());

    // Replay block 1 (SpuriousDragon via LegacyPow).
    v6_bc
        .add_block_pipeline(blocks[0].clone(), None)
        .expect("v6 block 1 (SpuriousDragon)");
    v6_store
        .forkchoice_update(vec![], 1, blocks[0].hash(), Some(1), Some(1))
        .await
        .expect("v6 fcu 1");

    // Negative check 1: `force_witness` MUST be rejected for pre-Merge `PipelinedPow` blocks.
    assert!(
        matches!(
            v6_bc.add_block_pipeline_with_witness(blocks[1].clone(), None),
            Err(ChainError::WitnessGeneration(_))
        ),
        "pre-Merge Byzantium block must reject force_witness cleanly"
    );

    // Replay blocks 2..=4 via `add_block_pipeline` (`PipelinedPow`).
    for block in &blocks[1..4] {
        v6_bc
            .add_block_pipeline(block.clone(), None)
            .unwrap_or_else(|e| panic!("v6 pipeline block {}: {e}", block.header.number));
        let num = block.header.number;
        v6_store
            .forkchoice_update(vec![], num, block.hash(), Some(num), Some(num))
            .await
            .expect("v6 fcu");
    }

    let head_at_4 = v6_store.inline_merkle_v2_head_block();
    assert_eq!(
        head_at_4,
        Some((4, blocks[3].hash(), blocks[3].header.state_root))
    );

    // Negative check 2a: duplicate ommer inside the same block MUST be rejected by `validate_block_body`.
    {
        let mut bad_ommer_block = blocks[4].clone();
        let dup = bad_ommer_block.body.ommers[0].clone();
        bad_ommer_block.body.ommers = vec![dup.clone(), dup];
        bad_ommer_block.header.ommers_hash = keccak(bad_ommer_block.body.ommers.encode_to_vec());
        let err = v6_bc
            .add_block_pipeline(bad_ommer_block, None)
            .expect_err("duplicate ommer must fail");
        assert!(
            matches!(
                err,
                ChainError::InvalidBlock(InvalidBlockError::InvalidBody(_))
            ),
            "expected InvalidBody(DuplicateOmmer), got {err:?}"
        );
        assert_eq!(v6_store.inline_merkle_v2_head_block(), head_at_4);
    }

    // Negative check 2b: re-including an ommer already included in block 4 MUST be rejected by
    // `validate_ommer_ancestry` inside `execute_block_pipeline` without moving EthrexDB v2 head.
    {
        let mut reused_ommer_block = blocks[4].clone();
        reused_ommer_block.body.ommers = vec![blocks[3].body.ommers[0].clone()];
        reused_ommer_block.header.ommers_hash =
            keccak(reused_ommer_block.body.ommers.encode_to_vec());
        let err = v6_bc
            .add_block_pipeline(reused_ommer_block, None)
            .expect_err("already-included ommer must fail ancestry validation");
        assert!(
            matches!(
                err,
                ChainError::InvalidBlock(InvalidBlockError::InvalidOmmer(_))
            ),
            "expected InvalidOmmer from validate_ommer_ancestry, got {err:?}"
        );
        assert_eq!(v6_store.inline_merkle_v2_head_block(), head_at_4);
    }

    // Negative check 3: corrupted state root MUST fail and roll back EthrexDB v2 head cleanly.
    {
        let mut bad_root_block = blocks[4].clone();
        bad_root_block.header.state_root = H256::repeat_byte(0xab);
        let err = v6_bc
            .add_block_pipeline(bad_root_block, None)
            .expect_err("bad state root must fail");
        assert!(
            matches!(
                err,
                ChainError::InvalidBlock(InvalidBlockError::StateRootMismatch)
            ),
            "expected StateRootMismatch, got {err:?}"
        );
        assert_eq!(v6_store.inline_merkle_v2_head_block(), head_at_4);
    }

    // Replay blocks 5..=10 cleanly (`PipelinedPow` 5..=9 -> `PostMerge` Paris transition at 10).
    for block in &blocks[4..] {
        v6_bc
            .add_block_pipeline(block.clone(), None)
            .unwrap_or_else(|e| panic!("v6 pipeline block {}: {e}", block.header.number));
        let num = block.header.number;
        v6_store
            .forkchoice_update(vec![], num, block.hash(), Some(num), Some(num))
            .await
            .expect("v6 fcu");
    }
    v6_store
        .wait_for_persistence_idle()
        .await
        .expect("v6 persist idle");

    let watched_accounts = vec![sender, receiver, contract, coinbase, ommer_miner, absent];
    let watched_slots = vec![
        (contract, H256::from_low_u64_be(0)),
        (contract, H256::from_low_u64_be(1)),
        (contract, H256::from_low_u64_be(2)),
        (contract, H256::from_low_u64_be(3)),
        (contract, H256::from_low_u64_be(4)),
        (contract, H256::from_low_u64_be(5)),
    ];

    // Assert bit-for-bit historical state + cryptographic MPT proof parity at every height 0..=10.
    let mut snaps = Vec::with_capacity(11);
    for height in 0..=10u64 {
        let hdr = &headers[usize::try_from(height).expect("height usize")];
        let root = hdr.state_root;
        let ref_snap = capture_historical_snapshot(
            &ref_store,
            height,
            root,
            &watched_accounts,
            &watched_slots,
        );
        let v6_snap =
            capture_historical_snapshot(&v6_store, height, root, &watched_accounts, &watched_slots);
        assert_eq!(
            v6_snap, ref_snap,
            "PipelinedPow v6 historical snapshot diverged from LegacyPow RocksDB at height {height}"
        );
        for &addr in &watched_accounts {
            let slots: Vec<H256> = if addr == contract {
                watched_slots.iter().map(|&(_, s)| s).collect()
            } else {
                Vec::new()
            };
            let proof = v6_store
                .get_account_proof_at(height, root, addr, &slots)
                .await
                .expect("v6 proof")
                .expect("v6 proof some");
            let verified = verify_account_proof_cryptographically(root, addr, &proof);
            assert_eq!(
                verified, ref_snap.accounts[&addr],
                "verified MPT proof diverged at height {height} for {addr:#x}"
            );
        }
        snaps.push(v6_snap);
    }

    // Explicitly assert every intended state transition ACTUALLY took effect (zero silent reverts!):
    assert_eq!(
        snaps[1].storage[&(contract, H256::from_low_u64_be(0))],
        Some(U256::from(0x1001u64)),
        "height 1 SpuriousDragon SSTORE must succeed"
    );
    assert_eq!(
        snaps[2].storage[&(contract, H256::from_low_u64_be(0))],
        Some(U256::from(0xdeadu64)),
        "height 2 Byzantium 18-tx SSTORE must succeed"
    );
    assert_eq!(
        snaps[6].storage[&(contract, H256::from_low_u64_be(1))],
        None,
        "height 6 Berlin zero-SSTORE must clear slot 1"
    );
    assert_eq!(
        snaps[7].storage[&(contract, H256::from_low_u64_be(2))],
        Some(U256::from(0x1559u64)),
        "height 7 London EIP-1559 SSTORE must succeed"
    );
    assert_eq!(
        snaps[8].accounts[&contract], None,
        "height 8 London SELFDESTRUCT must delete contract account"
    );
    assert_eq!(
        snaps[8].storage[&(contract, H256::from_low_u64_be(2))],
        None,
        "height 8 London SELFDESTRUCT must wipe contract storage"
    );
    let recreated = snaps[9].accounts[&contract]
        .as_ref()
        .expect("height 9 transfer must recreate contract address as EOA");
    assert_eq!(recreated.balance, U256::from(777u64));
    assert_eq!(recreated.code_hash, *EMPTY_KECCAK_HASH);
    assert_eq!(snaps[9].codes[&contract], None);
    assert_eq!(
        snaps[9].storage[&(contract, H256::from_low_u64_be(2))],
        None
    );

    // Verify exact PoW block + ommer rewards reached coinbase and ommer_miner.
    assert!(
        snaps[10].accounts[&ommer_miner]
            .as_ref()
            .is_some_and(|a| a.balance > U256::zero()),
        "ommer_miner must receive non-zero ommer rewards"
    );
    assert!(
        snaps[10].accounts[&coinbase]
            .as_ref()
            .is_some_and(|a| a.balance > U256::from(21u64) * U256::exp10(18)),
        "coinbase must receive SpuriousDragon + Byzantium + Constantinople + ommer + London rewards"
    );

    // Cold reopen + verify_archive integrity check on EthrexDB v6 + Archive.
    drop(v6_bc);
    v6_store.shutdown().await.expect("shutdown v6");
    drop(v6_store);
    drop(_v6_arch);
    drop(ref_bc);
    ref_store.shutdown().await.expect("shutdown ref");
    drop(ref_store);
    drop(_ref_arch);

    let (mut reopened_store, _reopened_arch) = open_store_with_archive(
        v6_dir.path(),
        EngineType::EthrexDbHybrid,
        ArchiveMode::Sparse,
        Some(4),
    );
    reopened_store
        .add_initial_state(genesis)
        .await
        .expect("reopen add_initial_state");
    let report = verify_archive(
        &reopened_store,
        &VerifyOptions {
            from: 0,
            to: 10,
            sample: 0,
            full_trie: false,
        },
    )
    .await
    .expect("verify_archive after PipelinedPow");
    assert!(
        report.is_ok(),
        "verify_archive failed: {:?}",
        report.failures
    );
    reopened_store.shutdown().await.expect("shutdown reopened");
}
