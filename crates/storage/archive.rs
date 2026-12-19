//! # Archive hooks
//!
//! The on-disk state is a single version keyed by trie path: every commit overwrites the
//! paths its blocks wrote, so once a newer block commits on top of an older one, the older
//! block's state is gone from disk. An archive backend keeps that history.
//!
//! On every commit the store hands the backend, for each committed block, the value every
//! written key held before that block: the same reverse diffs the state-history journal
//! records (see [`crate::journal`]), less the trie keys a backend that keeps trie nodes only
//! at checkpoints would not record (see [`ArchiveBackend::deferred_merkle_stride`]). The
//! backend persists them before the main database commits, so it is never behind the disk,
//! and later answers reads of the state as of any block it has archived.
//!
//! This crate ships no backend and adds no dependency for one. A node that wants history
//! attaches a backend through [`crate::StoreConfig::archive`]; without one, every path below
//! is skipped and the store behaves exactly as before.
//!
//! ## Consistency contract
//!
//! The main database records the block whose post-state is on disk (the *disk edge*, see
//! [`crate::Store::disk_edge_block`]) in the same write that moves the state. Readers pin a
//! database snapshot, read the edge through it, and pass both to the backend, which must
//! answer as if it held no entry above that edge.
//!
//! A commit is archived in two steps. [`ArchiveBackend::on_before_commit`] runs before the
//! main write and [`ArchiveBackend::on_after_commit`] after it. A plain commit is archived in
//! the first step: entries above the edge are invisible to readers until the main write
//! lands, and [`ArchiveBackend::reconcile_to`] drops them on the next start if it never did.
//! A deep-reorg commit replaces archived blocks of the abandoned chain, which must survive a
//! main write that never lands, so the first step only stages it and the second applies it;
//! `reconcile_to` finishes or discards a staged reorg after a crash, by whether the disk
//! reached it.

use std::{fmt::Debug, sync::Arc};

use ethrex_common::{
    Address, H256, U256,
    types::{AccountState, BlockNumber},
};
use ethrex_trie::TrieDB;

use crate::{
    api::{NativeSubtreeSummary, StorageReadView},
    error::StoreError,
    journal::{FlatDiff, ReverseDiffEntry},
};

/// Depth-3 (`4,096`-bucket) state commitment snapshot captured at an exact pinned block identity
/// `(block_number, block_hash, state_root)` for a native sparse archive on inline-Merkle storage.
#[derive(Debug, Clone)]
pub struct NativeMerkleSnapshotInput {
    pub block_number: BlockNumber,
    pub block_hash: H256,
    pub state_root: H256,
    pub level3: Vec<NativeSubtreeSummary>,
    /// Canonical RLP account values for any `HashedSingleLeaf` entries in `level3`.
    pub singleton_values: Vec<(H256, Vec<u8>)>,
}

/// Per-block root commitment input for a native sparse archive.
#[derive(Debug, Clone)]
pub enum NativeMerkleBlockRootInput {
    SameAsParent {
        block_number: BlockNumber,
    },
    Snapshot(NativeMerkleSnapshotInput),
    /// Pre-verified, pre-encoded depth-1 [`HistoricalRootSummary`] produced immediately during
    /// checkpoint capture so non-stride blocks do not retain 4,096-bucket snapshots in memory.
    PreEncodedSummary {
        block_number: BlockNumber,
        encoded: Vec<u8>,
    },
}

/// Native Merkle commitment batch published atomically alongside flat reverse diffs during an
/// inline-Merkle (`EthrexDB` v6) archive checkpoint.
#[derive(Debug, Clone, Default)]
pub struct NativeMerkleCommitBatch {
    pub checkpoints: Vec<NativeMerkleSnapshotInput>,
    pub block_roots: Vec<NativeMerkleBlockRootInput>,
}

/// One committed block's reverse diffs, in the order the store commits them (oldest first).
///
/// Every diff entry is `(on_disk_key, previous_value)`: the exact key written to its column
/// family (storage keys carry their nibble-encoded account prefix) and the value it held
/// before this block, or `None` when this block created it. A deleted key appears with its
/// previous value; the store writes the deletion itself.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArchiveCommitLayer {
    /// Number of the committed block.
    pub block_number: BlockNumber,
    /// Hash of the committed block.
    pub block_hash: H256,
    /// State root before this block: the post-state root of the block it was built on.
    pub parent_state_root: H256,
    /// Reverse diff for the account trie nodes. Empty unless the backend
    /// [needs trie diffs](ArchiveBackend::needs_trie_diffs) or the layer is journaled. A
    /// backend that keeps trie nodes only at checkpoints gets only the keys it records (see
    /// [`ArchiveBackend::deferred_merkle_stride`]) unless the layer is journaled.
    pub account_trie_diff: FlatDiff,
    /// Reverse diff for the storage trie nodes; see `account_trie_diff`.
    pub storage_trie_diff: FlatDiff,
    /// Reverse diff for the account flat key-values.
    pub account_flat_diff: FlatDiff,
    /// Reverse diff for the storage flat key-values.
    pub storage_flat_diff: FlatDiff,
}

/// An [`ArchiveCommitLayer`] whose diffs are borrowed, so a commit hands the archive the
/// diffs it already holds without copying them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ArchiveCommitLayerRef<'a> {
    /// Number of the committed block.
    pub block_number: BlockNumber,
    /// Hash of the committed block.
    pub block_hash: H256,
    /// State root before this block.
    pub parent_state_root: H256,
    /// See [`ArchiveCommitLayer::account_trie_diff`].
    pub account_trie_diff: &'a [ReverseDiffEntry],
    /// See [`ArchiveCommitLayer::storage_trie_diff`].
    pub storage_trie_diff: &'a [ReverseDiffEntry],
    /// See [`ArchiveCommitLayer::account_flat_diff`].
    pub account_flat_diff: &'a [ReverseDiffEntry],
    /// See [`ArchiveCommitLayer::storage_flat_diff`].
    pub storage_flat_diff: &'a [ReverseDiffEntry],
}

impl<'a> From<&'a ArchiveCommitLayer> for ArchiveCommitLayerRef<'a> {
    fn from(layer: &'a ArchiveCommitLayer) -> Self {
        Self {
            block_number: layer.block_number,
            block_hash: layer.block_hash,
            parent_state_root: layer.parent_state_root,
            account_trie_diff: &layer.account_trie_diff,
            storage_trie_diff: &layer.storage_trie_diff,
            account_flat_diff: &layer.account_flat_diff,
            storage_flat_diff: &layer.storage_flat_diff,
        }
    }
}

impl ArchiveCommitLayerRef<'_> {
    /// An owned copy of this layer.
    pub fn to_layer(&self) -> ArchiveCommitLayer {
        ArchiveCommitLayer {
            block_number: self.block_number,
            block_hash: self.block_hash,
            parent_state_root: self.parent_state_root,
            account_trie_diff: self.account_trie_diff.to_vec(),
            storage_trie_diff: self.storage_trie_diff.to_vec(),
            account_flat_diff: self.account_flat_diff.to_vec(),
            storage_flat_diff: self.storage_flat_diff.to_vec(),
        }
    }
}

/// Read access to the state as of one archived block.
///
/// A view reads a single, fixed version of the archive, pinned when it was opened, so a
/// commit or reorg that lands while it is read cannot show through it.
pub trait HistoricalStateView: Send + Sync {
    /// The account at `address`, or `None` if it did not exist in this state.
    fn account_state(&self, address: Address) -> Result<Option<AccountState>, StoreError>;

    /// The account at `address` for a read of its balance, nonce and code hash, or `None` if
    /// it did not exist in this state. Its storage root may be [`UNCOMPUTED_STORAGE_ROOT`]
    /// where [`Self::account_state`] would compute the exact one at a cost, which still reads
    /// as storage that is not empty: only for reads that need no exact storage root.
    fn account_info(&self, address: Address) -> Result<Option<AccountState>, StoreError> {
        self.account_state(address)
    }

    /// The value of `address`'s storage slot `storage_key`, or `None` if unset.
    fn storage_at(&self, address: Address, storage_key: H256) -> Result<Option<U256>, StoreError>;

    /// Batched lookup of `(hashed_address, storage_root, raw_storage_key)` entries against this
    /// archived state snapshot. Entries whose `storage_root` is `EMPTY_TRIE_HASH` resolve to
    /// `None` without touching disk.
    fn storage_at_hashed_batch(
        &self,
        slots: &[(H256, H256, H256)],
    ) -> Result<Vec<Option<U256>>, StoreError> {
        let _ = slots;
        Err(StoreError::Custom(
            "storage_at_hashed_batch not supported by historical state view".to_string(),
        ))
    }

    /// A read-only [`TrieDB`] over the account trie of this state, or `None` if the archive
    /// keeps no trie nodes.
    fn account_trie_db(&self) -> Option<Box<dyn TrieDB>> {
        None
    }

    /// Like [`Self::account_trie_db`], for the storage trie of the account whose hashed
    /// address is `hashed_address`.
    fn storage_trie_db(&self, _hashed_address: H256) -> Option<Box<dyn TrieDB>> {
        None
    }
}

/// The storage root a flat account value recorded for a block inside a window merkleized
/// once holds when the window changed the account's storage before that block and the root
/// was never computed (see [`ArchiveBackend::deferred_merkle_stride`]). No trie hashes to
/// it. Reads that need the exact root rebuild it from the account's flat storage history.
pub const UNCOMPUTED_STORAGE_ROOT: H256 = H256::zero();

/// A store of historical state, fed by the main store's commits.
///
/// Every read takes `disk_edge_block`, `disk_edge_hash` and `live_snapshot` together: a
/// snapshot of the main database and the disk edge (number and block hash) read through it.
/// The backend answers from its own entries up to that edge and from the snapshot for keys no
/// archived block above the requested one changed. A backend whose pinned version did not
/// archive that very edge block (a deep reorg landed between the two snapshots) refuses the
/// read.
pub trait ArchiveBackend: Debug + Send + Sync {
    /// Returns `true` when the archive is configured for bulk historical ingestion
    /// (`--archive.bulk-ingest`), allowing the storage backend to leave metadata RocksDB
    /// compactions unthrottled during multi-million-header and historical block syncs.
    fn is_bulk_ingest(&self) -> bool {
        false
    }
    /// Called before the main database commits `layers`. A plain commit
    /// (`reorg_heights == None`) is persisted durably here. A deep-reorg commit
    /// (`reorg_heights == Some((t, d))`: the archived blocks at heights `t..=d` belong to the
    /// abandoned chain) is only staged here, durably, and applied by
    /// [`Self::on_after_commit`]. If this returns an error the main database does not commit.
    ///
    /// `disk_edge_block` is the block whose state the disk holds before this commit, so an
    /// archive receiving its first commit knows the oldest state it can serve.
    ///
    /// `irreversible_upto`, when set, is a block no deep reorg can unwind, now or later: the
    /// state-history journal, which every deep reorg needs an entry from for each block it
    /// unwinds, holds none at or below it and never will again. When it is set, the main
    /// database has also made `disk_edge_block` durable, so no crash takes the disk edge
    /// below it. The backend may drop what it keeps only to roll back blocks at or below both
    /// it and `disk_edge_block`. `None` promises nothing.
    fn on_before_commit(
        &self,
        reorg_heights: Option<(BlockNumber, BlockNumber)>,
        layers: &[ArchiveCommitLayer],
        disk_edge_block: Option<BlockNumber>,
        irreversible_upto: Option<BlockNumber>,
    ) -> Result<(), StoreError>;

    /// [`Self::on_before_commit`] with borrowed layers, the hook the store calls. The default
    /// copies them and calls [`Self::on_before_commit`]; a backend that can stage borrowed
    /// diffs overrides it to skip the copy.
    fn on_before_commit_borrowed(
        &self,
        reorg_heights: Option<(BlockNumber, BlockNumber)>,
        layers: &[ArchiveCommitLayerRef<'_>],
        disk_edge_block: Option<BlockNumber>,
        irreversible_upto: Option<BlockNumber>,
    ) -> Result<(), StoreError> {
        let owned: Vec<ArchiveCommitLayer> =
            layers.iter().map(ArchiveCommitLayerRef::to_layer).collect();
        self.on_before_commit(reorg_heights, &owned, disk_edge_block, irreversible_upto)
    }

    /// Like [`Self::on_before_commit_borrowed`], additionally persisting native Merkle commitments
    /// (`MERKLE_CHECKPOINTS`, `MERKLE_STATE_HISTORY`, `MERKLE_BLOCK_ROOT`, `MERKLE_DIRTY_PREFIXES`)
    /// atomically in the same durable write when `native_merkle` is `Some`.
    fn on_before_commit_with_native_merkle(
        &self,
        reorg_heights: Option<(BlockNumber, BlockNumber)>,
        layers: &[ArchiveCommitLayerRef<'_>],
        disk_edge_block: Option<BlockNumber>,
        irreversible_upto: Option<BlockNumber>,
        _native_merkle: Option<&NativeMerkleCommitBatch>,
    ) -> Result<(), StoreError> {
        self.on_before_commit_borrowed(reorg_heights, layers, disk_edge_block, irreversible_upto)
    }

    /// Computes, verifies against `state_root`, and encodes the compact depth-1
    /// `MERKLE_BLOCK_ROOT` summary directly from the 16 depth-1 state anchors (`0x0..=0xf`),
    /// avoiding 4,096-bucket depth-3 extraction and re-hashing on non-checkpoint blocks.
    fn encode_native_block_root_summary_from_level1(
        &self,
        _block_number: BlockNumber,
        _state_root: H256,
        _level1: &[NativeSubtreeSummary; 16],
    ) -> Result<Option<Vec<u8>>, StoreError> {
        Ok(None)
    }

    /// Computes, verifies against `snapshot.state_root`, and encodes the compact depth-1
    /// `MERKLE_BLOCK_ROOT` summary for a non-checkpoint block so callers can release the full
    /// 4,096-bucket `NativeMerkleSnapshotInput` immediately instead of buffering it across a batch.
    fn encode_native_block_root_summary(
        &self,
        _snapshot: &NativeMerkleSnapshotInput,
    ) -> Result<Option<Vec<u8>>, StoreError> {
        Ok(None)
    }

    /// For an archive that keeps trie nodes only at checkpoints
    /// ([`Self::deferred_merkle_stride`] is `Some(stride)` with `stride > 0`), and records each
    /// trie key once per checkpoint interval: moves from `keys` to `touched` the trie keys
    /// (storage trie keys when `is_storage`, account trie keys otherwise) the archive has
    /// already recorded in the interval of `block_number`, and that the next commit, whose
    /// first block is `first_block`, will leave recorded and not record again. The store then
    /// reads no pre-image for them.
    ///
    /// Moving a key the next commit would record loses that key's value at the checkpoint,
    /// so a backend moves one only when certain; keeping every key is always correct. The
    /// default keeps every key.
    fn retain_untouched_sparse_trie_keys<'k>(
        &self,
        _first_block: BlockNumber,
        _block_number: BlockNumber,
        _is_storage: bool,
        _keys: &mut Vec<&'k [u8]>,
        _touched: &mut Vec<&'k [u8]>,
    ) {
    }

    /// Called once the main database has committed what [`Self::on_before_commit`] received,
    /// with the same `reorg_heights`. Applies a staged deep reorg. An error here leaves the
    /// main commit in place; the backend must finish the work before archiving anything else.
    fn on_after_commit(
        &self,
        _reorg_heights: Option<(BlockNumber, BlockNumber)>,
    ) -> Result<(), StoreError> {
        Ok(())
    }

    /// Brings the archive in line with the main database on start: drops archived blocks
    /// above `disk_edge_block` (a write whose main commit never landed), and finishes or
    /// discards a staged deep reorg depending on whether the disk reached it, which
    /// `disk_edge_hash` (the hash of the block the disk holds, when recorded) tells apart when
    /// the abandoned and the new chain reach the same height. Errors if the archive is behind
    /// the main database or starts after it, since the blocks it lacks cannot be recovered.
    fn reconcile_to(
        &self,
        disk_edge_block: BlockNumber,
        disk_edge_hash: Option<H256>,
    ) -> Result<(), StoreError>;

    /// Initializes a fresh (empty) archive at a cryptographically verified SnapSync pivot
    /// `(pivot_number, pivot_hash, pivot_state_root)` so live blocks from `pivot_number + 1`
    /// onward are archived immediately while historical blocks `0..=pivot_number` await verified
    /// backfill.
    ///
    /// Idempotent when the archive is already initialized at the exact same pivot with no blocks
    /// archived yet; refuses if the archive already holds blocks or a different pivot.
    fn initialize_at_verified_pivot(
        &self,
        _pivot_number: BlockNumber,
        _pivot_hash: H256,
        _pivot_state_root: H256,
        _pivot_snapshot: Option<&NativeMerkleSnapshotInput>,
    ) -> Result<(), StoreError> {
        Err(StoreError::Custom(
            "verified SnapSync pivot initialization is not supported by this archive backend"
                .to_string(),
        ))
    }

    /// Lowest block whose state the archive can serve, or `None` before its first commit.
    fn oldest_archived_block(&self) -> Result<Option<BlockNumber>, StoreError>;

    /// Highest block the archive holds, or `None` while it is empty.
    fn highest_archived_block(&self) -> Result<Option<BlockNumber>, StoreError>;

    /// Whether the archive keeps trie nodes, so historical tries (and Merkle proofs) can be
    /// opened, and not only flat account and storage values.
    fn supports_proofs(&self) -> bool;

    /// Returns every distinct hashed storage slot (`H256`) that the archive has ever recorded in
    /// its flat storage history for `hashed_address`.
    ///
    /// Used by inline-Merkle v2 (`ethrexdb`) execution recorders to enumerate pre-existing
    /// storage slots on account storage wipes (`SELFDESTRUCT` / empty-account deletion) without
    /// maintaining a second persistent slot index. Backends that do not index storage flat
    /// history by account prefix return an empty vector.
    fn known_storage_slot_hashes(&self, _hashed_address: H256) -> Result<Vec<H256>, StoreError> {
        Ok(Vec::new())
    }

    /// Whether the archive stores trie node history, so the store must capture trie-node
    /// pre-images for it. Flat key-value pre-images are always captured.
    fn needs_trie_diffs(&self) -> bool {
        true
    }

    /// Whether bulk execution may run blocks the archive records in windows merkleized
    /// once, and how windows must be cut: `Some(0)` when the archive keeps no trie history,
    /// `Some(stride)` when it keeps trie nodes only as of every `stride`-th block (a window
    /// then never crosses a multiple of `stride`, which ends its window), `None` when it
    /// needs every block's trie nodes.
    ///
    /// Inside a window, an account whose storage a block changed has no computed storage
    /// root until the window's last block: the flat value recorded as such an account's state
    /// before a later block of the window holds [`UNCOMPUTED_STORAGE_ROOT`] instead.
    ///
    /// A backend that returns `Some(stride)` with `stride > 0` records each trie key once per
    /// interval between checkpoints (block 0 and blocks 1 to `stride` form the first), at
    /// its first change there. The store relies on it: a layer the journal does not need
    /// hands over only the trie keys no earlier layer of the same commit and interval handed
    /// over, nor the ones [`Self::retain_untouched_sparse_trie_keys`] reports recorded.
    fn deferred_merkle_stride(&self) -> Option<u64> {
        None
    }

    /// Whether the archive can serve block `block_number` with state root `state_root`.
    /// Agrees with [`Self::state_view`] returning `Some`.
    fn has_historical_state(
        &self,
        block_number: BlockNumber,
        state_root: H256,
        disk_edge_block: BlockNumber,
        disk_edge_hash: Option<H256>,
        live_snapshot: &dyn StorageReadView,
    ) -> Result<bool, StoreError>;

    /// Opens the state as of block `block_number`, or `None` if the archive does not hold it
    /// or the block's state root is not `state_root`. The view pins the archive version it
    /// checked the root against.
    fn state_view(
        &self,
        block_number: BlockNumber,
        state_root: H256,
        disk_edge_block: BlockNumber,
        disk_edge_hash: Option<H256>,
        live_snapshot: Arc<dyn StorageReadView>,
    ) -> Result<Option<Box<dyn HistoricalStateView>>, StoreError>;

    /// A read-only [`TrieDB`] over the account trie of block `block_number`, checked against
    /// `state_root` like [`Self::state_view`]; `None` if the archive keeps no trie nodes or
    /// does not hold that state. Opening several tries of one block through one
    /// [`Self::state_view`] shares a single pinned archive version.
    fn account_trie_db(
        &self,
        block_number: BlockNumber,
        state_root: H256,
        disk_edge_block: BlockNumber,
        disk_edge_hash: Option<H256>,
        live_snapshot: Arc<dyn StorageReadView>,
    ) -> Result<Option<Box<dyn TrieDB>>, StoreError> {
        Ok(self
            .state_view(
                block_number,
                state_root,
                disk_edge_block,
                disk_edge_hash,
                live_snapshot,
            )?
            .and_then(|view| view.account_trie_db()))
    }

    /// Like [`Self::account_trie_db`], for the storage trie of the account whose hashed
    /// address is `hashed_address`.
    #[allow(clippy::too_many_arguments)]
    fn storage_trie_db(
        &self,
        block_number: BlockNumber,
        state_root: H256,
        hashed_address: H256,
        disk_edge_block: BlockNumber,
        disk_edge_hash: Option<H256>,
        live_snapshot: Arc<dyn StorageReadView>,
    ) -> Result<Option<Box<dyn TrieDB>>, StoreError> {
        Ok(self
            .state_view(
                block_number,
                state_root,
                disk_edge_block,
                disk_edge_hash,
                live_snapshot,
            )?
            .and_then(|view| view.storage_trie_db(hashed_address)))
    }
}
