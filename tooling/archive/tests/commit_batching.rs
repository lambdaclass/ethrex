//! Bulk execution into an archive (full sync, block import, state regeneration) commits its
//! trie layers in batches: one archive write, and one disk sync, for many blocks. Every block
//! of a batch must still read and prove exactly as it did while it was live, including blocks
//! that rewrite the accounts and slots the previous block wrote, and blocks that remove,
//! re-create and wipe accounts inside the batch.

mod common;

use bytes::Bytes;
use common::{
    CountingArchive, Snapshot, Tracked, add_bulk_synthetic_block, make_canonical,
    new_counting_node, snapshot, verify_account_proof,
};
use ethrex_archive::ArchiveMode;
use ethrex_common::{
    Address, H160, H256, U256,
    constants::EMPTY_KECCAK_HASH,
    types::{AccountInfo, AccountUpdate, BlockHeader, Code},
};
use ethrex_crypto::NativeCrypto;
use ethrex_storage::{
    ARCHIVE_COMMIT_BATCH_LAYERS, ARCHIVE_COMMIT_BATCH_MAX_KEYS, DB_COMMIT_THRESHOLD, Store,
    store::AccountProof,
};

/// Head of the chain. The bulk path commits by depth as it goes; one forkchoice update at the
/// end flushes up to `DB_COMMIT_THRESHOLD` blocks below the head. The depth gate commits a
/// batch once the layers `DB_COMMIT_THRESHOLD` deep and older make one: the heavy blocks' by
/// block `HEAVY_BLOCKS + DB_COMMIT_THRESHOLD`, then a full one of
/// `ARCHIVE_COMMIT_BATCH_LAYERS` layers every `ARCHIVE_COMMIT_BATCH_LAYERS` blocks. This head
/// gives two full ones before the forkchoice flush, with a few blocks to spare.
const HEAD: u64 =
    HEAVY_BLOCKS + 2 * ARCHIVE_COMMIT_BATCH_LAYERS as u64 + DB_COMMIT_THRESHOLD as u64 + 12;
/// The first blocks rewrite `HEAVY_SLOTS` slots of `H` each: together they cross
/// `ARCHIVE_COMMIT_BATCH_MAX_KEYS` long before a batch has `ARCHIVE_COMMIT_BATCH_LAYERS`
/// layers.
const HEAVY_BLOCKS: u64 = 24;
/// A rewritten slot puts its leaf node and its flat entry in the block's layer, besides its
/// share of the branch nodes above it: at least two keys, so these blocks cross the key cap
/// by their 20th.
const HEAVY_SLOTS: u64 = ARCHIVE_COMMIT_BATCH_MAX_KEYS as u64 / 40;
/// Blocks that remove, re-create and wipe accounts and slots. They fall inside one batch, the
/// first full one.
const CHURN_BLOCKS: [u64; 7] = [170, 180, 190, 200, 210, 220, 230];

/// EOA whose balance and nonce change in every block.
const A: Address = H160([0xa1; 20]);
/// Contract deployed at block 1: slots 1 and 2 are rewritten by every block, slot 3 is zeroed
/// at 180 and re-created at 200, slot 4 changes every seventh block.
const C: Address = H160([0xc3; 20]);
/// Contract created at 170 with slots 1 and 2, removed at 180, re-created at 190 with slot 2
/// only, re-created over itself at 210 with slot 3 only (storage wiped in place).
const D: Address = H160([0xd4; 20]);
/// EOA created at 170, removed at 200, re-created at 230.
const E: Address = H160([0xe5; 20]);
/// Contract whose storage the heavy blocks rewrite.
const H: Address = H160([0x48; 20]);
/// Never exists.
const NEVER: Address = H160([0x99; 20]);
/// A genesis account no block touches, so every read of it falls through to the disk.
const GENESIS_ACCOUNT: Address = H160([
    0x0c, 0x2c, 0x51, 0xa0, 0x99, 0x0a, 0xee, 0x1d, 0x73, 0xc1, 0x22, 0x8d, 0xe1, 0x58, 0x68, 0x83,
    0x41, 0x55, 0x75, 0x08,
]);

fn slot(n: u64) -> H256 {
    H256::from_low_u64_be(n)
}

fn tracked() -> Tracked {
    Tracked {
        accounts: vec![A, C, D, E, H, NEVER, GENESIS_ACCOUNT],
        slots: [1, 2, 3, 4, 99]
            .into_iter()
            .map(|n| (C, slot(n)))
            .chain([1, 2, 3].into_iter().map(|n| (D, slot(n))))
            .chain([0, 1, HEAVY_SLOTS - 1].into_iter().map(|n| (H, slot(n))))
            .collect(),
    }
}

fn proof_requests() -> Vec<(Address, Vec<H256>)> {
    vec![
        (A, vec![]),
        (C, vec![slot(1), slot(2), slot(3), slot(4), slot(99)]),
        (D, vec![slot(1), slot(2), slot(3)]),
        (E, vec![]),
        (H, vec![slot(0), slot(HEAVY_SLOTS - 1)]),
        (NEVER, vec![slot(1)]),
        (GENESIS_ACCOUNT, vec![slot(0)]),
    ]
}

fn eoa(balance: u64, nonce: u64) -> AccountInfo {
    AccountInfo {
        code_hash: *EMPTY_KECCAK_HASH,
        balance: U256::from(balance),
        nonce,
    }
}

fn contract(tag: u8, balance: u64) -> (AccountInfo, Code) {
    // PUSH1 tag, PUSH1 0, SSTORE, STOP
    let code = Code::from_bytecode(
        Bytes::from(vec![0x60, tag, 0x60, 0x00, 0x55, 0x00]),
        &NativeCrypto,
    );
    let info = AccountInfo {
        code_hash: code.hash,
        balance: U256::from(balance),
        nonce: 1,
    };
    (info, code)
}

fn with_storage(mut update: AccountUpdate, slots: &[(u64, u64)]) -> AccountUpdate {
    for (key, value) in slots {
        update.added_storage.insert(slot(*key), U256::from(*value));
    }
    update
}

/// The state change of block `n`.
fn updates_for(n: u64) -> Vec<AccountUpdate> {
    let mut updates = vec![AccountUpdate {
        info: Some(eoa(n * 1_000, n)),
        ..AccountUpdate::new(A)
    }];

    let mut c = with_storage(AccountUpdate::new(C), &[(1, n), (2, 2 * n)]);
    if n == 1 {
        let (info, code) = contract(0xc3, 0);
        c.info = Some(info);
        c.code = Some(code);
        c = with_storage(c, &[(3, 300)]);
    }
    match n {
        180 => c = with_storage(c, &[(3, 0)]),
        200 => c = with_storage(c, &[(3, 333)]),
        _ => {}
    }
    if n.is_multiple_of(7) {
        c = with_storage(c, &[(4, n)]);
    }
    updates.push(c);

    match n {
        170 | 190 | 210 => {
            let (info, code) = contract(0xd4, n);
            let mut d = AccountUpdate::new(D);
            d.info = Some(info);
            d.code = Some(code);
            d.removed_storage = n == 210;
            let slots: &[(u64, u64)] = match n {
                170 => &[(1, 7), (2, 9)],
                190 => &[(2, 55)],
                _ => &[(3, 33)],
            };
            updates.push(with_storage(d, slots));
        }
        180 => updates.push(AccountUpdate {
            removed: true,
            ..AccountUpdate::new(D)
        }),
        _ => {}
    }

    match n {
        170 => updates.push(AccountUpdate {
            info: Some(eoa(170, 0)),
            ..AccountUpdate::new(E)
        }),
        200 => updates.push(AccountUpdate {
            removed: true,
            ..AccountUpdate::new(E)
        }),
        230 => updates.push(AccountUpdate {
            info: Some(eoa(230, 3)),
            ..AccountUpdate::new(E)
        }),
        _ => {}
    }

    if n <= HEAVY_BLOCKS {
        let mut h = AccountUpdate::new(H);
        if n == 1 {
            let (info, code) = contract(0x48, 0);
            h.info = Some(info);
            h.code = Some(code);
        }
        for index in 0..HEAVY_SLOTS {
            h.added_storage
                .insert(slot(index), U256::from(n * HEAVY_SLOTS + index + 1));
        }
        updates.push(h);
    }
    updates
}

/// What a block looked like while it was live.
struct Recorded {
    header: BlockHeader,
    snapshot: Snapshot,
    proofs: Vec<(Address, Vec<H256>, AccountProof)>,
}

async fn record(store: &Store, header: BlockHeader) -> Recorded {
    let view = store
        .state_view(header.state_root)
        .expect("open live view")
        .expect("block state is live right after it is added");
    assert!(!view.is_historical());
    let snapshot = snapshot(&view, &tracked());
    let mut proofs = Vec::new();
    for (address, keys) in proof_requests() {
        let proof = store
            .get_account_proof(header.state_root, address, &keys)
            .await
            .expect("live proof")
            .expect("live proof available");
        proofs.push((address, keys, proof));
    }
    Recorded {
        header,
        snapshot,
        proofs,
    }
}

/// Builds the chain to `HEAD` through the bulk path, recording every block while it is live,
/// then makes it canonical with one forkchoice update.
async fn build_chain(store: &Store) -> Vec<Recorded> {
    let genesis = store
        .get_block_header(0)
        .expect("read genesis")
        .expect("genesis stored");
    let mut chain = vec![record(store, genesis).await];
    for n in 1..=HEAD {
        let parent = chain[(n - 1) as usize].header.clone();
        let header = add_bulk_synthetic_block(store, &parent, &updates_for(n));
        // Record once the block's commit, if it triggered one, has landed: a live view
        // opened while a commit is in flight can miss the keys of the layers it absorbs.
        store.wait_for_persistence_idle().await.expect("flush");
        chain.push(record(store, header).await);
    }
    let headers: Vec<BlockHeader> = chain[1..]
        .iter()
        .map(|block| block.header.clone())
        .collect();
    make_canonical(store, &headers).await;
    chain
}

/// Checks the archive writes: contiguous blocks from 1 to the disk edge, a first write cut
/// short by the heavy blocks' keys, full batches after it, and the forkchoice flush last.
/// Returns the disk edge.
fn check_commits(store: &Store, archive: &CountingArchive, count_trie_keys: bool) -> u64 {
    let threshold = DB_COMMIT_THRESHOLD as u64;
    let edge = store
        .disk_edge_block()
        .expect("read disk edge")
        .expect("state committed");
    assert_eq!(
        edge,
        HEAD - threshold,
        "the forkchoice update flushes to head - threshold"
    );

    let commits = archive.commits();
    let blocks: Vec<u64> = commits.iter().flatten().map(|(n, _)| *n).collect();
    assert_eq!(
        blocks,
        (1..=edge).collect::<Vec<_>>(),
        "every block archived once, in order"
    );

    let (flush, gated) = commits.split_last().expect("at least one archive write");
    assert_eq!(flush.last().map(|(n, _)| *n), Some(edge));
    assert!(
        gated.len() >= 3,
        "the depth gate wrote {} batches before the forkchoice flush",
        gated.len()
    );
    let keys = |layers: &[(u64, usize)]| layers.iter().map(|(_, keys)| keys).sum::<usize>();
    for (index, batch) in gated.iter().enumerate() {
        let (newest, older) = batch.split_last().expect("non-empty batch");
        // A batch commits the moment it qualifies: one block earlier, without its newest
        // layer, it did not.
        assert!(
            older.len() < ARCHIVE_COMMIT_BATCH_LAYERS,
            "batch {index} qualified a block before it committed: {} layers",
            batch.len()
        );
        assert!(
            keys(older) < ARCHIVE_COMMIT_BATCH_MAX_KEYS,
            "batch {index} qualified a block before it committed"
        );
        let full = batch.len() == ARCHIVE_COMMIT_BATCH_LAYERS;
        let heavy = if count_trie_keys {
            keys(batch) >= ARCHIVE_COMMIT_BATCH_MAX_KEYS
        } else {
            // Plain mode omits trie diffs from archive layers, so `CountingArchive` observes only
            // flat keys while the store's depth gate counts total layer keys (trie + flat).
            !full && newest.0 <= HEAVY_BLOCKS
        };
        assert!(full || heavy, "batch {index} committed without qualifying");
        if index == 0 {
            assert!(
                heavy && !full,
                "the heavy blocks commit before a batch is full: {} layers, {} keys",
                batch.len(),
                keys(batch)
            );
            assert!(newest.0 <= HEAVY_BLOCKS);
        } else {
            assert!(full, "batch {index}: {} layers", batch.len());
        }
    }
    // The blocks that remove, re-create and wipe accounts are archived by one write.
    assert!(
        commits.iter().any(|batch| CHURN_BLOCKS
            .iter()
            .all(|n| batch.iter().any(|(block, _)| block == n))),
        "the churn blocks span two archive writes"
    );
    edge
}

/// Reads every block back, from the archive below the disk edge and from the live layers
/// above it, and checks it against what was recorded while it was live. With
/// `expect_proofs`, every proof must match the live one and verify against the block's state
/// root from its nodes alone.
async fn check_every_block(store: &Store, chain: &[Recorded], edge: u64, expect_proofs: bool) {
    for block in chain {
        let n = block.header.number;
        let root = block.header.state_root;
        let context = format!("block {n}");
        let view = store
            .state_view_at(n, root)
            .expect("open view")
            .unwrap_or_else(|| panic!("{context}: state must be readable"));
        assert_eq!(view.is_historical(), n < edge, "{context}");
        assert_eq!(snapshot(&view, &tracked()), block.snapshot, "{context}");

        for (address, keys, live_proof) in &block.proofs {
            let proof = store
                .get_account_proof_at(n, root, *address, keys)
                .await
                .expect("historical proof");
            if !expect_proofs && n < edge {
                assert!(proof.is_none(), "{context}: plain mode keeps no trie nodes");
                continue;
            }
            let proof = proof.unwrap_or_else(|| panic!("{context}: proof of {address:#x}"));
            assert_eq!(
                proof.proof, live_proof.proof,
                "{context}: {address:#x} nodes"
            );
            assert_eq!(proof.account, live_proof.account, "{context}: {address:#x}");
            assert_eq!(
                proof.storage_proof.len(),
                live_proof.storage_proof.len(),
                "{context}: {address:#x} slot count"
            );
            for (actual, expected) in proof.storage_proof.iter().zip(&live_proof.storage_proof) {
                assert_eq!(actual.value, expected.value, "{context}: {address:#x} slot");
                assert_eq!(
                    actual.proof, expected.proof,
                    "{context}: {address:#x} slot nodes"
                );
            }
            let (account, values) = verify_account_proof(root, *address, &proof);
            assert_eq!(
                account, live_proof.account,
                "{context}: proven {address:#x}"
            );
            for (value, expected) in values.iter().zip(&live_proof.storage_proof) {
                assert_eq!(
                    *value, expected.value,
                    "{context}: proven {address:#x} slot"
                );
            }
        }
    }
}

/// Values the scenario must show, so a read that fell through to the head's state fails.
fn check_scenario(chain: &[Recorded]) {
    let at = |n: u64| &chain[n as usize].snapshot;
    let some = |value: u64| Some(U256::from(value));
    // Tracked slot indexes: C 1..4 and 99 = 0..=4, D 1..3 = 5..=7, H 0, 1, last = 8..=10.
    for n in [1, 2, 3, 100, 128, 129, 250, 256, 257, 300] {
        assert_eq!(at(n).slots[0], some(n), "C slot 1 at block {n}");
        assert_eq!(at(n).slots[1], some(2 * n), "C slot 2 at block {n}");
    }
    assert_eq!(at(179).slots[2], some(300));
    assert_eq!(at(180).slots[2], None, "C slot 3 zeroed at 180");
    assert_eq!(at(200).slots[2], some(333), "C slot 3 re-created at 200");
    let d = |n: u64| [5, 6, 7].map(|index| at(n).slots[index]);
    assert_eq!(d(169), [None, None, None]);
    assert_eq!(d(170), [some(7), some(9), None]);
    assert_eq!(d(180), [None, None, None], "D removed at 180");
    assert_eq!(d(190), [None, some(55), None], "slot 1 gone after 180");
    assert_eq!(
        d(210),
        [None, None, some(33)],
        "slot 2 wiped in place at 210"
    );
    let e = |n: u64| at(n).accounts[3].map(|account| account.nonce);
    assert_eq!(
        (e(169), e(170), e(199), e(200), e(230)),
        (None, Some(0), Some(0), None, Some(3))
    );
    for n in [1, 12, HEAVY_BLOCKS] {
        assert_eq!(
            at(n).slots[8],
            some(n * HEAVY_SLOTS + 1),
            "H slot 0 at block {n}"
        );
        assert_eq!(
            at(n).slots[10],
            some(n * HEAVY_SLOTS + HEAVY_SLOTS),
            "H's last slot at block {n}"
        );
    }
    assert_eq!(at(HEAD).slots[8], at(HEAVY_BLOCKS).slots[8]);
}

#[tokio::test(flavor = "multi_thread")]
async fn full_mode_reads_and_proves_every_block_of_every_batch() {
    let dir = tempfile::tempdir().expect("temp dir");
    let (store, archive) =
        new_counting_node(dir.path(), ArchiveMode::Full, common::load_genesis()).await;
    let chain = build_chain(&store).await;
    check_scenario(&chain);
    let edge = check_commits(&store, &archive, true);
    // No finalized block and no bulk cutoff: no block is irreversible, every record stays.
    assert_eq!(
        archive
            .archive
            .changes_pruned_upto()
            .expect("read pruning line"),
        None
    );
    check_every_block(&store, &chain, edge, true).await;
    // Once more from SST files on the bottommost level.
    archive
        .archive
        .flush_and_compact()
        .expect("flush and compact");
    check_every_block(&store, &chain, edge, true).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn plain_mode_reads_every_block_of_every_batch() {
    let dir = tempfile::tempdir().expect("temp dir");
    let (store, archive) =
        new_counting_node(dir.path(), ArchiveMode::Plain, common::load_genesis()).await;
    let chain = build_chain(&store).await;
    let edge = check_commits(&store, &archive, false);
    check_every_block(&store, &chain, edge, false).await;
}

/// A bulk execution that skips `STATE_HISTORY` at or below a cutoff (as full sync does far
/// below its target) SHALL leave the archive recording, reading and proving every block,
/// and SHALL journal every layer above the cutoff contiguously up to the disk edge, even
/// when one commit holds layers on both sides of it.
#[tokio::test(flavor = "multi_thread")]
async fn skipped_journal_entries_leave_every_block_archived() {
    // Inside one of the full batches, so one archive write holds layers on both sides.
    const CUTOFF: u64 = 200;
    let dir = tempfile::tempdir().expect("temp dir");
    let (store, archive) =
        new_counting_node(dir.path(), ArchiveMode::Full, common::load_genesis()).await;
    let guard = store.skip_state_history_upto(CUTOFF);
    let chain = build_chain(&store).await;
    drop(guard);

    check_scenario(&chain);
    let edge = check_commits(&store, &archive, true);
    assert!(
        archive.commits().iter().any(|batch| {
            batch.iter().any(|(n, _)| *n == CUTOFF) && batch.iter().any(|(n, _)| *n == CUTOFF + 1)
        }),
        "one commit holds the cutoff and the block after it"
    );
    check_every_block(&store, &chain, edge, true).await;

    // Every commit up to the one holding the cutoff found the journal empty, so the archive
    // dropped the changed-keys records up to the disk edge before that one, and no further:
    // from there on the journal holds the blocks above the cutoff. Those blocks still read
    // and prove (above), once more from SST files with the dropped records compacted away.
    let cutoff_commit_start = archive
        .commits()
        .iter()
        .find(|batch| batch.iter().any(|(n, _)| *n == CUTOFF))
        .and_then(|batch| batch.first().map(|(n, _)| *n))
        .expect("a commit holds the cutoff");
    assert_eq!(
        archive
            .archive
            .changes_pruned_upto()
            .expect("read pruning line"),
        Some(cutoff_commit_start - 1)
    );
    archive
        .archive
        .flush_and_compact()
        .expect("flush and compact");
    check_every_block(&store, &chain, edge, true).await;

    assert_eq!(
        store
            .lowest_state_history_block_number()
            .expect("lowest entry"),
        Some(CUTOFF + 1),
        "no entry at or below the cutoff"
    );
    assert_eq!(
        store
            .highest_state_history_block_number()
            .expect("highest entry"),
        Some(edge),
        "the newest entry is the disk edge"
    );
    for n in CUTOFF + 1..=edge {
        assert_eq!(
            store
                .get_state_history_block_hash(n)
                .expect("journal entry"),
            Some(chain[n as usize].header.hash()),
            "entry of block {n}"
        );
    }
    assert_eq!(
        store.disk_edge_block_and_hash().expect("disk edge"),
        Some((edge, chain[edge as usize].header.hash()))
    );
}
