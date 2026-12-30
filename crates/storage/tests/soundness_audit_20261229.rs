//! Independent soundness audit (2026-12-29) failing reproduction tests for `ethrex-storage`.
//!
//! Each test asserts the required sound invariant and FAILS against `1d9fd957c` to prove
//! the corresponding High finding without modifying any product code.
#![cfg(feature = "ethrexdb")]
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::{collections::BTreeMap, fs, os::unix::fs::FileExt, sync::Arc};

use bytes::Bytes;
use ethrex_common::{
    Address, H256, U256,
    constants::DEFAULT_OMMERS_HASH,
    types::{
        AccountInfo, AccountUpdate, Block, BlockBody, BlockHeader, Genesis, GenesisAccount,
        compute_transactions_root,
    },
};
use ethrex_crypto::NativeCrypto;
use ethrex_storage::{
    EngineType, Store,
    api::tables::RECEIPTS_V2,
    integrity::{IntegrityOptions, check_history_read_only},
};
use ethrexdb::{
    AlignedPage, Config as DbConfig, Database, PAGE_SIZE, PosixFileStore,
    key::KeyTag,
    merkle_v2::{MptChildRef, SubtreeSummary},
    page::{
        KvPageView, OrdinaryHeader, PageKind, RootPage, encode_data_page_for_format, page_crc32c,
    },
};

fn build_multi_bucket_genesis() -> (Genesis, Address, Address) {
    let mut alloc = BTreeMap::new();
    // 256 accounts guarantee dense D=3 StateMerkleAnchors across many buckets in `merkle_root`.
    for i in 0..256u64 {
        let addr = Address::from_low_u64_be(i + 1);
        alloc.insert(
            addr,
            GenesisAccount {
                code: Bytes::new(),
                storage: BTreeMap::new(),
                balance: U256::from(1_000_000u64 + i),
                nonce: 1,
            },
        );
    }
    let genesis = Genesis {
        alloc,
        gas_limit: 30_000_000,
        ..Default::default()
    };
    (
        genesis,
        Address::from_low_u64_be(1),
        Address::from_low_u64_be(2),
    )
}

/// Corrupt ONE stored `StateMerkleAnchor` hash inside `merkle_root` of `ethrexdb.dat`
/// (recomputing only the page CRC32C so the B-tree page itself is structurally valid),
/// while leaving ALL `FlatAccount` rows and `RootPage.state_root` completely untouched.
/// Returns the 3-nibble bucket prefix of the corrupted anchor.
fn corrupt_one_merkle_root_anchor(db_path: &std::path::Path) -> Vec<u8> {
    let file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(db_path)
        .unwrap();
    let len = file.metadata().unwrap().len();
    let mut page0 = AlignedPage([0; PAGE_SIZE]);
    let mut page1 = AlignedPage([0; PAGE_SIZE]);
    file.read_exact_at(&mut page0.0, 0).unwrap();
    file.read_exact_at(&mut page1.0, PAGE_SIZE as u64).unwrap();
    let r0 = RootPage::decode_with_major(&page0, 0).ok();
    let r1 = RootPage::decode_with_major(&page1, 1).ok();
    let (root, _major) = match (r0, r1) {
        (Some(a), Some(b)) => {
            if a.0.generation >= b.0.generation {
                a
            } else {
                b
            }
        }
        (Some(a), None) => a,
        (None, Some(b)) => b,
        (None, None) => panic!("no valid root page"),
    };
    assert!(
        !root.merkle_root.is_null(),
        "expected non-null merkle_root in Format v6 DB"
    );

    // Walk `merkle_root` to find a leaf page containing a `StateMerkleAnchor`.
    let mut stack = vec![root.merkle_root];
    while let Some(pref) = stack.pop() {
        let off = pref.id * PAGE_SIZE as u64;
        assert!(off + PAGE_SIZE as u64 <= len);
        let mut raw = AlignedPage([0; PAGE_SIZE]);
        file.read_exact_at(&mut raw.0, off).unwrap();
        let hdr = OrdinaryHeader::decode_and_verify(&raw, Some(pref)).unwrap();
        match hdr.kind {
            PageKind::FanOut => {
                let fan = ethrexdb::page::FanOutPageView::decode(&raw, Some(pref), None).unwrap();
                for (_, child, _) in fan.iter_non_null() {
                    stack.push(child);
                }
            }
            PageKind::Branch | PageKind::BranchV3 => {
                let pv = KvPageView::decode(&raw, Some(pref), None, None).unwrap();
                for (_, child) in pv.to_branch_entries() {
                    stack.push(child);
                }
            }
            PageKind::Data | PageKind::DataV5 => {
                let pv = KvPageView::decode(&raw, Some(pref), None, None).unwrap();
                let mut entries = pv.to_data_entries();
                let mut corrupted_prefix = None;
                let flip_ref = |branch_ref: MptChildRef| match branch_ref {
                    MptChildRef::Hash(mut h) => {
                        h.0[0] ^= 0x55;
                        MptChildRef::Hash(h)
                    }
                    MptChildRef::Inline { len, mut bytes } => {
                        bytes[0] ^= 0x55;
                        MptChildRef::Inline { len, bytes }
                    }
                    MptChildRef::Empty => MptChildRef::Empty,
                };
                for (key, val) in &mut entries {
                    if key.tag == KeyTag::StateMerkleAnchor && key.path.len() == 3 {
                        let summary = SubtreeSummary::decode_for_format(val, true).unwrap();
                        let tampered = match summary {
                            SubtreeSummary::SingleLeaf { key: k, value_rlp } => {
                                let mut bytes = value_rlp.as_slice().to_vec();
                                *bytes.last_mut().unwrap() ^= 0x55;
                                SubtreeSummary::SingleLeaf {
                                    key: k,
                                    value_rlp: bytes.into(),
                                }
                            }
                            SubtreeSummary::HashedSingleLeaf {
                                key: k,
                                mut leaf_hash,
                                child_depth,
                            } => {
                                leaf_hash.0[0] ^= 0x55;
                                SubtreeSummary::HashedSingleLeaf {
                                    key: k,
                                    leaf_hash,
                                    child_depth,
                                }
                            }
                            SubtreeSummary::BranchAt {
                                branch_path,
                                branch_ref,
                            } => SubtreeSummary::BranchAt {
                                branch_path,
                                branch_ref: flip_ref(branch_ref),
                            },
                            SubtreeSummary::SplitBranchAt {
                                branch_path,
                                branch_ref,
                            } => SubtreeSummary::SplitBranchAt {
                                branch_path,
                                branch_ref: flip_ref(branch_ref),
                            },
                            SubtreeSummary::CoLocatedSplitBranchAt {
                                branch_path,
                                branch_ref,
                            } => SubtreeSummary::CoLocatedSplitBranchAt {
                                branch_path,
                                branch_ref: flip_ref(branch_ref),
                            },
                            other => panic!("unexpected anchor summary variant: {other:?}"),
                        };
                        *val = tampered.encode_v4();
                        corrupted_prefix =
                            Some((0..key.path.len()).map(|i| key.path.get(i)).collect());
                        break;
                    }
                }
                if let Some(prefix) = corrupted_prefix {
                    let borrowed: Vec<_> = entries
                        .iter()
                        .map(|(k, v)| (*k, v.as_slice()))
                        .collect();
                    let mut new_page = encode_data_page_for_format(
                        hdr.kind == PageKind::DataV5,
                        hdr.own_ref,
                        &borrowed,
                    )
                    .unwrap();
                    let crc = page_crc32c(&new_page.0, 8);
                    new_page.0[8..12].copy_from_slice(&crc.to_le_bytes());
                    file.write_all_at(&new_page.0, off).unwrap();
                    file.sync_all().unwrap();
                    return prefix;
                }
            }
            _ => {}
        }
    }
    panic!("no D=3 StateMerkleAnchor found in merkle_root");
}

/// HIGH-1 (Prior Audit Blind Spot B1 — STILL OPEN at `1d9fd957c`):
/// 1. Corrupting a stored `StateMerkleAnchor` hash in `merkle_root` leaves all `FlatAccount` rows
///    and `RootPage.state_root` valid.
/// 2. `check_history_read_only(deep=true)`, `db.scrub_all_pages()`, and `db.verify_inline_merkle_v2()`
///    ALL pass green!
/// 3. Committing a normal next block updating an account in a *different* D=3 bucket then causes
///    EthrexDB's incremental Merkle root to compute a WRONG `state_root` (consensus divergence!).
#[tokio::test]
async fn high_b1_check_db_deep_must_catch_corrupted_state_merkle_anchor() {
    let dir = tempfile::tempdir().unwrap();
    let (genesis, addr_a, addr_b) = build_multi_bucket_genesis();
    let genesis_header = {
        let mut store =
            Store::new(dir.path().to_str().unwrap(), EngineType::EthrexDbPureRust).unwrap();
        store.add_initial_state(genesis).await.unwrap();
        let hdr = store.get_block_header(0).unwrap().unwrap();
        store.shutdown().await.unwrap();
        hdr
    };

    // Step A: Compute the TRUE block-1 state_root on a clean uncorrupted copy of genesis.
    let copy_dir = |src: &std::path::Path, dst: &std::path::Path| {
        for entry in fs::read_dir(src).unwrap() {
            let entry = entry.unwrap();
            let target = dst.join(entry.file_name());
            if entry.file_type().unwrap().is_dir() {
                fs::create_dir_all(&target).unwrap();
                for sub in fs::read_dir(entry.path()).unwrap() {
                    let sub = sub.unwrap();
                    fs::copy(sub.path(), target.join(sub.file_name())).unwrap();
                }
            } else {
                fs::copy(entry.path(), target).unwrap();
            }
        }
    };
    let clean_dir = tempfile::tempdir().unwrap();
    copy_dir(dir.path(), clean_dir.path());

    let state_file = dir.path().join("ethrexdb.dat");
    let corrupted_bucket = corrupt_one_merkle_root_anchor(&state_file);

    // Pick an account in a DIFFERENT D=3 bucket than the corrupted anchor.
    let target_addr = [addr_a, addr_b]
        .into_iter()
        .find(|addr| {
            let h = ethrex_crypto::keccak::keccak_hash(addr.as_bytes());
            let nibs = vec![h[0] >> 4, h[0] & 0x0f, h[1] >> 4];
            nibs != corrupted_bucket
        })
        .unwrap();

    let make_update = || AccountUpdate {
        address: target_addr,
        removed: false,
        info: Some(AccountInfo {
            code_hash: *ethrex_common::constants::EMPTY_KECCAK_HASH,
            balance: U256::from(9_999_999u64),
            nonce: 2,
        }),
        code: None,
        added_storage: Default::default(),
        removed_storage: false,
    };

    let clean_root = {
        let store =
            Store::new(clean_dir.path().to_str().unwrap(), EngineType::EthrexDbPureRust).unwrap();
        let out = store
            .commit_flat_v2_block(
                0,
                genesis_header.hash(),
                genesis_header.state_root,
                1,
                H256::repeat_byte(0x42),
                None,
                &[make_update()],
            )
            .unwrap();
        store.shutdown().await.unwrap();
        out.0
    };

    // Step B: Prove the silent consensus split on the corrupted copy!
    let split_dir = tempfile::tempdir().unwrap();
    copy_dir(dir.path(), split_dir.path());
    let poisoned_root = {
        let store =
            Store::new(split_dir.path().to_str().unwrap(), EngineType::EthrexDbPureRust).unwrap();
        let out = store
            .commit_flat_v2_block(
                0,
                genesis_header.hash(),
                genesis_header.state_root,
                1,
                H256::repeat_byte(0x42),
                None,
                &[make_update()],
            )
            .unwrap();
        store.shutdown().await.unwrap();
        out.0
    };
    assert_ne!(
        poisoned_root, clean_root,
        "poisoned StateMerkleAnchor must cause EthrexDB to compute a wrong state_root on block 1"
    );

    // Also confirm `scrub_all_pages()` and `verify_inline_merkle_v2()` both pass green!
    {
        let pstore = PosixFileStore::open_read_only_shared_lock(&state_file).unwrap();
        let db = Database::open_read_only(
            Arc::new(pstore),
            DbConfig::default().async_checkpoint(false),
        )
        .unwrap();
        assert_eq!(
            db.verify_inline_merkle_v2().unwrap().0,
            genesis_header.state_root.0
        );
        assert!(db.scrub_all_pages().is_ok());
    }

    // Step C: Assert the required sound invariant: `check-db --deep` MUST catch the corrupted
    // anchor BEFORE any block executes!
    let deep_opts = IntegrityOptions {
        deep: true,
        workers: 2,
        progress_interval: None,
        ..Default::default()
    };
    let report = check_history_read_only(dir.path(), &deep_opts);
    assert!(
        report.is_err() || !report.as_ref().unwrap().is_consistent(),
        "SOUNDNESS FAILURE (B1): check-db --deep, scrub_all_pages(), and verify_inline_merkle_v2() ALL passed green on a DB with a poisoned StateMerkleAnchor (bucket={corrupted_bucket:?}), yet committing a normal next block produced a WRONG state_root ({poisoned_root:#x} != true {clean_root:#x})!"
    );
}

/// HIGH-3 (`crates/storage/backend/pure_rust_history.rs:3705-3712, 3980, 8046, 8297`;
/// `crates/storage/backend/pure_rust_index.rs:1196`):
/// `commit_ops_with_pre_hook` Step 5 catches and swallows compaction errors (`warn!` + `Ok(())`),
/// and 11 `.sync_all()` call sites bypass `HistoryDirHandle::sync_file()`, never creating
/// `chain_history/writeback.taint`.
#[tokio::test]
async fn high_stor1_compaction_failure_must_not_be_silently_swallowed() {
    let dir = tempfile::tempdir().unwrap();
    let (genesis, _, _) = build_multi_bucket_genesis();
    let mut store =
        Store::new(dir.path().to_str().unwrap(), EngineType::EthrexDbPureRust).unwrap();
    store.add_initial_state(genesis).await.unwrap();

    // Pre-create a non-empty directory at `chain_history/manifest.bin.tmp` so `compact_manifest_locked`
    // fails when Step 5 compaction triggers during `commit_ops_with_pre_hook`.
    let blocker = dir.path().join("chain_history/manifest.bin.tmp");
    fs::create_dir_all(&blocker).unwrap();
    fs::write(blocker.join("keep"), b"x").unwrap();

    // Write enough entries to cross `sst_flush_threshold_entries` / `WAL_COMPACT_THRESHOLD_BYTES`
    // (default `sst_flush_threshold_entries = 100_000` or WAL >= 64 MiB — write 65 MiB in 1 MiB rows).
    let payload = vec![0xcd; 1024 * 1024];
    let mut saw_error = false;
    for i in 0..70u64 {
        let mut key = vec![0u8; 32];
        key[..8].copy_from_slice(&i.to_be_bytes());
        if store.write(RECEIPTS_V2, key, payload.clone()).is_err() {
            saw_error = true;
            break;
        }
    }
    let taint_exists = dir.path().join("chain_history/writeback.taint").exists();
    let _ = fs::remove_dir_all(&blocker);
    assert!(
        saw_error || taint_exists,
        "SOUNDNESS FAILURE (STOR-1): Step 5 manifest compaction failed inside commit_ops_with_pre_hook, yet every write returned Ok(()) and no writeback.taint was created!"
    );
}

/// HIGH-4 (`cmd/ethrex/l2/command.rs:770-776, 990-997`):
/// `ethrex l2 revert-batch --delete-blocks` runs `forkchoice_update` + `remove_blocks_after`
/// and drops `Store` WITHOUT calling `store.shutdown().await?` (or `begin_l2_rewind`/`sync_wal`),
/// after SQLite `rollup_store.revert_to_batch` has already committed durably.
/// Simulating power loss right after exit 0 (truncating unsynced WAL bytes past `durable.bin`)
/// resurrects the "deleted" blocks and old canonical head!
#[tokio::test]
async fn high_stor2_l2_revert_delete_blocks_must_survive_power_loss_without_shutdown() {
    let dir = tempfile::tempdir().unwrap();
    let (genesis, _, _) = build_multi_bucket_genesis();
    let h1: BlockHeader;
    {
        let mut store =
            Store::new(dir.path().to_str().unwrap(), EngineType::EthrexDbPureRust).unwrap();
        store.add_initial_state(genesis).await.unwrap();
        let mut parent = store.get_block_header(0).unwrap().unwrap();
        let mut canonical = Vec::new();
        let mut first = None;
        for number in 1..=3u64 {
            let header = BlockHeader {
                parent_hash: parent.hash(),
                number,
                gas_limit: parent.gas_limit,
                timestamp: parent.timestamp + 12,
                state_root: parent.state_root,
                transactions_root: compute_transactions_root(&[], &NativeCrypto),
                ommers_hash: *DEFAULT_OMMERS_HASH,
                ..Default::default()
            };
            if number == 1 {
                first = Some(header.clone());
            }
            store
                .commit_flat_v2_block(
                    parent.number,
                    parent.hash(),
                    parent.state_root,
                    number,
                    header.hash(),
                    None,
                    &[],
                )
                .unwrap();
            store
                .add_block(Block::new(header.clone(), BlockBody::default()))
                .await
                .unwrap();
            canonical.push((number, header.hash()));
            parent = header;
        }
        store
            .forkchoice_update(canonical, 3, parent.hash(), None, None)
            .await
            .unwrap();
        // Checkpoint durable state at block 1 (matching a node whose last sealed batch was block 1,
        // or where blocks 2..=3 were not yet checkpointed into ethrexdb.dat).
        store
            .checkpoint_inline_merkle_v2_through(first.as_ref().unwrap().hash())
            .unwrap();
        store.shutdown().await.unwrap();
        h1 = first.unwrap();
    }

    // Reopen and run the EXACT sequence of `cmd/ethrex/l2/command.rs:774-776, 990-997`
    // (`delete_blocks_after` followed by dropping `store` WITHOUT `store.shutdown().await`).
    {
        let store =
            Store::new(dir.path().to_str().unwrap(), EngineType::EthrexDbPureRust).unwrap();
        store
            .forkchoice_update(vec![], h1.number, h1.hash(), None, None)
            .await
            .unwrap();
        store.remove_blocks_after(h1.number).await.unwrap();
        drop(store);
    }

    // Simulate power loss immediately after `revert-batch --delete-blocks` returns exit 0:
    // keep ONLY the durable WAL prefix recorded in `chain_history/durable.bin`.
    let hist = dir.path().join("chain_history");
    let durable = fs::read(hist.join("durable.bin")).unwrap();
    assert_eq!(&durable[0..4], b"EDBD");
    let durable_wal_id = u64::from_le_bytes(durable[4..12].try_into().unwrap());
    let durable_wal_len = u64::from_le_bytes(durable[12..20].try_into().unwrap());
    let wal_path = hist.join(format!("wal-{durable_wal_id:06}.log"));
    let actual_wal_len = fs::metadata(&wal_path).unwrap().len();
    if actual_wal_len > durable_wal_len {
        fs::OpenOptions::new()
            .write(true)
            .open(&wal_path)
            .unwrap()
            .set_len(durable_wal_len)
            .unwrap();
    }

    // Reopen after simulated power loss: canonical head MUST still be block 1, not resurrected block 3!
    let store = Store::new(dir.path().to_str().unwrap(), EngineType::EthrexDbPureRust).unwrap();
    let latest = store.get_latest_block_number().unwrap();
    let b2 = store.get_block_header(2).unwrap().is_some();
    let b3 = store.get_block_header(3).unwrap().is_some();
    eprintln!("STOR-2 debug: durable_wal_id={durable_wal_id} durable_wal_len={durable_wal_len} actual_wal_len={actual_wal_len} latest={latest} has_b2={b2} has_b3={b3}");
    store.shutdown().await.unwrap();
    assert!(
        latest == 1 && !b2 && !b3,
        "SOUNDNESS FAILURE (STOR-2): dropping Store without shutdown() in `revert-batch --delete-blocks` left WAL unsynced (durable_wal_len={durable_wal_len} < actual={actual_wal_len}); after power loss head={latest}, has_b2={b2}, has_b3={b3}!"
    );
}
