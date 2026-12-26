//! Archive lifecycle at the storage layer: blocks with every shape of state change, committed
//! past the cache edge, then read back at every block against what the node saw while each
//! block was still live.

mod common;

use std::path::Path;

use bytes::Bytes;
use common::{
    Snapshot, Tracked, add_synthetic_block, make_canonical, new_node, open_store, snapshot,
    verify_account_proof,
};
use ethrex_archive::{ArchiveMode, HistorySchema, RocksDbArchiveStore};
use ethrex_common::{
    Address, H160, H256, U256,
    constants::EMPTY_KECCAK_HASH,
    types::{AccountInfo, AccountState, AccountUpdate, BlockHeader, Code},
    utils::keccak,
};
use ethrex_crypto::NativeCrypto;
use ethrex_rlp::encode::RLPEncode;
use ethrex_storage::{
    ArchiveBackend, ArchiveCommitLayer, Store, apply_prefix, store::AccountProof,
};
use ethrex_trie::Nibbles;

/// EOA whose balance changes in every non-empty block.
const A: Address = H160([0xa1; 20]);
/// EOA whose nonce moves every other block.
const B: Address = H160([0xb2; 20]);
/// Contract deployed at block 3; its slots are created, updated, zeroed and re-created.
const C: Address = H160([0xc3; 20]);
/// Contract whose storage is wiped and rewritten: created at block 5 with slots 1 and 2,
/// self-destructed at 40, re-created at 44 with slot 2 only, re-created over itself at 60
/// with slot 3 only (storage wiped in place), self-destructed at 80, re-created at 90 with
/// slot 4 only. No incarnation may read a slot an earlier one wrote.
const D: Address = H160([0xd4; 20]);
/// Contract created at block 80, so that block applies two storage accounts at once.
const F: Address = H160([0xf6; 20]);
/// Account created at block 10, removed at block 70, re-created at block 100.
const E: Address = H160([0xe5; 20]);
/// Never exists.
const NEVER: Address = H160([0x99; 20]);
/// A genesis account no block touches, so every read of it falls through to the disk.
const GENESIS_ACCOUNT: Address = H160([
    0x0c, 0x2c, 0x51, 0xa0, 0x99, 0x0a, 0xee, 0x1d, 0x73, 0xc1, 0x22, 0x8d, 0xe1, 0x58, 0x68, 0x83,
    0x41, 0x55, 0x75, 0x08,
]);

/// Blocks with no state change: they get no trie layer, so the archive has no entry for them.
const EMPTY_BLOCKS: [u64; 4] = [15, 25, 77, 140];
/// Built before the first forkchoice update, so its first commit spans many layers.
const FIRST_BATCH: u64 = 140;
/// Head of the chain; each block after `FIRST_BATCH` commits on its own.
const HEAD: u64 = 175;

fn slot(n: u64) -> H256 {
    H256::from_low_u64_be(n)
}

fn tracked() -> Tracked {
    Tracked {
        accounts: vec![A, B, C, D, E, NEVER, GENESIS_ACCOUNT],
        slots: [1, 2, 3, 4, 99]
            .into_iter()
            .map(|n| (C, slot(n)))
            .chain([1, 2, 99, 3, 4].into_iter().map(|n| (D, slot(n))))
            .collect(),
    }
}

fn eoa(balance: u64, nonce: u64) -> AccountInfo {
    AccountInfo {
        code_hash: *EMPTY_KECCAK_HASH,
        balance: U256::from(balance),
        nonce,
    }
}

fn contract_code(tag: u8) -> Code {
    // PUSH1 tag, PUSH1 0, SSTORE, STOP
    Code::from_bytecode(
        Bytes::from(vec![0x60, tag, 0x60, 0x00, 0x55, 0x00]),
        &NativeCrypto,
    )
}

fn with_storage(mut update: AccountUpdate, slots: &[(u64, u64)]) -> AccountUpdate {
    for (key, value) in slots {
        update.added_storage.insert(slot(*key), U256::from(*value));
    }
    update
}

/// The state change of block `n`.
fn updates_for(n: u64) -> Vec<AccountUpdate> {
    if EMPTY_BLOCKS.contains(&n) {
        return Vec::new();
    }
    let mut updates = Vec::new();
    updates.push(AccountUpdate {
        info: Some(eoa(n * 1_000, 0)),
        ..AccountUpdate::new(A)
    });
    if n.is_multiple_of(2) {
        updates.push(AccountUpdate {
            info: Some(eoa(1, n / 2)),
            ..AccountUpdate::new(B)
        });
    }

    let mut c = AccountUpdate::new(C);
    match n {
        3 => {
            let code = contract_code(0xc3);
            c.info = Some(AccountInfo {
                code_hash: code.hash,
                balance: U256::zero(),
                nonce: 1,
            });
            c.code = Some(code);
            c = with_storage(c, &[(1, 100), (2, 200), (3, 300)]);
        }
        20 => c = with_storage(c, &[(2, 0)]),
        30 => c = with_storage(c, &[(2, 222)]),
        50 => c = with_storage(c, &[(3, 333)]),
        120 => c = with_storage(c, &[(4, 44)]),
        _ => {}
    }
    if n > 3 && n.is_multiple_of(5) {
        c = with_storage(c, &[(1, n)]);
    }
    if c.info.is_some() || !c.added_storage.is_empty() {
        updates.push(c);
    }

    match n {
        5 => {
            let code = contract_code(0xd4);
            let mut d = AccountUpdate::new(D);
            d.info = Some(AccountInfo {
                code_hash: code.hash,
                balance: U256::from(5),
                nonce: 1,
            });
            d.code = Some(code);
            updates.push(with_storage(d, &[(1, 7), (2, 9)]));
        }
        40 | 80 => updates.push(AccountUpdate {
            removed: true,
            ..AccountUpdate::new(D)
        }),
        44 | 60 | 90 => {
            let code = contract_code(0xd5);
            let mut d = AccountUpdate::new(D);
            d.info = Some(AccountInfo {
                code_hash: code.hash,
                balance: U256::from(n),
                nonce: 1,
            });
            d.code = Some(code);
            // 60 re-creates the contract over its live self: the update wipes its storage.
            d.removed_storage = n == 60;
            let slots: &[(u64, u64)] = match n {
                44 => &[(2, 55)],
                60 => &[(3, 33)],
                _ => &[(4, 44)],
            };
            updates.push(with_storage(d, slots));
        }
        _ => {}
    }
    if n == 80 {
        updates.push(with_storage(AccountUpdate::new(F), &[(1, 1)]));
    }

    match n {
        10 => updates.push(AccountUpdate {
            info: Some(eoa(10, 0)),
            ..AccountUpdate::new(E)
        }),
        70 => updates.push(AccountUpdate {
            removed: true,
            ..AccountUpdate::new(E)
        }),
        100 => updates.push(AccountUpdate {
            info: Some(eoa(100, 3)),
            ..AccountUpdate::new(E)
        }),
        _ => {}
    }
    updates
}

/// What a block looked like while it was live.
struct Recorded {
    header: BlockHeader,
    snapshot: Snapshot,
    proofs: Vec<(Address, Vec<H256>, AccountProof)>,
}

fn proof_requests() -> Vec<(Address, Vec<H256>)> {
    vec![
        (A, vec![]),
        (C, vec![slot(1), slot(2), slot(3), slot(4), slot(99)]),
        (D, vec![slot(1), slot(2), slot(3), slot(4)]),
        (E, vec![]),
        (NEVER, vec![slot(1)]),
        (GENESIS_ACCOUNT, vec![slot(0)]),
    ]
}

async fn record(store: &Store, header: BlockHeader, with_proofs: bool) -> Recorded {
    let view = store
        .state_view(header.state_root)
        .expect("open live view")
        .expect("block state is live right after it is added");
    assert!(!view.is_historical());
    let snapshot = snapshot(&view, &tracked());
    let mut proofs = Vec::new();
    if with_proofs {
        for (address, keys) in proof_requests() {
            let proof = store
                .get_account_proof(header.state_root, address, &keys)
                .await
                .expect("live proof")
                .expect("live proof available");
            proofs.push((address, keys, proof));
        }
    }
    Recorded {
        header,
        snapshot,
        proofs,
    }
}

/// Builds the chain to `HEAD`, recording every block while it is live.
async fn build_chain(store: &Store, with_proofs: bool) -> Vec<Recorded> {
    let genesis = store
        .get_block_header(0)
        .expect("read genesis")
        .expect("genesis stored");
    let mut chain = vec![record(store, genesis, with_proofs).await];
    for n in 1..=HEAD {
        let parent = chain[(n - 1) as usize].header.clone();
        let header = add_synthetic_block(store, &parent, &updates_for(n));
        chain.push(record(store, header, with_proofs).await);
        // One forkchoice update for the first batch (a many-layer commit), then one per block
        // (single-layer commits).
        if n >= FIRST_BATCH {
            let headers: Vec<BlockHeader> = chain[1..]
                .iter()
                .map(|block| block.header.clone())
                .collect();
            make_canonical(store, &headers).await;
        }
    }
    chain
}

fn assert_proofs_equal(expected: &AccountProof, actual: &AccountProof, context: &str) {
    assert_eq!(
        expected.proof, actual.proof,
        "{context}: account proof nodes"
    );
    assert_eq!(expected.account, actual.account, "{context}: account");
    assert_eq!(
        expected.storage_proof.len(),
        actual.storage_proof.len(),
        "{context}: storage proof count"
    );
    for (expected, actual) in expected.storage_proof.iter().zip(&actual.storage_proof) {
        assert_eq!(expected.key, actual.key, "{context}: storage key");
        assert_eq!(expected.value, actual.value, "{context}: storage value");
        assert_eq!(
            expected.proof, actual.proof,
            "{context}: storage proof nodes"
        );
    }
}

/// Reads every block back and checks it against what was recorded while it was live.
async fn check_every_block(
    store: &Store,
    archive: &RocksDbArchiveStore,
    chain: &[Recorded],
    expect_proofs: bool,
) -> u64 {
    let edge = store
        .disk_edge_block()
        .expect("read disk edge")
        .expect("state committed");
    assert!(
        (HEAD - 128 - 1..=HEAD).contains(&edge),
        "the head should sit about one commit threshold above the disk edge, edge {edge}"
    );
    assert_eq!(
        archive.highest_archived_block().expect("bounds"),
        Some(edge)
    );
    assert_eq!(archive.oldest_archived_block().expect("bounds"), Some(0));
    assert_eq!(
        store.archive_state_bounds().expect("bounds"),
        Some((0, expect_proofs))
    );

    for block in chain {
        let n = block.header.number;
        let root = block.header.state_root;
        let context = format!("block {n}");

        let view = store
            .state_view_at(n, root)
            .expect("open view")
            .unwrap_or_else(|| panic!("{context}: state must be readable"));
        assert_eq!(snapshot(&view, &tracked()), block.snapshot, "{context}");
        assert!(
            store.has_historical_state_at(n, root).expect("has"),
            "{context}"
        );

        // Applying the next block's updates on this block's tries, pinned once for the state
        // trie and every storage trie, reproduces the next block's root.
        if n < HEAD {
            let next = &chain[(n + 1) as usize].header;
            let applied = store
                .apply_account_updates_at(n, root, &updates_for(n + 1))
                .expect("apply updates");
            if expect_proofs || n >= edge {
                assert_eq!(
                    applied.expect("tries available").state_trie_hash,
                    next.state_root,
                    "{context}: applying block {} on it",
                    n + 1
                );
            } else {
                assert!(applied.is_none(), "{context}: plain archives keep no tries");
            }
        }

        if n < edge {
            // Pruned from the live state: only the archive serves it.
            assert!(!store.has_state_root(root).expect("has"), "{context}");
            assert!(view.is_historical(), "{context}");
            // Another archived block's root, or an arbitrary one, is refused rather than
            // answered with this block's state. (Live roots are served by root alone.)
            let other_block = if n == 0 { 1 } else { n - 1 };
            let other_root = chain[other_block as usize].header.state_root;
            let mut foreign_roots = vec![H256::repeat_byte(0x42)];
            if other_root != root {
                foreign_roots.push(other_root);
            }
            for foreign in foreign_roots {
                assert!(
                    store.state_view_at(n, foreign).expect("open").is_none(),
                    "{context}: a foreign root must be refused"
                );
                assert!(
                    !store.has_historical_state_at(n, foreign).expect("has"),
                    "{context}"
                );
            }
        } else {
            assert!(store.has_state_root(root).expect("has"), "{context}");
            assert!(!view.is_historical(), "{context}");
        }

        for (address, keys, live_proof) in &block.proofs {
            let proof = store
                .get_account_proof_at(n, root, *address, keys)
                .await
                .expect("historical proof");
            if !expect_proofs && n < edge {
                assert!(proof.is_none(), "{context}: plain mode keeps no trie nodes");
                continue;
            }
            let proof = proof.unwrap_or_else(|| panic!("{context}: proof available"));
            assert_proofs_equal(live_proof, &proof, &context);
            let (account, values) = verify_account_proof(root, *address, &proof);
            assert_eq!(account, live_proof.account, "{context}: proven account");
            for (value, slot_proof) in values.iter().zip(&live_proof.storage_proof) {
                assert_eq!(*value, slot_proof.value, "{context}: proven slot");
                // The flat read of a tracked slot must agree with the trie walk.
                if let Some(index) = tracked()
                    .slots
                    .iter()
                    .position(|tracked_slot| *tracked_slot == (*address, slot_proof.key))
                {
                    assert_eq!(
                        block.snapshot.slots[index].unwrap_or_default(),
                        *value,
                        "{context}: flat read of {address:#x} slot {:#x} disagrees with its proof",
                        slot_proof.key
                    );
                }
            }
        }
    }
    edge
}

/// Values at old blocks must differ from the head's, or a read that silently fell through
/// to live state would pass.
fn assert_history_differs_from_head(chain: &[Recorded]) {
    let head = &chain[HEAD as usize].snapshot;
    for n in [1u64, 4, 6, 12, 21, 35, 45] {
        assert_ne!(
            &chain[n as usize].snapshot, head,
            "block {n} looks like the head"
        );
    }
    // Spot checks of the scenario itself.
    let at = |n: u64| &chain[n as usize].snapshot;
    let c_slot = |n: u64, s: usize| at(n).slots[s];
    assert_eq!(c_slot(2, 0), None, "C does not exist before block 3");
    assert_eq!(c_slot(3, 1), Some(U256::from(200)));
    assert_eq!(c_slot(20, 1), None, "slot 2 zeroed at block 20");
    assert_eq!(
        c_slot(30, 1),
        Some(U256::from(222)),
        "slot 2 re-created at 30"
    );
    assert!(at(39).accounts[3].is_some() && at(40).accounts[3].is_none());
    assert_eq!(
        at(39).slots[5],
        Some(U256::from(7)),
        "D's slot before the self-destruct"
    );
    assert_eq!(at(40).slots[5], None, "D's slot after the self-destruct");
    // D's slots by incarnation: 5 = slot 1, 6 = slot 2, 8 = slot 3, 9 = slot 4.
    let d_slots = |n: u64| [5, 6, 8, 9].map(|index| at(n).slots[index]);
    let some = |value: u64| Some(U256::from(value));
    assert_eq!(d_slots(39), [some(7), some(9), None, None]);
    assert_eq!(
        d_slots(44),
        [None, some(55), None, None],
        "slot 1 gone after 40"
    );
    assert_eq!(
        d_slots(60),
        [None, None, some(33), None],
        "slot 2 wiped in place at 60"
    );
    assert_eq!(d_slots(79), [None, None, some(33), None]);
    assert_eq!(
        d_slots(90),
        [None, None, None, some(44)],
        "slot 3 gone after 80"
    );
    assert!(at(69).accounts[4].is_some() && at(70).accounts[4].is_none());
    assert_eq!(
        at(100).accounts[4].map(|account| account.nonce),
        Some(3),
        "E re-created at 100"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn full_mode_reads_and_proves_every_block() {
    let dir = tempfile::tempdir().expect("temp dir");
    let (store, archive) = new_node(dir.path(), ArchiveMode::Full, common::load_genesis()).await;
    assert_eq!(archive.schema(), HistorySchema::CURRENT);
    let chain = build_chain(&store, true).await;
    assert_history_differs_from_head(&chain);
    check_every_block(&store, &archive, &chain, true).await;
    // Once more from SST files on the bottommost level, where the prefix Bloom filters and
    // the bottommost compression apply.
    archive.flush_and_compact().expect("flush and compact");
    check_every_block(&store, &archive, &chain, true).await;
}

/// An archive created in layout 1, as every archive was before packed history keys, SHALL be
/// opened in it by the node's plain open, and read and prove every block as a new archive
/// does, from its memtables and from fully compacted files alike.
#[tokio::test(flavor = "multi_thread")]
async fn a_layout_1_archive_reads_and_proves_every_block() {
    let dir = tempfile::tempdir().expect("temp dir");
    drop(
        RocksDbArchiveStore::open_with_schema(
            dir.path().join("archive"),
            ArchiveMode::Full,
            64 * 1024 * 1024,
            None,
            HistorySchema::V1,
        )
        .expect("create a layout 1 archive"),
    );
    let (store, archive) = new_node(dir.path(), ArchiveMode::Full, common::load_genesis()).await;
    assert_eq!(archive.schema(), HistorySchema::V1);
    let chain = build_chain(&store, true).await;
    assert_history_differs_from_head(&chain);
    check_every_block(&store, &archive, &chain, true).await;
    archive.flush_and_compact().expect("flush and compact");
    check_every_block(&store, &archive, &chain, true).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn plain_mode_reads_every_block_without_proofs() {
    let dir = tempfile::tempdir().expect("temp dir");
    let (store, archive) = new_node(dir.path(), ArchiveMode::Plain, common::load_genesis()).await;
    let chain = build_chain(&store, true).await;
    let edge = check_every_block(&store, &archive, &chain, false).await;
    let old = &chain[1].header;
    assert!(old.number < edge);
    assert!(
        store
            .state_trie_at(old.number, old.state_root)
            .expect("open")
            .is_none(),
        "plain mode has no historical tries"
    );
}

/// A crash between the archive write and the main commit leaves the archive one commit
/// ahead. Reopening rolls it back, and the block commits again cleanly.
#[tokio::test(flavor = "multi_thread")]
async fn crash_between_archive_and_main_commit_rolls_back() {
    let dir = tempfile::tempdir().expect("temp dir");
    let (store, archive) = new_node(dir.path(), ArchiveMode::Full, common::load_genesis()).await;

    // First batch only: one forkchoice update, commits up to `FIRST_BATCH - 128`.
    let genesis = store.get_block_header(0).expect("read").expect("genesis");
    let mut headers = vec![genesis];
    let mut snapshots = vec![record(&store, headers[0].clone(), false).await.snapshot];
    for n in 1..=FIRST_BATCH {
        let parent = headers[(n - 1) as usize].clone();
        let header = add_synthetic_block(&store, &parent, &updates_for(n));
        snapshots.push(record(&store, header.clone(), false).await.snapshot);
        headers.push(header);
    }
    make_canonical(&store, &headers[1..]).await;
    let edge = store.disk_edge_block().expect("edge").expect("committed");
    assert_eq!(
        archive.highest_archived_block().expect("bounds"),
        Some(edge)
    );

    // The crash: the archive takes block `edge + 1`, the main commit never happens. The
    // entry poisons an account no block touches, so if it survived, reads of that account
    // at any older block would return the poison.
    let poison = AccountState {
        nonce: 0xdead,
        ..Default::default()
    };
    let crashed = ArchiveCommitLayer {
        block_number: edge + 1,
        block_hash: headers[(edge + 1) as usize].hash(),
        parent_state_root: headers[edge as usize].state_root,
        account_trie_diff: Vec::new(),
        storage_trie_diff: Vec::new(),
        account_flat_diff: vec![(
            Nibbles::from_bytes(keccak(GENESIS_ACCOUNT.to_fixed_bytes()).as_bytes()).into_vec(),
            Some(poison.encode_to_vec()),
        )],
        storage_flat_diff: Vec::new(),
    };
    archive
        .on_before_commit(None, &[crashed], Some(edge), None)
        .expect("archive the uncommitted block");
    assert_eq!(
        archive.highest_archived_block().expect("bounds"),
        Some(edge + 1)
    );
    // Readers never see an entry above the disk edge.
    let view = store
        .state_view_at(1, headers[1].state_root)
        .expect("open")
        .expect("readable");
    assert_eq!(snapshot(&view, &tracked()), snapshots[1]);
    drop(view);

    store.shutdown().await.expect("shut down");
    drop(store);
    drop(archive);

    // Restart: opening the store reconciles the archive to the disk edge.
    let (store, archive) = open_store(dir.path(), ArchiveMode::Full);
    assert_eq!(
        archive.highest_archived_block().expect("bounds"),
        Some(edge)
    );

    // The layers above the edge were in memory only; re-add them, then commit further.
    for n in (edge + 1)..=FIRST_BATCH {
        let parent = headers[(n - 1) as usize].clone();
        let header = add_synthetic_block(&store, &parent, &updates_for(n));
        assert_eq!(header.hash(), headers[n as usize].hash());
    }
    for n in (FIRST_BATCH + 1)..=(FIRST_BATCH + 10) {
        let parent = headers[(n - 1) as usize].clone();
        let header = add_synthetic_block(&store, &parent, &updates_for(n));
        snapshots.push(record(&store, header.clone(), false).await.snapshot);
        headers.push(header);
        make_canonical(&store, &headers[1..]).await;
    }
    let new_edge = store.disk_edge_block().expect("edge").expect("committed");
    assert!(new_edge > edge, "block {} committed again", edge + 1);
    assert_eq!(
        archive.highest_archived_block().expect("bounds"),
        Some(new_edge)
    );

    for n in 0..=new_edge {
        let header = &headers[n as usize];
        let view = store
            .state_view_at(n, header.state_root)
            .expect("open")
            .unwrap_or_else(|| panic!("block {n} readable"));
        assert_eq!(
            snapshot(&view, &tracked()),
            snapshots[n as usize],
            "block {n} after recovery"
        );
    }
}

/// An archive that missed commits (the node ran without it) refuses to open rather than
/// serve history with a hole in it.
#[tokio::test(flavor = "multi_thread")]
async fn archive_behind_the_database_is_refused() {
    let dir = tempfile::tempdir().expect("temp dir");
    let (store, _archive) = new_node(dir.path(), ArchiveMode::Full, common::load_genesis()).await;
    let genesis = store.get_block_header(0).expect("read").expect("genesis");
    let mut headers = vec![genesis];
    for n in 1..=FIRST_BATCH {
        let parent = headers[(n - 1) as usize].clone();
        headers.push(add_synthetic_block(&store, &parent, &updates_for(n)));
    }
    make_canonical(&store, &headers[1..]).await;
    store.shutdown().await.expect("shut down");
    drop(store);
    drop(_archive);

    // Commit more blocks with no archive attached.
    let plain = Store::new_with_config(
        dir.path().join("db"),
        ethrex_storage::EngineType::RocksDB,
        ethrex_storage::StoreConfig {
            missing_archive: ethrex_storage::MissingArchive::Detach,
            ..ethrex_storage::StoreConfig::with_rocksdb_block_cache_size(64 * 1024 * 1024)
        },
    )
    .expect("open without archive");
    let edge = plain.disk_edge_block().expect("edge").expect("committed");
    for n in (edge + 1)..=FIRST_BATCH {
        let parent = headers[(n - 1) as usize].clone();
        add_synthetic_block(&plain, &parent, &updates_for(n));
    }
    for n in (FIRST_BATCH + 1)..=(FIRST_BATCH + 5) {
        let parent = headers[(n - 1) as usize].clone();
        headers.push(add_synthetic_block(&plain, &parent, &updates_for(n)));
        make_canonical(&plain, &headers[1..]).await;
    }
    plain.shutdown().await.expect("shut down");
    drop(plain);

    let archive = RocksDbArchiveStore::open(dir.path().join("archive"), ArchiveMode::Full)
        .expect("open archive");
    let config = ethrex_storage::StoreConfig {
        archive: Some(std::sync::Arc::new(archive)),
        ..ethrex_storage::StoreConfig::with_rocksdb_block_cache_size(64 * 1024 * 1024)
    };
    let result = Store::new_with_config(
        dir.path().join("db"),
        ethrex_storage::EngineType::RocksDB,
        config,
    );
    let error = result.expect_err("an archive behind the database must be refused");
    assert!(
        error.to_string().contains("history is lost"),
        "unexpected error: {error}"
    );
}

/// A mode switch on an existing archive is refused.
#[test]
fn archive_mode_cannot_change() {
    let dir = tempfile::tempdir().expect("temp dir");
    let path: &Path = &dir.path().join("archive");
    drop(RocksDbArchiveStore::open(path, ArchiveMode::Full).expect("create"));
    assert!(RocksDbArchiveStore::open(path, ArchiveMode::Plain).is_err());
    assert!(RocksDbArchiveStore::open(path, ArchiveMode::Full).is_ok());
}

/// The flat key-value key the archive reads for a storage slot is the one the store writes.
#[test]
fn storage_leaf_key_matches_the_store_layout() {
    let hashed_address = keccak(C.to_fixed_bytes());
    let key = apply_prefix(
        Some(hashed_address),
        Nibbles::from_bytes(keccak(slot(1).to_fixed_bytes()).as_bytes()),
    )
    .into_vec();
    assert_eq!(key.len(), 131);
}

/// Genesis and a leading block that changes nothing stay readable and provable once the
/// first state-changing block is archived on top of them.
#[tokio::test(flavor = "multi_thread")]
async fn genesis_and_a_leading_empty_block_stay_readable() {
    let dir = tempfile::tempdir().expect("temp dir");
    let (store, archive) = new_node(dir.path(), ArchiveMode::Full, common::load_genesis()).await;
    let genesis = store.get_block_header(0).expect("read").expect("genesis");
    let mut chain = vec![record(&store, genesis.clone(), true).await];
    let block1 = add_synthetic_block(&store, &genesis, &[]);
    assert_eq!(
        block1.state_root, genesis.state_root,
        "block 1 changes nothing"
    );
    chain.push(record(&store, block1, true).await);
    for n in 2..=FIRST_BATCH {
        let parent = chain[(n - 1) as usize].header.clone();
        let header = add_synthetic_block(&store, &parent, &updates_for(n));
        chain.push(record(&store, header, false).await);
    }
    let headers: Vec<BlockHeader> = chain[1..]
        .iter()
        .map(|block| block.header.clone())
        .collect();
    make_canonical(&store, &headers).await;
    assert!(store.disk_edge_block().expect("edge").expect("committed") > 2);
    assert_eq!(archive.oldest_archived_block().expect("bounds"), Some(0));

    for block in &chain[..2] {
        let n = block.header.number;
        let root = block.header.state_root;
        assert!(
            !store.has_state_root(root).expect("has"),
            "block {n} is no longer live"
        );
        let view = store
            .state_view_at(n, root)
            .expect("open")
            .unwrap_or_else(|| panic!("block {n} readable"));
        assert_eq!(snapshot(&view, &tracked()), block.snapshot, "block {n}");
        for (address, keys, live_proof) in &block.proofs {
            let proof = store
                .get_account_proof_at(n, root, *address, keys)
                .await
                .expect("proof")
                .unwrap_or_else(|| panic!("block {n} provable"));
            assert_proofs_equal(live_proof, &proof, &format!("block {n}"));
            verify_account_proof(root, *address, &proof);
        }
    }
}

/// A new archive attached to a database that already executed blocks without it is refused:
/// it would claim history it never recorded.
#[tokio::test(flavor = "multi_thread")]
async fn new_archive_on_a_database_past_genesis_is_refused() {
    let dir = tempfile::tempdir().expect("temp dir");
    let mut store = Store::new(dir.path().join("db"), ethrex_storage::EngineType::RocksDB)
        .expect("open without archive");
    store
        .add_initial_state(common::load_genesis())
        .await
        .expect("genesis");
    common::wait_for_flat_key_values(&store).await;
    let mut headers = vec![store.get_block_header(0).expect("read").expect("genesis")];
    for n in 1..=FIRST_BATCH {
        let parent = headers[(n - 1) as usize].clone();
        headers.push(add_synthetic_block(&store, &parent, &updates_for(n)));
    }
    make_canonical(&store, &headers[1..]).await;
    assert!(store.disk_edge_block().expect("edge").expect("committed") > 0);
    store.shutdown().await.expect("shut down");
    drop(store);

    let archive = RocksDbArchiveStore::open(dir.path().join("archive"), ArchiveMode::Full)
        .expect("open archive");
    let config = ethrex_storage::StoreConfig {
        archive: Some(std::sync::Arc::new(archive)),
        ..ethrex_storage::StoreConfig::with_rocksdb_block_cache_size(64 * 1024 * 1024)
    };
    let error = Store::new_with_config(
        dir.path().join("db"),
        ethrex_storage::EngineType::RocksDB,
        config,
    )
    .expect_err("a new archive past genesis must be refused");
    assert!(
        error.to_string().contains("only be attached at genesis"),
        "unexpected error: {error}"
    );
}

/// A genesis with no accounts has no state trie root on disk; flat key-value generation must
/// finish rather than fail, or archive mode would wait for it forever.
#[tokio::test(flavor = "multi_thread")]
async fn empty_genesis_finishes_flat_key_value_generation() {
    let dir = tempfile::tempdir().expect("temp dir");
    let mut genesis = common::load_genesis();
    genesis.alloc.clear();
    // `new_node` waits for generation with a deadline and fails the test past it.
    let (store, _archive) = new_node(dir.path(), ArchiveMode::Full, genesis).await;
    assert!(store.flatkeyvalue_fully_generated().expect("marker"));
}

/// Without an archive, a read-only VM database opens live state exactly as an executing one
/// does, and refuses missing state at once.
#[tokio::test(flavor = "multi_thread")]
async fn read_only_vm_database_without_an_archive() {
    use ethrex_blockchain::vm::StoreVmDatabase;
    let dir = tempfile::tempdir().expect("temp dir");
    let mut store =
        Store::new(dir.path().join("db"), ethrex_storage::EngineType::RocksDB).expect("open");
    store
        .add_initial_state(common::load_genesis())
        .await
        .expect("genesis");
    let genesis = store.get_block_header(0).expect("read").expect("genesis");
    let live = StoreVmDatabase::new_read_only(store.clone(), genesis.clone()).expect("live");
    assert!(!live.is_historical());
    let missing = BlockHeader {
        state_root: H256::repeat_byte(0x42),
        ..genesis
    };
    let error = StoreVmDatabase::new_read_only(store, missing)
        .err()
        .expect("missing state is refused");
    assert!(error.to_string().contains("state root missing"), "{error}");
}

/// Wipe tombstones list the leaves of the exact storage trie named: a root that is not stored
/// at the account's root path, or a different trie's root, is an error, never an empty list
/// that would leave the old slots in place.
#[tokio::test(flavor = "multi_thread")]
async fn wipe_tombstones_check_the_storage_root() {
    let dir = tempfile::tempdir().expect("temp dir");
    let (store, _archive) = new_node(dir.path(), ArchiveMode::Full, common::load_genesis()).await;
    let genesis = store.get_block_header(0).expect("read").expect("genesis");
    let mut parent = genesis;
    for n in 1..=10 {
        parent = add_synthetic_block(&store, &parent, &updates_for(n));
    }
    let view = store
        .state_view(parent.state_root)
        .expect("open")
        .expect("live");
    let storage_root = |address: Address| {
        view.account_state(address)
            .expect("read")
            .expect("account")
            .storage_root
    };
    let (c_root, d_root) = (storage_root(C), storage_root(D));
    let c_hash = keccak(C.to_fixed_bytes());
    let tombstones = store
        .storage_wipe_tombstones(parent.state_root, c_hash, c_root, None)
        .expect("C's own trie");
    assert!(!tombstones.is_empty(), "C holds slots");
    // Another account's storage root at C's root path.
    assert!(
        store
            .storage_wipe_tombstones(parent.state_root, c_hash, d_root, None)
            .is_err()
    );
    // A root stored nowhere.
    assert!(
        store
            .storage_wipe_tombstones(
                parent.state_root,
                keccak(NEVER.to_fixed_bytes()),
                H256::repeat_byte(7),
                None
            )
            .is_err()
    );
    assert!(
        store
            .storage_wipe_tombstones(
                parent.state_root,
                c_hash,
                ethrex_trie::EMPTY_TRIE_HASH,
                None
            )
            .expect("empty trie")
            .is_empty()
    );
    // Shards split the same leaves without loss.
    let by_shard: usize = (0..16u8)
        .map(|shard| {
            store
                .storage_wipe_tombstones(parent.state_root, c_hash, c_root, Some(shard))
                .expect("shard")
                .len()
        })
        .sum();
    assert_eq!(by_shard, tombstones.len());
}
