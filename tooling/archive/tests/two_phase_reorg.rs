//! The archive's two-step deep reorg and pinned reads, driven directly with synthetic
//! layers: crash recovery at either side of the main commit, reorgs whose new chain starts
//! with an empty block or replaces a single block, and views that must not see a reorg land
//! underneath them.
//!
//! One account changes in every block; its nonce is the block number on chain A and
//! `100 + n` on chain B. State roots are arbitrary but distinct per block, which is all the
//! archive's root check needs.

use std::sync::Arc;

use ethrex_archive::{ArchiveMode, RocksDbArchiveStore};
use ethrex_common::{Address, H160, H256, types::AccountState, utils::keccak};
use ethrex_rlp::encode::RLPEncode;
use ethrex_storage::{
    ArchiveBackend, ArchiveCommitLayer,
    api::{StorageBackend, StorageReadView, tables::ACCOUNT_FLATKEYVALUE},
    backend::in_memory::InMemoryBackend,
};
use ethrex_trie::Nibbles;

const ACCOUNT: Address = H160([0x42; 20]);

fn account_key() -> Vec<u8> {
    Nibbles::from_bytes(keccak(ACCOUNT.to_fixed_bytes()).as_bytes()).into_vec()
}

fn account(nonce: u64) -> Vec<u8> {
    AccountState {
        nonce,
        ..Default::default()
    }
    .encode_to_vec()
}

/// Nonce of the account at block `n` of a chain whose blocks above `pivot` add `offset`.
fn nonce(n: u64, pivot: u64, offset: u64) -> u64 {
    if n <= pivot { n } else { n + offset }
}

fn root(chain: u64, n: u64) -> H256 {
    H256::from_low_u64_be(chain * 1_000 + n)
}

fn hash(chain: u64, n: u64) -> H256 {
    H256::from_low_u64_be(chain * 1_000_000 + n)
}

/// Block `n` of chain A (id 1): it moves the nonce from `n - 1` to `n`.
fn chain_a_layer(n: u64) -> ArchiveCommitLayer {
    ArchiveCommitLayer {
        block_number: n,
        block_hash: hash(1, n),
        parent_state_root: root(1, n - 1),
        account_trie_diff: Vec::new(),
        storage_trie_diff: Vec::new(),
        account_flat_diff: vec![(account_key(), Some(account(n - 1)))],
        storage_flat_diff: Vec::new(),
    }
}

/// The first block of chain B (id 2) at height `n`, forked at `pivot` (shared with chain A).
/// Its pre-image is the pivot's value: the reconciliation layer records every key the two
/// chains changed above the pivot with its pivot value.
fn chain_b_layer(n: u64, pivot: u64) -> ArchiveCommitLayer {
    ArchiveCommitLayer {
        block_number: n,
        block_hash: hash(2, n),
        parent_state_root: root(1, pivot),
        account_trie_diff: Vec::new(),
        storage_trie_diff: Vec::new(),
        account_flat_diff: vec![(account_key(), Some(account(pivot)))],
        storage_flat_diff: Vec::new(),
    }
}

/// A main-database snapshot holding the account with `nonce`.
fn live_snapshot(nonce: u64) -> Arc<dyn StorageReadView> {
    let backend = InMemoryBackend::open().expect("in-memory backend");
    let mut write = backend.begin_write().expect("write");
    write
        .put(ACCOUNT_FLATKEYVALUE, &account_key(), &account(nonce))
        .expect("put");
    write.commit().expect("commit");
    backend.begin_read().expect("read")
}

/// An archive holding chain A's blocks 1..=5 on top of genesis (block 0).
fn archive_with_chain_a(dir: &std::path::Path) -> RocksDbArchiveStore {
    let archive = RocksDbArchiveStore::open(dir.join("archive"), ArchiveMode::Plain).expect("open");
    archive.reconcile_to(0, None).expect("attach at genesis");
    for n in 1..=5 {
        archive
            .on_before_commit(None, &[chain_a_layer(n)], Some(n - 1), None)
            .expect("archive block");
        archive.on_after_commit(None).expect("after commit");
    }
    archive
}

/// The nonce the archive serves at block `n` with root `state_root`, the disk at `edge` (a
/// block of `chain`) holding nonce `disk_nonce`; `None` when it refuses.
fn read(
    archive: &RocksDbArchiveStore,
    n: u64,
    state_root: H256,
    (chain, edge): (u64, u64),
    disk_nonce: u64,
) -> Option<u64> {
    let view = archive
        .state_view(
            n,
            state_root,
            edge,
            Some(hash(chain, edge)),
            live_snapshot(disk_nonce),
        )
        .expect("open view")?;
    Some(
        view.account_state(ACCOUNT)
            .expect("read")
            .expect("account exists")
            .nonce,
    )
}

#[test]
fn crash_before_the_main_commit_keeps_the_old_chain() {
    let dir = tempfile::tempdir().expect("temp dir");
    let archive = archive_with_chain_a(dir.path());
    // Reorg onto chain B at pivot 2, staged; the main commit never happens.
    archive
        .on_before_commit(Some((3, 5)), &[chain_b_layer(3, 2)], Some(5), None)
        .expect("stage reorg");
    drop(archive);

    let archive =
        RocksDbArchiveStore::open(dir.path().join("archive"), ArchiveMode::Plain).expect("reopen");
    // The disk still holds chain A's block 5.
    archive
        .reconcile_to(5, Some(hash(1, 5)))
        .expect("reconcile");
    assert_eq!(archive.highest_archived_block().expect("bounds"), Some(5));
    for n in 0..5 {
        assert_eq!(
            read(&archive, n, root(1, n), (1, 5), 5),
            Some(n),
            "chain A block {n}"
        );
    }
}

#[test]
fn crash_after_the_main_commit_applies_the_reorg() {
    let dir = tempfile::tempdir().expect("temp dir");
    let archive = archive_with_chain_a(dir.path());
    archive
        .on_before_commit(Some((3, 5)), &[chain_b_layer(3, 2)], Some(5), None)
        .expect("stage reorg");
    // The main commit lands (disk at chain B's block 3), then the process dies before
    // `on_after_commit`.
    drop(archive);

    let archive =
        RocksDbArchiveStore::open(dir.path().join("archive"), ArchiveMode::Plain).expect("reopen");
    archive
        .reconcile_to(3, Some(hash(2, 3)))
        .expect("reconcile");
    assert_eq!(archive.highest_archived_block().expect("bounds"), Some(3));
    let b3 = nonce(3, 2, 100);
    for n in 0..=2 {
        assert_eq!(
            read(&archive, n, root(1, n), (2, 3), b3),
            Some(n),
            "shared block {n}"
        );
    }
    // Nothing of chain A above the pivot is served.
    assert_eq!(read(&archive, 3, root(1, 3), (2, 3), b3), None);
    assert_eq!(read(&archive, 4, root(1, 4), (2, 3), b3), None);
}

/// `t == d`: the new chain replaces just the disk-edge block, so the abandoned and the new
/// top block have the same number and only the hash tells the two crash points apart.
#[test]
fn single_block_reorg_is_told_apart_by_hash() {
    for main_committed in [false, true] {
        let dir = tempfile::tempdir().expect("temp dir");
        let archive = archive_with_chain_a(dir.path());
        archive
            .on_before_commit(Some((5, 5)), &[chain_b_layer(5, 4)], Some(5), None)
            .expect("stage reorg");
        drop(archive);

        let archive = RocksDbArchiveStore::open(dir.path().join("archive"), ArchiveMode::Plain)
            .expect("reopen");
        let edge_hash = if main_committed {
            hash(2, 5)
        } else {
            hash(1, 5)
        };
        archive.reconcile_to(5, Some(edge_hash)).expect("reconcile");
        assert_eq!(archive.highest_archived_block().expect("bounds"), Some(5));
        let disk_nonce = if main_committed { 105 } else { 5 };
        let edge = (if main_committed { 2 } else { 1 }, 5);
        // Block 4 is shared; the entry above it is chain B's block 5 or chain A's.
        assert_eq!(read(&archive, 4, root(1, 4), edge, disk_nonce), Some(4));
        assert_eq!(read(&archive, 3, root(1, 3), edge, disk_nonce), Some(3));
    }
}

/// The new chain's first block changes nothing (`t' > t`): its block at `t` gets no layer,
/// and its state is the pivot's.
#[test]
fn reorg_whose_new_chain_starts_with_an_empty_block() {
    let dir = tempfile::tempdir().expect("temp dir");
    let archive = archive_with_chain_a(dir.path());
    archive
        .on_before_commit(Some((3, 5)), &[chain_b_layer(4, 2)], Some(5), None)
        .expect("stage reorg");
    drop(archive);

    let archive =
        RocksDbArchiveStore::open(dir.path().join("archive"), ArchiveMode::Plain).expect("reopen");
    archive
        .reconcile_to(4, Some(hash(2, 4)))
        .expect("reconcile");
    assert_eq!(archive.highest_archived_block().expect("bounds"), Some(4));
    let disk = 104;
    for n in 0..=2 {
        assert_eq!(
            read(&archive, n, root(1, n), (2, 4), disk),
            Some(n),
            "shared block {n}"
        );
    }
    // Chain B's empty block 3 has the pivot's state and root.
    assert_eq!(read(&archive, 3, root(1, 2), (2, 4), disk), Some(2));
    assert_eq!(
        read(&archive, 3, root(1, 3), (2, 4), disk),
        None,
        "chain A's block 3 is gone"
    );
}

#[test]
fn applied_reorg_and_reads_while_it_is_staged() {
    let dir = tempfile::tempdir().expect("temp dir");
    let archive = archive_with_chain_a(dir.path());
    archive
        .on_before_commit(Some((3, 5)), &[chain_b_layer(3, 2)], Some(5), None)
        .expect("stage reorg");
    // While staged, a version of the archive may pair either chain with either disk, so
    // nothing is served.
    assert_eq!(read(&archive, 1, root(1, 1), (1, 5), 5), None);
    assert!(
        !archive
            .has_historical_state(
                1,
                root(1, 1),
                5,
                Some(hash(1, 5)),
                live_snapshot(5).as_ref()
            )
            .expect("check")
    );
    archive.on_after_commit(Some((3, 5))).expect("apply reorg");
    assert_eq!(archive.highest_archived_block().expect("bounds"), Some(3));
    assert_eq!(read(&archive, 1, root(1, 1), (2, 3), 103), Some(1));
    assert_eq!(read(&archive, 4, root(1, 4), (2, 3), 103), None);
}

/// A reorg staged but abandoned (its main commit failed, the node kept the old chain) is
/// dropped by the next commit, which archives on top of the untouched old chain.
#[test]
fn abandoned_reorg_is_dropped_by_the_next_commit() {
    let dir = tempfile::tempdir().expect("temp dir");
    let archive = archive_with_chain_a(dir.path());
    archive
        .on_before_commit(Some((3, 5)), &[chain_b_layer(3, 2)], Some(5), None)
        .expect("stage reorg");
    archive
        .on_before_commit(None, &[chain_a_layer(6)], Some(5), None)
        .expect("archive the old chain's next block");
    assert_eq!(archive.highest_archived_block().expect("bounds"), Some(6));
    for n in 0..6 {
        assert_eq!(
            read(&archive, n, root(1, n), (1, 6), 6),
            Some(n),
            "chain A block {n}"
        );
    }
}

/// A view keeps reading the version of the archive it opened on: a reorg applied while it is
/// read neither removes the entries it reads nor mixes in the new chain's.
#[test]
fn a_view_is_not_torn_by_a_reorg_applied_underneath_it() {
    let dir = tempfile::tempdir().expect("temp dir");
    let archive = archive_with_chain_a(dir.path());
    let view = archive
        .state_view(3, root(1, 3), 5, Some(hash(1, 5)), live_snapshot(5))
        .expect("open")
        .expect("block 3 archived");
    archive
        .on_before_commit(Some((3, 5)), &[chain_b_layer(3, 2)], Some(5), None)
        .expect("stage reorg");
    archive.on_after_commit(Some((3, 5))).expect("apply reorg");
    // Without the pinned version this read would miss the deleted entry for block 4 and fall
    // through to the disk snapshot's value (nonce 5).
    let nonce = view
        .account_state(ACCOUNT)
        .expect("read")
        .expect("account exists")
        .nonce;
    assert_eq!(nonce, 3);
}

/// The lowest servable block of a new archive is the state the disk held before its first
/// commit, even when the blocks in between changed nothing.
#[test]
fn lowest_block_is_the_disk_edge_before_the_first_commit() {
    let dir = tempfile::tempdir().expect("temp dir");
    let archive =
        RocksDbArchiveStore::open(dir.path().join("archive"), ArchiveMode::Plain).expect("open");
    // Blocks 1 and 2 changed nothing; block 3 is the first archived.
    archive
        .on_before_commit(None, &[chain_a_layer(3)], Some(0), None)
        .expect("archive block 3");
    assert_eq!(archive.oldest_archived_block().expect("bounds"), Some(0));
}

#[test]
fn a_new_archive_is_refused_past_genesis() {
    let dir = tempfile::tempdir().expect("temp dir");
    let archive =
        RocksDbArchiveStore::open(dir.path().join("archive"), ArchiveMode::Plain).expect("open");
    let error = archive
        .reconcile_to(7, None)
        .expect_err("a new archive cannot start at block 7");
    assert!(
        error.to_string().contains("only be attached at genesis"),
        "{error}"
    );
}

/// A main-database snapshot taken before a deep reorg landed, paired with an archive version
/// taken after the archive applied it, would mix the disk of the old chain with the history
/// of the new one. The archive refuses it: the version it pinned did not archive the disk's
/// edge block, by hash.
#[test]
fn a_snapshot_from_before_a_reorg_is_not_paired_with_the_archive_after_it() {
    let dir = tempfile::tempdir().expect("temp dir");
    let archive = archive_with_chain_a(dir.path());
    // The reader took its main-database snapshot here: disk at chain A's block 5.
    let disk_before = live_snapshot(5);
    archive
        .on_before_commit(Some((3, 5)), &[chain_b_layer(3, 2)], Some(5), None)
        .expect("stage reorg");
    archive.on_after_commit(Some((3, 5))).expect("apply reorg");
    for n in 0..5 {
        assert!(
            archive
                .state_view(n, root(1, n), 5, Some(hash(1, 5)), disk_before.clone())
                .expect("open")
                .is_none(),
            "block {n}: the old chain's disk must not be read with the new chain's history"
        );
        assert!(
            !archive
                .has_historical_state(n, root(1, n), 5, Some(hash(1, 5)), disk_before.as_ref())
                .expect("check")
        );
    }
    // A matching pair (the disk after the reorg) reads normally.
    assert_eq!(read(&archive, 1, root(1, 1), (2, 3), 103), Some(1));
}

/// An edge hash the archive never archived at that height is refused, and so is an edge
/// block the archive does not hold at all.
#[test]
fn a_disk_edge_the_archive_did_not_archive_is_refused() {
    let dir = tempfile::tempdir().expect("temp dir");
    let archive = archive_with_chain_a(dir.path());
    let disk = live_snapshot(5);
    let open = |edge, edge_hash| {
        archive
            .state_view(2, root(1, 2), edge, edge_hash, disk.clone())
            .expect("open")
            .is_some()
    };
    assert!(open(5, Some(hash(1, 5))), "the matching edge reads");
    assert!(
        !open(5, Some(hash(2, 5))),
        "another chain's block at the edge"
    );
    assert!(!open(6, Some(hash(1, 6))), "an edge above the archive");
    // Before the first commit the edge is genesis, recorded without a hash.
    assert!(open(5, None));
}

/// A database that records no edge hash never committed a reorg (every commit records one),
/// so a staged reorg ending at the disk-edge height is discarded, not applied.
#[test]
fn a_staged_reorg_is_not_applied_without_the_edge_hash() {
    let dir = tempfile::tempdir().expect("temp dir");
    let archive = archive_with_chain_a(dir.path());
    archive
        .on_before_commit(Some((5, 5)), &[chain_b_layer(5, 4)], Some(5), None)
        .expect("stage reorg");
    drop(archive);
    let archive =
        RocksDbArchiveStore::open(dir.path().join("archive"), ArchiveMode::Plain).expect("reopen");
    archive.reconcile_to(5, None).expect("reconcile");
    // Chain A's block 5 is still archived: reads at block 4 see its entry.
    let view = archive
        .state_view(4, root(1, 4), 5, Some(hash(1, 5)), live_snapshot(5))
        .expect("open")
        .expect("chain A kept");
    assert_eq!(
        view.account_state(ACCOUNT).expect("read").map(|a| a.nonce),
        Some(4)
    );
}
