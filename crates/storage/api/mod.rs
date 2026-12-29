//! # Storage Backend API
//!
//! This module provides a thin, minimal interface for storage backends:
//!
//! - Thin: Minimal set of operations that databases must provide
//! - Simple: Avoids type-system complexity and focuses on core functionality
//!
//! Rather than implementing business logic in each database backend, this API
//! provides low-level primitives that higher-level code can build upon.
//! This eliminates code duplication and makes adding new database backends trivial.
//!
//! The API differentiates between three types of database access:
//!
//! - Read views ([`StorageReadView`]): read-only views of the database,
//!   with no atomicity guarantees between operations.
//! - Write batches ([`StorageWriteBatch`]): write batch functionality, with
//!   atomicity guarantees at commit time.
//! - Locked views ([`StorageLockedView`]): read-only views of a point in time (snapshots), right now it's
//!   only used during snap-sync.

use crate::error::StoreError;
use std::{
    fmt::Debug,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    thread::ThreadId,
    time::Duration,
};

pub mod tables;

/// Store-scoped RAII permit bounding lookahead prefetch to at most one in-flight task across all
/// concurrent or cancelled batches.
pub struct LookaheadPermit(std::sync::Arc<std::sync::atomic::AtomicBool>);

impl LookaheadPermit {
    pub fn try_acquire(flag: &std::sync::Arc<std::sync::atomic::AtomicBool>) -> Option<Self> {
        flag.compare_exchange(
            false,
            true,
            std::sync::atomic::Ordering::AcqRel,
            std::sync::atomic::Ordering::Acquire,
        )
        .ok()
        .map(|_| Self(std::sync::Arc::clone(flag)))
    }
}

impl Drop for LookaheadPermit {
    fn drop(&mut self) {
        self.0.store(false, std::sync::atomic::Ordering::Release);
    }
}

/// Type alias for the result of a prefix iterator.
/// Called with the hash and the raw bytecode of each code visited.
pub type CodeVisitor<'a> = &'a mut dyn FnMut(ethrex_common::H256, &[u8]) -> Result<(), StoreError>;

pub type PrefixResult = Result<(Box<[u8]>, Box<[u8]>), StoreError>;

/// Per-column-family on-disk statistics, for DB observability.
#[derive(Debug, Clone, Default)]
pub struct CfStats {
    pub name: String,
    /// Live SST bytes on disk for this CF.
    pub live_sst_bytes: u64,
    /// Total SST bytes incl. not-yet-compacted/obsolete (for space amplification).
    pub total_sst_bytes: u64,
    /// Estimated live (logical) data size.
    pub live_data_bytes: u64,
    /// Estimated number of keys.
    pub num_keys: u64,
    /// Live SST file count across all levels.
    pub num_files: u64,
    /// Live SST file count at level 0 (overlapping uncompacted SSTs).
    pub l0_files: u64,
    /// Live blob file bytes (only ACCOUNT_CODES uses blobs).
    pub blob_bytes: u64,
    /// Estimated pending compaction bytes (write-debt indicator).
    pub pending_compaction_bytes: u64,
    /// Current memtable bytes for this CF.
    pub memtable_bytes: u64,
}

/// Snapshot of RocksDB observability stats: per-CF sizes plus DB-wide block-cache
/// counters. Read from RocksDB properties (+ statistics, when enabled).
#[derive(Debug, Clone, Default)]
pub struct RocksDbStats {
    pub cfs: Vec<CfStats>,
    pub block_cache_usage_bytes: u64,
    pub block_cache_capacity_bytes: u64,
    pub block_cache_pinned_bytes: u64,
    pub running_compactions: u64,
    /// Cumulative block-cache hits (0 unless RocksDB statistics are enabled).
    pub block_cache_hits: u64,
    /// Cumulative block-cache misses (0 unless RocksDB statistics are enabled).
    pub block_cache_misses: u64,
}

/// Output of a Format v2 Unified Inline-Merkle block commit:
/// `(new_state_root, updated_storage_roots, dirty_state_buckets)`.
pub type V2CommitOutput = (
    ethrex_common::H256,
    Vec<(ethrex_common::H256, ethrex_common::H256)>,
    usize,
);

/// What one block applied to an [`InlineMerkleV2PreviewBranch`] gives: the new tip's state root,
/// and the storage root there of the account of each of the block's updates, in their order.
pub type V2PreviewBlockRoots = (
    ethrex_common::H256,
    Vec<(ethrex_common::Address, ethrex_common::H256)>,
);

/// A block of a chain applied at once to an [`InlineMerkleV2PreviewBranch`].
#[derive(Debug, Default)]
pub struct PreviewChainBlock {
    /// The block's changes, at most one update per address, except for the write below.
    pub updates: Vec<ethrex_common::types::AccountUpdate>,
    /// The account and slot the block stores its parent's hash in before anything else
    /// (EIP-2935), if it does. That hash comes from the state root of the block before, so it
    /// is not known when the chain is handed over.
    pub parent_hash_slot: Option<(ethrex_common::Address, ethrex_common::H256)>,
}

impl PreviewChainBlock {
    /// All of the block's changes, its parent's hash being `parent_hash`: a write the block
    /// made later to the same slot, or clearing the account's storage, prevails.
    pub fn into_updates(
        self,
        parent_hash: ethrex_common::H256,
    ) -> Vec<ethrex_common::types::AccountUpdate> {
        let mut updates = self.updates;
        let Some((address, slot)) = self.parent_hash_slot else {
            return updates;
        };
        let value = ethrex_common::U256::from_big_endian(parent_hash.as_bytes());
        match updates.iter_mut().find(|update| update.address == address) {
            Some(update) if update.removed || update.removed_storage => {}
            Some(update) => {
                update.added_storage.entry(slot).or_insert(value);
            }
            None => {
                let mut update = ethrex_common::types::AccountUpdate::new(address);
                update.added_storage.insert(slot, value);
                updates.push(update);
            }
        }
        updates
    }
}

/// The Format v2 branch-mutation lock (see [`StorageBackend::lock_v2_branch_mutation`]), which
/// records the thread holding it. An operation that must run under the lock can then take it
/// when its caller does not hold it, and go ahead when the caller does, instead of deadlocking.
#[derive(Debug, Default)]
pub struct V2BranchLock {
    lock: Mutex<()>,
    holder: Mutex<Option<ThreadId>>,
}

impl V2BranchLock {
    pub fn lock(&self) -> Result<V2BranchGuard<'_>, StoreError> {
        let guard = self.lock.lock().map_err(|_| StoreError::LockError)?;
        *self.lock_holder() = Some(std::thread::current().id());
        Ok(V2BranchGuard {
            lock: self,
            _guard: guard,
        })
    }

    /// Takes the lock unless the current thread already holds it, in which case there is
    /// nothing to release and `None` is returned.
    pub fn lock_unless_held(&self) -> Result<Option<V2BranchGuard<'_>>, StoreError> {
        if self.is_held_by_current_thread() {
            return Ok(None);
        }
        self.lock().map(Some)
    }

    /// Whether the current thread holds the lock.
    pub fn is_held_by_current_thread(&self) -> bool {
        *self.lock_holder() == Some(std::thread::current().id())
    }

    /// Leaf lock: held only to read or write the holder.
    fn lock_holder(&self) -> MutexGuard<'_, Option<ThreadId>> {
        self.holder.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// [`V2BranchLock`] held by the current thread, released on drop. Never sent to another thread,
/// so the holder it records stays right.
#[must_use = "the branch lock is released as soon as the guard drops"]
#[derive(Debug)]
pub struct V2BranchGuard<'a> {
    lock: &'a V2BranchLock,
    _guard: MutexGuard<'a, ()>,
}

impl Drop for V2BranchGuard<'_> {
    fn drop(&mut self) {
        // Runs before `_guard` releases the lock, so no other thread sees itself recorded.
        *self.lock.lock_holder() = None;
    }
}

/// Reads the blocks that children are being committed on, as `(number, hash)`. See
/// [`CanonicalCheckpointRequest::extended_blocks`].
pub type ExtendedBlocksVisitor<'v> = dyn FnMut(&[(u64, ethrex_common::H256)]) + 'v;

/// Calls its argument with the blocks that children are being committed on, their list locked
/// meanwhile, as [`CanonicalCheckpointRequest::extended_blocks`] does. See
/// [`StorageBackend::set_inline_merkle_v2_extended_blocks`].
pub type ExtendedBlocksSource = Arc<dyn Fn(&mut ExtendedBlocksVisitor<'_>) + Send + Sync>;

/// How [`StorageBackend::checkpoint_inline_merkle_v2_canonical`] picks its target.
pub struct CanonicalCheckpointRequest<'a> {
    /// Canonical blocks to leave unsealed below the newest one whose data is on disk.
    pub retain: u64,
    /// Seal at least the older half of the unsealed canonical blocks even if that leaves
    /// fewer than `retain`, to free overlay depth and memory.
    pub relieve_capacity: bool,
    /// Calls its argument with the blocks that children are being committed on, their list
    /// locked meanwhile, so the argument must take no lock. Called once canonical updates are
    /// locked out, to pick the target, and again to reserve it, so that a block registered in
    /// between is not missed. Nothing above the newest canonical ancestor of any of them is
    /// sealed, so that each child can still be committed however the canonical chain moved.
    pub extended_blocks: &'a dyn Fn(&mut ExtendedBlocksVisitor<'_>),
    /// The block among [`Self::extended_blocks`] that the caller commits a child on, if any.
    /// When nothing may be sealed only because of the other blocks, the checkpoint reports
    /// [`CanonicalCheckpointOutcome::DeferredByContention`].
    pub caller_block: Option<(u64, ethrex_common::H256)>,
    /// Asked each time a target is picked, with canonical updates locked out, right before the
    /// target is reserved, and once no target is left to pick. `Ok(false)` gives the
    /// checkpoint up.
    pub admit: &'a dyn Fn() -> Result<bool, StoreError>,
    /// Give the checkpoint up while a snap-sync pivot installation has left its recovery files
    /// on disk, rather than reconcile them first, which syncs the history WAL and the directory
    /// with canonical updates locked out.
    pub defer_pivot_recovery: bool,
}

/// Result of [`StorageBackend::checkpoint_inline_merkle_v2_canonical`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CanonicalCheckpointOutcome {
    Advanced(CanonicalCheckpointAdvance),
    /// No canonical block above the durable head may be sealed.
    NothingEligible,
    /// [`CanonicalCheckpointRequest::admit`] refused.
    NotAdmitted,
    /// Nothing was sealed because of blocks that other callers are committing children on:
    /// either they alone leave nothing to seal that
    /// [`CanonicalCheckpointRequest::caller_block`] would allow, or they kept being registered
    /// while the target was picked. Trying again once they are committed may seal.
    DeferredByContention,
}

/// A durable checkpoint that completed, with the time spent in each of its stages.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CanonicalCheckpointAdvance {
    pub block_number: u64,
    pub block_hash: ethrex_common::H256,
    /// Durable head before the checkpoint.
    pub previous_durable: u64,
    /// Newest canonical block whose data was on disk when the target was picked.
    pub canonical_head: u64,
    pub code_slab_flush: Duration,
    pub wal_sync: Duration,
    pub seal: Duration,
}

/// A durable checkpoint about to advance the durable head, as a [`CheckpointArchiveHook`] sees it.
///
/// The checkpoint holds its own locks meanwhile, and one that copies the database shuts every
/// other use of the backend out, so a hook must read and write through this alone: opening a view
/// of the backend would wait for the checkpoint that is waiting for the hook.
pub struct CheckpointSeal<'a> {
    /// Number, hash and state root of the durable head before the seal. The hash is zero for a
    /// database that holds nothing but the genesis state.
    pub durable: (u64, ethrex_common::H256, ethrex_common::H256),
    /// Number and hash of the canonical block to seal, reserved until the checkpoint ends.
    pub target: (u64, ethrex_common::H256),
    /// The store of the chain history, already synced to disk.
    pub history: &'a dyn StorageBackend,
    /// Opens the state after the block with this hash and state root, from the durable head up to
    /// the target.
    pub state_of: &'a dyn Fn(
        ethrex_common::H256,
        ethrex_common::H256,
    ) -> Result<Arc<dyn StorageReadView>, StoreError>,
}

/// Commits an attached archive ahead of every durable checkpoint, so that the durable head never
/// passes the blocks the archive holds, whatever asked for the checkpoint and whenever the node
/// stops.
///
/// Checkpoints run one at a time, and each calls:
///
/// 1. [`Self::enter`], before it takes any lock of its own, holding the guard until it ends.
/// 2. [`Self::before_superblock_seal`], once its target is reserved and the chain history is on
///    disk, right before the durable head advances. If this fails the checkpoint fails with it,
///    and the durable head stays where it was.
/// 3. [`Self::after_superblock_seal`], right after, with how the seal went.
///
/// [`Self::before_superblock_seal`] must not wait for canonical updates or block commits: they
/// may be waiting for the checkpoint.
pub trait CheckpointArchiveHook: Debug + Send + Sync {
    /// Shuts out whatever must not overlap a checkpoint, such as replacing the database, until
    /// the guard drops.
    fn enter(&self) -> Result<MutexGuard<'_, ()>, StoreError>;

    /// Whether the archive holds so much in memory for the blocks above the durable head that a
    /// checkpoint should seal some of them without waiting for more. Asked between checkpoints.
    fn wants_checkpoint(&self) -> bool {
        false
    }

    /// Makes the archive hold, on disk, every block above the durable head up to the target.
    fn before_superblock_seal(
        &self,
        seal: &CheckpointSeal<'_>,
    ) -> Result<ArchiveSealToken, StoreError>;

    /// Settles what [`Self::before_superblock_seal`] committed. After a failed seal, either durable
    /// head may be the one on disk, so the blocks stay archived and every later checkpoint is
    /// refused until a restart brings the archive in line with the head it finds. An error is only
    /// logged: it does not change how the seal went.
    fn after_superblock_seal(
        &self,
        seal: &CheckpointSeal<'_>,
        token: ArchiveSealToken,
        seal_result: &Result<(), StoreError>,
    ) -> Result<(), StoreError>;
}

/// The archive holds every block up to the target of a checkpoint that has not said yet whether it
/// sealed it. Dropped before [`CheckpointArchiveHook::after_superblock_seal`] settles it, as when
/// the seal panics, it raises the flag that refuses later checkpoints.
#[must_use = "the checkpoint must say how the seal went"]
#[derive(Debug, Default)]
pub struct ArchiveSealToken {
    unsettled: Option<Arc<std::sync::atomic::AtomicBool>>,
}

impl ArchiveSealToken {
    /// A token that raises `unsettled` unless it is settled. The default one has nothing to
    /// settle.
    pub(crate) fn new(unsettled: Arc<std::sync::atomic::AtomicBool>) -> Self {
        Self {
            unsettled: Some(unsettled),
        }
    }

    pub(crate) fn settle(mut self) {
        self.unsettled = None;
    }
}

impl Drop for ArchiveSealToken {
    fn drop(&mut self) {
        if let Some(unsettled) = self.unsettled.take() {
            unsettled.store(true, std::sync::atomic::Ordering::SeqCst);
        }
    }
}

/// Streaming iterator yielding sorted `(account_hash, AccountState)` entries for bulk ingestion.
pub type BulkAccountIter<'a> = Box<
    dyn Iterator<
            Item = Result<(ethrex_common::H256, ethrex_common::types::AccountState), StoreError>,
        > + 'a,
>;

/// Streaming iterator yielding sorted `(slot_hash, U256)` entries for a single contract.
pub type BulkSlotIter<'a> =
    Box<dyn Iterator<Item = Result<(ethrex_common::H256, ethrex_common::U256), StoreError>> + 'a>;

/// Bounded-memory per-contract storage slot opener for streaming inline-Merkle bulk ingestion.
///
/// Implementations MUST yield strictly ascending `slot_hash` entries for each `account_hash`.
/// May be called up to twice for contracts exceeding the small-contract in-memory threshold.
pub trait FlatStateSlotOpener {
    fn open_slots<'a>(
        &'a self,
        account_hash: ethrex_common::H256,
    ) -> Result<BulkSlotIter<'a>, StoreError>;
}

/// Per-shard storage slot opener whose yielded iterators borrow only the parent source lifetime
/// `'a`, enabling each parallel shard worker thread to own its opener locally without `Sync`.
pub trait ShardedFlatStateSlotOpener<'a> {
    fn open_slots(
        &mut self,
        account_hash: ethrex_common::H256,
    ) -> Result<BulkSlotIter<'a>, StoreError>;
}

/// Opaque handle for an off-line verified inline-Merkle v2 (EthrexDB Format v6) staged pivot
/// database file that has NOT yet been swapped into the live database.
///
/// Dropping this handle without calling [`StorageBackend::activate_staged_inline_merkle_v2_pivot`]
/// cleanly deletes the staged file and its pre-built sidecars without mutating live state.
pub trait StagedInlineMerkleV2Pivot: Send {
    fn computed_root(&self) -> ethrex_common::H256;
    fn into_any(self: Box<Self>) -> Box<dyn std::any::Any + Send>;
}

/// Incremental, thread-safe (`Send + Sync`) Format v6 sharded bulk-load staging session.
///
/// Allows Snap Sync to stream completed byte-shards into the off-line staging `PageStore` and
/// verify each shard immediately from hot OS page cache concurrently with Bulk Storage, rebuild
/// only shards mutated by Healing, and finalize via
/// [`StorageBackend::finish_inline_merkle_v2_sharded_bulk_session`] without re-reading the full
/// database. Dropping without finalizing automatically deletes the temporary staging file.
///
/// **Verification & durability boundary:** Each shard's flat and Merkle pages are cryptographically
/// verified from disk immediately after construction via [`Self::build_and_verify_shard`].
/// Finalization stitches the 256 verified shard summaries, verifies the top-level fanout pages and
/// exact expected state root fail-closed, and calls `sync_all()` before runtime open and atomic
/// swap. Post-verification silent bitrot in previously verified leaf pages prior to activation is
/// outside the bulk-load verification boundary and is caught on runtime page CRC32C reads.
pub trait ShardedBulkLoadSession: Send + Sync {
    /// Maximum recommended parallel burst worker count for finalizing remaining shards (`8` on
    /// `<= 40 GiB` hosts, up to `32` on `> 40 GiB` hosts).
    fn max_workers(&self) -> usize;

    /// Number of shards currently built and verified on disk.
    fn completed_shards(&self) -> usize;

    /// Returns `true` if `shard_idx` currently has a completed on-disk-verified build.
    fn is_shard_completed(&self, shard_idx: usize) -> bool;

    /// Current physical byte size of the temporary staging file backing this session, or `None` if
    /// metadata could not be queried (callers treat `None` conservatively as bloat-exceeded).
    fn staging_file_bytes(&self) -> Option<u64>;

    /// Build `shard_idx` directly into the staged `PageStore` and immediately verify all written
    /// flat and Merkle pages from disk while hot in the OS page cache. Thread-safe across distinct
    /// `shard_idx`; calling again for an already-completed shard atomically replaces it upon
    /// verified success.
    fn build_and_verify_shard(
        &self,
        shard_idx: usize,
        source: &dyn ShardedFlatStateSource,
    ) -> Result<(), StoreError>;

    fn into_any(self: Box<Self>) -> Box<dyn std::any::Any + Send + Sync>;
}

/// Sharded bounded-memory flat-state provider for parallel Format v6 inline-Merkle bulk ingestion.
///
/// Implementations must be `Sync` because
/// [`StorageBackend::bulk_load_inline_merkle_v2_sharded_staged_pivot`] invokes [`Self::open_shard`]
/// concurrently across worker threads, each owning a disjoint inclusive first-byte bucket range
/// `[bucket_lo..=bucket_hi]`.
pub trait ShardedFlatStateSource: Sync {
    /// Strictly ascending, pairwise disjoint inclusive `(bucket_lo, bucket_hi)` first-byte ranges.
    fn shard_ranges(&self) -> &[(u8, u8)];

    /// Open an independent account iterator and storage-slot opener for `shard_idx`
    /// (`account_hash[0] in bucket_lo..=bucket_hi`).
    #[allow(clippy::type_complexity)]
    fn open_shard<'a>(
        &'a self,
        shard_idx: usize,
        bucket_lo: u8,
        bucket_hi: u8,
    ) -> Result<
        (
            BulkAccountIter<'a>,
            Box<dyn ShardedFlatStateSlotOpener<'a> + 'a>,
        ),
        StoreError,
    >;
}

/// Lock-free clonable Wave-1 pre-merkle prefetch handle bound to an active Format v2 inline-Merkle
/// block commit session.
pub trait InlineMerkleV2PrefetchHandle: Send + Sync {
    /// Submit pre-hashed `(AccountHash, SlotHash)` Wave-1 dirty hints off Core 0.
    fn submit_wave1_hashed_hints(&self, accounts: Vec<[u8; 32]>, slots: Vec<([u8; 32], [u8; 32])>);

    /// Returns `true` once the owning block session has entered `finish()` or been dropped.
    fn is_cancelled(&self) -> bool;
}

/// Streaming Format v2 Unified Inline-Merkle block commit session enabling exec/merkle overlap.
pub trait InlineMerkleV2Session: Send {
    /// Return a clonable `Send + Sync` Wave-1 dirty-key prefetch handle bound to this session.
    fn prefetch_handle(&self) -> Option<std::sync::Arc<dyn InlineMerkleV2PrefetchHandle>> {
        None
    }

    /// Stream a batch of per-tx `AccountUpdate`s during `exec`, overlapping address/slot hashing,
    /// dirty `D=4`/`D=3` page prefetching, and speculative per-contract `storage_root` hashing.
    fn push_updates(&mut self, updates: &[ethrex_common::types::AccountUpdate]);

    /// Zero-copy streaming ingestion of a [`ethrex_common::types::CompactAccountUpdateBatch`],
    /// avoiding intermediate `Vec<AccountUpdate>` + per-account `SeededHashMap` allocations.
    fn push_compact_batch(&mut self, batch: &ethrex_common::types::CompactAccountUpdateBatch) {
        if !batch.is_empty() {
            let updates = batch.to_account_updates();
            self.push_updates(&updates);
        }
    }

    /// Ingest a [`ethrex_common::types::CompactAccountUpdateBatch`] into the session's dirty map
    /// without dispatching speculative waves yet, allowing callers to coalesce multiple queued
    /// batches before a single [`Self::flush_buffered_wave`] dispatch.
    fn push_compact_batch_buffered(
        &mut self,
        batch: &ethrex_common::types::CompactAccountUpdateBatch,
    ) {
        self.push_compact_batch(batch);
    }

    /// Dispatch any speculative prefetch/merkle waves buffered by
    /// [`Self::push_compact_batch_buffered`].
    fn flush_buffered_wave(&mut self) {}

    /// Pure-memory post-ingestion preparation (materializing the final update payload and dropping
    /// ingestion-only caches) that may run BEFORE the execution/validation commit gate without
    /// publishing or mutating any database state. Callers must not invoke `push_*` or
    /// `flush_buffered_wave` afterward.
    fn prepare_finish(&mut self) {}

    /// Finalize the block post-exec and publish atomically, returning
    /// `(new_state_root, updated_storage_roots, dirty_state_buckets)`.
    fn finish(self: Box<Self>) -> Result<V2CommitOutput, StoreError>;
}

/// A private chain of candidate blocks on top of one held Format v2/v6 inline-Merkle block,
/// computing each block's exact Yellow Paper `state_root` without writing pages, appending to
/// the ring or moving the canonical head. Each [`Self::apply_block`] takes only that block's
/// changes on top of the previous one, so a chain of `B` blocks costs `B` deltas rather than the
/// `B²` of re-applying every block's cumulative changes to the parent.
pub trait InlineMerkleV2PreviewBranch: Send {
    /// The state root of the branch tip: the parent's root until a block changes state.
    fn state_root(&self) -> ethrex_common::H256;

    /// Applies one block's `updates`, at most one per address, on top of the branch tip and
    /// returns the new tip's state root. Empty `updates` change nothing and return the current
    /// root. On error the tip stays where it was, but the branch may refuse everything from then
    /// on; an exhausted overlay budget is [`StoreError::PreviewOverlayBudgetExceeded`], raised
    /// before any Merkle work when the block's rows alone cannot fit.
    fn apply_block(
        &mut self,
        updates: &[ethrex_common::types::AccountUpdate],
    ) -> Result<ethrex_common::H256, StoreError>;

    /// The storage root of `address` at the branch tip, or `None` when no such account exists
    /// there.
    fn account_storage_root(
        &self,
        address: ethrex_common::Address,
    ) -> Result<Option<ethrex_common::H256>, StoreError>;

    /// [`Self::apply_block`], also returning the storage root each account of `updates` has at
    /// the new tip, the empty-trie root for one that does not exist there. This default reads
    /// the roots back once the block is applied, so an error reading one leaves the tip at the
    /// new block.
    fn apply_block_with_storage_roots(
        &mut self,
        updates: &[ethrex_common::types::AccountUpdate],
    ) -> Result<V2PreviewBlockRoots, StoreError> {
        let state_root = self.apply_block(updates)?;
        let storage_roots = updates
            .iter()
            .map(|update| {
                let storage_root = self
                    .account_storage_root(update.address)?
                    .unwrap_or(*ethrex_common::constants::EMPTY_TRIE_HASH);
                Ok((update.address, storage_root))
            })
            .collect::<Result<_, StoreError>>()?;
        Ok((state_root, storage_roots))
    }

    /// Applies `blocks` in order, as [`Self::apply_block_with_storage_roots`] applies each, and
    /// returns what each gives. `parent_hash` is the hash of the block before the first;
    /// `block_hash` is called once per block, in order, with its index in `blocks` and its state
    /// root, and gives the block's hash, which the next block stores (see
    /// [`PreviewChainBlock::parent_hash_slot`]), or an error to stop there. On error the tip is
    /// at some block of the chain, or before it.
    ///
    /// This default computes one root after the other. All that ties a block to the root before
    /// it is one slot, so an implementation can work on the rest of every block at once.
    fn apply_block_chain(
        &mut self,
        parent_hash: ethrex_common::H256,
        blocks: Vec<PreviewChainBlock>,
        block_hash: &mut dyn FnMut(
            usize,
            ethrex_common::H256,
        ) -> Result<ethrex_common::H256, StoreError>,
    ) -> Result<Vec<V2PreviewBlockRoots>, StoreError> {
        let mut parent_hash = parent_hash;
        let mut roots = Vec::with_capacity(blocks.len());
        for (index, block) in blocks.into_iter().enumerate() {
            let applied = self.apply_block_with_storage_roots(&block.into_updates(parent_hash))?;
            parent_hash = block_hash(index, applied.0)?;
            roots.push(applied);
        }
        Ok(roots)
    }

    /// The estimated bytes the branch holds for the blocks applied to it, charged against the
    /// budget it was opened with. After a block failed part way they include what the branch
    /// still holds of it.
    fn estimated_overlay_bytes(&self) -> usize;

    /// Fails with [`StoreError::PreviewOverlayBudgetExceeded`] when a block changing `accounts`
    /// accounts and writing `slots` storage slots cannot fit what is left of the overlay
    /// budget, for a caller to check before it builds such a block's updates. The counts do not
    /// tell which of them the branch holds already, so all are taken as new: close to the
    /// budget this can refuse a block that [`Self::apply_block`] would take.
    fn ensure_rows_fit(&self, accounts: usize, slots: usize) -> Result<(), StoreError>;
}

/// Private, non-publishing incremental state-root session for pre-Byzantium per-transaction
/// receipt state roots on Format v2/v6 inline-Merkle backends.
///
/// Each [`Self::apply`] advances only the private continuation branch (or evaluates against
/// the pinned base branch if the private continuation hits its depth or overlay byte budget)
/// and leaves canonical head, durable head, rollback floor, archive contents, and publication
/// epoch untouched. Failed calls leave session state unmodified.
pub trait IntermediateRootSession: Send {
    fn apply(
        &mut self,
        updates: &[ethrex_common::types::AccountUpdate],
    ) -> Result<ethrex_common::H256, StoreError>;
}

/// Snapshot of active speculative overlay ring occupancy and byte pressure for Format v2/v6
/// inline-Merkle storage.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct InlineMerkleV2OverlayPressure {
    pub active_layers: usize,
    pub sealed_layers: usize,
    pub max_window: usize,
    pub active_bytes: usize,
    pub budget_bytes: usize,
    pub durable_block_number: u64,
    pub head_block_number: u64,
    pub chunks_ready: usize,
    pub chunks_total: usize,
    pub chunk_bytes: usize,
    pub reclaim_pending_bytes: usize,
}

/// Per-phase timing breakdown (in microseconds) and counters for the most recently completed
/// Format v2/v6 durable checkpoint.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct InlineMerkleV2CheckpointTimings {
    pub target_block: u64,
    pub blocks: u64,
    pub flat_ops: usize,
    pub merkle_ops: usize,
    pub dirty_pages: usize,
    pub fl_pages: usize,
    pub code_slab_us: u64,
    pub wal_sync_us: u64,
    pub fold_us: u64,
    pub prefetch_us: u64,
    pub flat_mutate_us: u64,
    pub merkle_mutate_us: u64,
    pub fl_finalize_us: u64,
    pub write_pages_us: u64,
    pub sync1_us: u64,
    pub root_write_us: u64,
    pub sync2_us: u64,
    pub cache_admit_us: u64,
    pub row_cache_us: u64,
    pub anchor_cache_us: u64,
    pub rebase_us: u64,
    pub db_total_us: u64,
    pub cover_folded: usize,
    pub cover_raw: usize,
    pub flat_mutate_only_us: u64,
    pub flat_encode_us: u64,
    pub flat_drop_us: u64,
    pub wb_kicks: u64,
    pub wb_us: u64,
    pub cadm_admitted: usize,
    pub cadm_snap_rebuilds: u32,
    pub ring_peak_layers: usize,
    pub ring_peak_bytes: usize,
}

/// Canonical Yellow Paper MPT account + storage proof synthesized on demand from a Format v2/v6
/// inline-Merkle database snapshot.
#[derive(Debug, Clone)]
pub struct InlineMerkleV2Proof {
    pub account: Option<ethrex_common::types::AccountState>,
    pub account_proof: Vec<Vec<u8>>,
    pub storage_proofs: Vec<(ethrex_common::H256, ethrex_common::U256, Vec<Vec<u8>>)>,
}

/// Proves accounts and their storage slots against one inline-Merkle state, which it pins when
/// it opens: every proof is against [`Self::state_root`], however the database moves meanwhile.
///
/// The proofs of one reader share the part of the state trie above the account buckets, so a
/// request proving many accounts, such as a block's witness, proves them all through one
/// reader, from as many threads as it likes.
pub trait InlineMerkleV2ProofReader: Send + Sync {
    /// The state every proof is against.
    fn state_root(&self) -> ethrex_common::H256;

    /// The proof of the account whose hashed address is `account_hash` and of the slots whose
    /// hashed keys are `slot_hashes`, one storage proof per slot, in order: the proof
    /// [`StorageBackend::get_inline_merkle_v2_hashed_proof`] gives at [`Self::state_root`].
    fn prove_hashed(
        &self,
        account_hash: ethrex_common::H256,
        slot_hashes: &[ethrex_common::H256],
    ) -> Result<InlineMerkleV2Proof, StoreError>;
}

/// Backend-agnostic MPT child reference exported from an inline-Merkle database snapshot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NativeMptChildRef {
    Empty,
    Hash(ethrex_common::H256),
    Inline(Vec<u8>),
}

/// Backend-agnostic canonical subtree commitment exported from an inline-Merkle database snapshot.
///
/// Contains purely logical Ethereum MPT semantics (zero physical page IDs or internal layouts).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NativeSubtreeSummary {
    Empty,
    SingleLeaf {
        key: ethrex_common::H256,
        value_rlp: Vec<u8>,
    },
    HashedSingleLeaf {
        key: ethrex_common::H256,
        leaf_hash: ethrex_common::H256,
        child_depth: u8,
    },
    BranchAt {
        branch_path: Vec<u8>,
        branch_ref: NativeMptChildRef,
        is_split: bool,
        is_colocated_split: bool,
        inline_children: Option<Box<[NativeSubtreeSummary; 16]>>,
    },
}

/// This trait provides a minimal set of operations required from a database backend.
/// Implementations should focus on providing efficient access to the underlying storage
/// without implementing business logic.
pub trait StorageBackend: Debug + Send + Sync {
    /// Removes all data from the specified table.
    fn clear_table(&self, table: &'static str) -> Result<(), StoreError>;

    /// Opens a new read view.
    fn begin_read(&self) -> Result<Arc<dyn StorageReadView>, StoreError>;

    /// Opens a read view of the chain history alone: the tables of
    /// [`crate::backend::chain_history::CHAIN_HISTORY_TABLES`], such as headers, bodies,
    /// receipts, canonical hashes, block numbers and transaction locations, and
    /// `CHAIN_DATA`, the chain's metadata such as the earliest, safe and finalized block
    /// numbers, and `FULLSYNC_REPLAY`. A backend that keeps the state apart from the history opens it without
    /// pinning a state snapshot, which these reads never need, and fails reads of any
    /// other table through it, so state, code and reads mixing both go through
    /// `begin_read`.
    fn begin_history_read(&self) -> Result<Arc<dyn StorageReadView>, StoreError> {
        self.begin_read()
    }

    /// Returns `true` iff this backend is backed by an external read cache (e.g. RocksDB block
    /// cache / OS page cache) that benefits from speculative read-ahead prefetching. In-memory
    /// backends return `false` so speculative sweeps never hold snapshots across overlapping writes.
    fn has_read_cache(&self) -> bool {
        false
    }

    /// Returns the currently mounted immutable chain-history generation, if any.
    fn mounted_history(&self) -> Option<Arc<dyn crate::history_router::MountedHistory>> {
        None
    }

    /// Atomically installs or clears the mounted immutable chain-history generation.
    fn set_mounted_history(
        &self,
        _mounted: Option<Arc<dyn crate::history_router::MountedHistory>>,
    ) -> Result<(), StoreError> {
        Ok(())
    }

    /// Zero-copy point lookup without allocating a `StorageReadView` wrapper or copying the value.
    fn get_pinned_with(
        &self,
        table: &'static str,
        key: &[u8],
        f: &mut dyn FnMut(&[u8]),
    ) -> Result<bool, StoreError> {
        self.begin_read()?.get_pinned_with(table, key, f)
    }

    /// Zero-copy point lookup that avoids inserting missed blocks into backend block caches
    /// (e.g. RocksDB `ReadOptions::set_fill_cache(false)`). Used by speculative warm-start
    /// reads that populate application-level caches without polluting shared DB block caches.
    fn get_pinned_no_cache_with(
        &self,
        table: &'static str,
        key: &[u8],
        f: &mut dyn FnMut(&[u8]),
    ) -> Result<bool, StoreError> {
        self.get_pinned_with(table, key, f)
    }

    /// Optional native zero-RLP typed account lookup by pre-hashed 32-byte account key.
    fn get_flat_account_typed(
        &self,
        _hashed_address: &[u8; 32],
    ) -> Option<Result<Option<ethrex_common::types::AccountState>, StoreError>> {
        None
    }

    /// Optional native raw-bytecode lookup bypassing RLP/jumpdest decoding (e.g. `ethrexdb::CodeSlab`).
    fn get_raw_code_typed(
        &self,
        _code_hash: &[u8; 32],
    ) -> Option<Result<Option<bytes::Bytes>, StoreError>> {
        None
    }

    /// Optional O(1) native raw-bytecode existence check (e.g. `ethrexdb::CodeSlab::contains`).
    fn contains_raw_code_typed(&self, _code_hash: &[u8; 32]) -> Option<bool> {
        None
    }

    /// Returns `true` iff this backend runs Format v2 Unified Inline-Merkle (eliminating
    /// `ACCOUNT_TRIE_NODES` and `STORAGE_TRIE_NODES`, computing Yellow Paper roots directly via
    /// `commit_flat_v2_block`).
    fn is_inline_merkle_v2(&self) -> bool {
        false
    }

    /// Returns `true` iff this Format v2 inline-Merkle backend currently holds `state_root`
    /// anywhere in its active reorg window (readable via `begin_snapshot_read_at_state_root`).
    fn inline_merkle_v2_has_root(&self, _state_root: ethrex_common::H256) -> bool {
        false
    }

    /// Returns `true` iff `state_root` is either the active head or a rollbackable ancestor in
    /// the unsealed reorg window so a child block can be executed and committed on top of it.
    fn inline_merkle_v2_can_extend_root(&self, state_root: ethrex_common::H256) -> bool {
        self.inline_merkle_v2_has_root(state_root)
    }

    /// Returns `true` iff the exact block `(block_number, block_hash, state_root)` is currently
    /// readable in this Format v2 inline-Merkle backend (immune to equal-state-root siblings).
    fn inline_merkle_v2_has_block(
        &self,
        _block_number: u64,
        _block_hash: ethrex_common::H256,
        state_root: ethrex_common::H256,
    ) -> bool {
        self.inline_merkle_v2_has_root(state_root)
    }

    /// Returns `true` iff the exact block `(block_number, block_hash, state_root)` is either the
    /// active head or an unsealed ancestor that can be rolled back to and extended immediately.
    fn inline_merkle_v2_can_extend_block(
        &self,
        _block_number: u64,
        _block_hash: ethrex_common::H256,
        state_root: ethrex_common::H256,
    ) -> bool {
        self.inline_merkle_v2_can_extend_root(state_root)
    }

    /// Configured unsealed rollback window (in blocks) for Format v2 inline-Merkle storage.
    fn inline_merkle_v2_rollback_window(&self) -> usize {
        usize::MAX
    }

    /// Lowest block number reachable via in-memory rollback on Format v2 inline-Merkle storage
    /// (`max(durable_head.number, in_flight_ckpt_floor)`). Returns `None` on legacy backends.
    fn inline_merkle_v2_rollback_floor(&self) -> Option<u64> {
        None
    }

    /// Number of unsealed blocks currently held above the durable checkpoint on Format v2
    /// inline-Merkle storage. Returns `0` on legacy backends.
    fn inline_merkle_v2_unsealed_depth(&self) -> usize {
        0
    }

    /// Snapshot of active speculative overlay ring occupancy and byte pressure on Format v2
    /// inline-Merkle storage. Returns `None` on legacy backends.
    fn inline_merkle_v2_overlay_pressure(&self) -> Option<InlineMerkleV2OverlayPressure> {
        None
    }

    /// Per-phase timing breakdown for the most recently completed Format v2 durable checkpoint.
    /// Returns `None` on legacy backends.
    fn inline_merkle_v2_last_checkpoint_timings(&self) -> Option<InlineMerkleV2CheckpointTimings> {
        None
    }

    /// Target `(block_number, block_hash)` of any in-flight durable checkpoint operation on
    /// Format v2 inline-Merkle storage. Returns `None` when no checkpoint is in flight or on
    /// legacy backends.
    fn inline_merkle_v2_in_flight_checkpoint_target(&self) -> Option<(u64, ethrex_common::H256)> {
        None
    }

    /// Acquire the exclusive Format v2 branch-mutation lock when running on inline-Merkle v2
    /// storage (returns `Ok(None)` on legacy backends). Serializes branch reconciliation,
    /// execution/commit, rollback, canonical FCU publication, and checkpoint target selection.
    fn lock_v2_branch_mutation(&self) -> Result<Option<V2BranchGuard<'_>>, StoreError> {
        Ok(None)
    }

    /// Current head `state_root` of this Format v2 inline-Merkle backend.
    fn inline_merkle_v2_head_root(&self) -> Option<ethrex_common::H256> {
        None
    }

    /// Current head `(block_number, block_hash, state_root)` of this Format v2 inline-Merkle backend.
    fn inline_merkle_v2_head_block(
        &self,
    ) -> Option<(u64, ethrex_common::H256, ethrex_common::H256)> {
        None
    }

    /// Current durable checkpoint `(block_number, block_hash, state_root)` persisted on disk in
    /// this Format v2 inline-Merkle backend.
    fn inline_merkle_v2_durable_head_block(
        &self,
    ) -> Option<(u64, ethrex_common::H256, ethrex_common::H256)> {
        None
    }

    /// Number of durable folded delta runs currently stacked above the physical CoW base.
    fn inline_merkle_v2_durable_delta_run_count(&self) -> usize {
        0
    }

    /// Reserve the store-scoped single lookahead prefetch permit before collecting hint vectors
    /// or queuing a blocking worker.
    fn try_acquire_lookahead_permit(&self) -> Option<LookaheadPermit> {
        None
    }

    /// Best-effort read-only prefetch warming the backend page cache for upcoming blocks'
    /// accounts and pre-hashed `(account_hash, slot_hash)` storage pairs, stopping promptly
    /// if `cancel` becomes `true`.
    fn prefetch_flat_state_hints(
        &self,
        _accounts: &[ethrex_common::Address],
        _storage: &[(ethrex_common::H256, ethrex_common::H256)],
        _cancel: &std::sync::atomic::AtomicBool,
    ) {
    }

    /// Generates a canonical Yellow Paper MPT account + storage proof from a Format v2/v6
    /// inline-Merkle snapshot at `state_root` using pre-hashed 32-byte `account_hash` and
    /// `slot_hashes`. Returns `Ok(None)` if `state_root` is unavailable or on legacy backends.
    fn get_inline_merkle_v2_hashed_proof(
        &self,
        _state_root: ethrex_common::H256,
        _account_hash: ethrex_common::H256,
        _slot_hashes: &[ethrex_common::H256],
    ) -> Result<Option<InlineMerkleV2Proof>, StoreError> {
        Ok(None)
    }

    /// A reader proving accounts against the Format v2/v6 inline-Merkle state `state_root`,
    /// which it pins. Returns `Ok(None)` if `state_root` is unavailable or on legacy backends.
    fn open_inline_merkle_v2_proof_reader(
        &self,
        _state_root: ethrex_common::H256,
    ) -> Result<Option<std::sync::Arc<dyn InlineMerkleV2ProofReader>>, StoreError> {
        Ok(None)
    }

    /// Monotonic database generation counter bumped on every bulk activation.
    fn inline_merkle_v2_generation(&self) -> u64 {
        0
    }

    /// Atomically roll back 1 block iff the current Format v2 head matches `(block_number,
    /// block_hash, state_root)` and is still unsealed (used to unwind an invalid block whose
    /// computed state root failed header validation). Runs under the branch lock, taking it
    /// unless the calling thread already holds it.
    fn rollback_inline_merkle_v2_if_head(
        &self,
        _block_number: u64,
        _block_hash: ethrex_common::H256,
        _state_root: ethrex_common::H256,
    ) -> Result<bool, StoreError> {
        Ok(false)
    }

    /// Roll back the Format v2 active head to an ancestor `(block_number, block_hash, state_root)`
    /// inside the unsealed reorg window under the backend writer fence. Runs under the branch
    /// lock, taking it unless the calling thread already holds it.
    fn rollback_inline_merkle_v2_to_block(
        &self,
        _block_number: u64,
        _block_hash: ethrex_common::H256,
        _state_root: ethrex_common::H256,
    ) -> Result<(), StoreError> {
        Ok(())
    }

    /// Advance the Format v2 durable checkpoint boundary up to a validated, durable canonical
    /// `block_hash` (if present above the current durable head). Never checkpoints speculative
    /// blocks past `block_hash`, and fails with
    /// [`StoreError::CheckpointConflictsWithHeldBlock`] rather than seal past the newest
    /// canonical ancestor of a block given by
    /// [`Self::set_inline_merkle_v2_extended_blocks`].
    fn checkpoint_inline_merkle_v2_through(
        &self,
        _block_hash: ethrex_common::H256,
    ) -> Result<(), StoreError> {
        Ok(())
    }

    /// Gives the backend the blocks that children are being committed on. Every durable
    /// checkpoint it takes from then on that names no blocks of its own, as
    /// [`CanonicalCheckpointRequest::extended_blocks`] does, reads them when it reserves its
    /// target and seals nothing past the newest canonical ancestor of any of them: a
    /// checkpoint of the canonical tip seals up to that ancestor, and one that must seal past
    /// it, through a given block or for a copy of the database, fails with
    /// [`StoreError::CheckpointConflictsWithHeldBlock`]. A block given after a checkpoint
    /// reserved its target may still be sealed past. Backends without durable checkpoints
    /// ignore it.
    fn set_inline_merkle_v2_extended_blocks(&self, _blocks: ExtendedBlocksSource) {}

    /// Advance the Format v2 durable checkpoint to a block chosen from the canonical chain as it
    /// is when the checkpoint is reserved, under the lock that canonical updates also take. A
    /// reorg that lowered the head since the caller decided to checkpoint is therefore always
    /// taken into account.
    fn checkpoint_inline_merkle_v2_canonical(
        &self,
        _request: &CanonicalCheckpointRequest<'_>,
    ) -> Result<CanonicalCheckpointOutcome, StoreError> {
        Ok(CanonicalCheckpointOutcome::NothingEligible)
    }

    /// Whether a Format v2 commit was refused for exceeding the overlay memory budget and no
    /// commit or checkpoint has succeeded since, or an attached archive asks for a checkpoint
    /// (see [`CheckpointArchiveHook::wants_checkpoint`]).
    fn inline_merkle_v2_overlay_budget_exhausted(&self) -> bool {
        false
    }

    /// Attaches the archive that every durable checkpoint this backend takes from then on, of any
    /// kind, must commit to before it advances the durable head (see [`CheckpointArchiveHook`]).
    /// The backend then also leaves the recovery files of a pivot installation in place until the
    /// archive has been brought to the pivot. Backends without durable checkpoints ignore it.
    fn set_checkpoint_archive_hook(&self, _hook: Arc<dyn CheckpointArchiveHook>) {}

    /// Flush any attached bytecode slab (`CodeSlab`) durably to disk before publishing dependent state.
    fn flush_code_slab(&self) -> Result<(), StoreError> {
        Ok(())
    }

    /// Atomically bulk-load a complete sorted flat-state snapshot at `(block_number, block_hash)`
    /// into an inline-Merkle v2 backend via staging file, exact root + optional full Merkle
    /// verification, runtime-mode open validation, fsync, atomic rename, and hot-swap activation.
    ///
    /// On ANY error (including `expected_state_root` mismatch), the staging file is deleted and
    /// the previously active database remains completely untouched.
    fn bulk_load_inline_merkle_v2(
        &self,
        _block_number: u64,
        _block_hash: ethrex_common::H256,
        _expected_state_root: Option<ethrex_common::H256>,
        _verify_merkle_after_load: bool,
        _accounts: BulkAccountIter<'_>,
        _slot_opener: &dyn FlatStateSlotOpener,
    ) -> Result<ethrex_common::H256, StoreError> {
        Err(StoreError::Custom(
            "bulk_load_inline_merkle_v2 not supported by backend".to_string(),
        ))
    }

    /// Like [`Self::bulk_load_inline_merkle_v2`], but retains the durable pivot-installation
    /// manifest and previous database generation backup (`.prev`) until the caller finishes
    /// persisting canonical metadata in RocksDB and invokes [`Self::complete_pivot_installation`].
    fn bulk_load_inline_merkle_v2_staged_pivot(
        &self,
        block_number: u64,
        block_hash: ethrex_common::H256,
        expected_state_root: Option<ethrex_common::H256>,
        verify_merkle_after_load: bool,
        accounts: BulkAccountIter<'_>,
        slot_opener: &dyn FlatStateSlotOpener,
    ) -> Result<ethrex_common::H256, StoreError> {
        self.bulk_load_inline_merkle_v2(
            block_number,
            block_hash,
            expected_state_root,
            verify_merkle_after_load,
            accounts,
            slot_opener,
        )
    }

    /// Like [`Self::bulk_load_inline_merkle_v2_staged_pivot`], but builds disjoint first-byte
    /// shards in parallel directly into the Format v6 staging file.
    fn bulk_load_inline_merkle_v2_sharded_staged_pivot(
        &self,
        _block_number: u64,
        _block_hash: ethrex_common::H256,
        _expected_state_root: Option<ethrex_common::H256>,
        _verify_merkle_after_load: bool,
        _source: &dyn ShardedFlatStateSource,
    ) -> Result<ethrex_common::H256, StoreError> {
        Err(StoreError::Custom(
            "bulk_load_inline_merkle_v2_sharded_staged_pivot not supported by backend".to_string(),
        ))
    }

    /// Build and verify an inline-Merkle v2 (EthrexDB Format v6) staged pivot database file
    /// completely off-line WITHOUT acquiring live publication locks or mutating `ethrexdb.dat`.
    /// Call [`Self::activate_staged_inline_merkle_v2_pivot`] under `Store::lock_fcu` once final
    /// target authorization is confirmed, or simply drop the handle to discard it cleanly.
    fn stage_inline_merkle_v2_pivot(
        &self,
        _block_number: u64,
        _block_hash: ethrex_common::H256,
        _expected_state_root: Option<ethrex_common::H256>,
        _verify_merkle_after_load: bool,
        _accounts: BulkAccountIter<'_>,
        _slot_opener: &dyn FlatStateSlotOpener,
    ) -> Result<Box<dyn StagedInlineMerkleV2Pivot>, StoreError> {
        Err(StoreError::Custom(
            "stage_inline_merkle_v2_pivot not supported by backend".to_string(),
        ))
    }

    /// Sharded parallel equivalent of [`Self::stage_inline_merkle_v2_pivot`].
    fn stage_inline_merkle_v2_sharded_pivot(
        &self,
        _block_number: u64,
        _block_hash: ethrex_common::H256,
        _expected_state_root: Option<ethrex_common::H256>,
        _verify_merkle_after_load: bool,
        _source: &dyn ShardedFlatStateSource,
    ) -> Result<Box<dyn StagedInlineMerkleV2Pivot>, StoreError> {
        Err(StoreError::Custom(
            "stage_inline_merkle_v2_sharded_pivot not supported by backend".to_string(),
        ))
    }

    /// Open an incremental, thread-safe Format v6 sharded bulk-load session (`V6ShardedBulkSession`)
    /// backed by a private temporary staging file.
    fn open_inline_merkle_v2_sharded_bulk_session(
        &self,
        _shard_ranges: &[(u8, u8)],
    ) -> Result<Box<dyn ShardedBulkLoadSession>, StoreError> {
        Err(StoreError::Custom(
            "open_inline_merkle_v2_sharded_bulk_session not supported by backend".to_string(),
        ))
    }

    /// Finalize an incremental [`ShardedBulkLoadSession`] into an off-line verified
    /// [`StagedInlineMerkleV2Pivot`] ready for [`Self::activate_staged_inline_merkle_v2_pivot`].
    fn finish_inline_merkle_v2_sharded_bulk_session(
        &self,
        _session: Box<dyn ShardedBulkLoadSession>,
        _block_number: u64,
        _block_hash: ethrex_common::H256,
        _expected_state_root: Option<ethrex_common::H256>,
    ) -> Result<Box<dyn StagedInlineMerkleV2Pivot>, StoreError> {
        Err(StoreError::Custom(
            "finish_inline_merkle_v2_sharded_bulk_session not supported by backend".to_string(),
        ))
    }

    /// Atomically activate a previously staged inline-Merkle v2 pivot handle into the live
    /// database, recording the durable pivot-installation manifest and `.prev` backup when
    /// `keep_manifest` is `true`.
    fn activate_staged_inline_merkle_v2_pivot(
        &self,
        _staged: Box<dyn StagedInlineMerkleV2Pivot>,
        _keep_manifest: bool,
    ) -> Result<ethrex_common::H256, StoreError> {
        Err(StoreError::Custom(
            "activate_staged_inline_merkle_v2_pivot not supported by backend".to_string(),
        ))
    }

    /// Restore the live inline-Merkle v2 database from its pending `.prev` backup after a
    /// confirmed-not-landed RocksDB canonical publication failure.
    fn rollback_pending_pivot_installation(&self) -> Result<(), StoreError> {
        Ok(())
    }

    /// Verify the active pivot installation matches `(block_number, block_hash, state_root)` and
    /// fsync RocksDB's WAL containing the canonical FCU and `flushed_upto` BEFORE persisting
    /// dependent archive pivot metadata and BEFORE retiring the pivot manifest.
    fn sync_committed_pivot_wal(
        &self,
        _block_number: u64,
        _block_hash: ethrex_common::H256,
        _state_root: ethrex_common::H256,
    ) -> Result<(), StoreError> {
        Ok(())
    }

    /// Mark an active pivot installation complete after RocksDB canonical head and `flushed_upto`
    /// are durable, removing the pivot-installation manifest and previous database backup.
    fn complete_pivot_installation(
        &self,
        _block_number: u64,
        _block_hash: ethrex_common::H256,
        _state_root: ethrex_common::H256,
    ) -> Result<(), StoreError> {
        Ok(())
    }

    /// If backend open recovered an already-committed SnapSync pivot installation whose
    /// post-FCU `complete_pivot_installation` was interrupted by a crash, returns that
    /// verified `(block_number, block_hash, state_root)`.
    fn recovered_pivot_installation(
        &self,
    ) -> Option<(u64, ethrex_common::H256, ethrex_common::H256)> {
        None
    }

    /// Visit every durable flat account in an inline-Merkle v2 backend (used for post-sync
    /// bytecode completeness checks without scanning legacy trie tables).
    fn visit_inline_merkle_v2_accounts(
        &self,
        _visitor: &mut dyn FnMut(
            ethrex_common::H256,
            ethrex_common::types::AccountState,
        ) -> Result<(), StoreError>,
    ) -> Result<bool, StoreError> {
        Ok(false)
    }

    /// Commit flat `AccountUpdate`s directly to Format v2 Unified Inline-Merkle storage,
    /// returning `(new_state_root, updated_storage_roots, dirty_state_buckets)`.
    /// When `expected_generation` is `Some(gen)`, the backend verifies under its publication
    /// fence that the active generation still matches `gen` before rolling back or committing.
    #[allow(clippy::too_many_arguments)]
    fn commit_flat_v2_block(
        &self,
        _parent_block_number: u64,
        _parent_block_hash: ethrex_common::H256,
        _parent_state_root: ethrex_common::H256,
        _block_number: u64,
        _block_hash: ethrex_common::H256,
        _expected_generation: Option<u64>,
        _updates: &[ethrex_common::types::AccountUpdate],
    ) -> Result<V2CommitOutput, StoreError> {
        Err(StoreError::Custom(
            "commit_flat_v2_block not supported by backend".to_string(),
        ))
    }

    /// Compute the exact Yellow Paper `state_root` for `updates` on top of `(parent_block_number,
    /// parent_block_hash, parent_state_root)` in a Format v2/v6 inline-Merkle backend WITHOUT
    /// mutating or publishing to the canonical database ring or disk (used by `build_payload` /
    /// `apply_account_updates_batch`).
    ///
    /// Returns `Ok(None)` when the requested parent block/state is not currently held in the
    /// backend's readable snapshot window.
    fn preview_flat_v2_state_root(
        &self,
        _parent_block_number: u64,
        _parent_block_hash: ethrex_common::H256,
        _parent_state_root: ethrex_common::H256,
        _updates: &[ethrex_common::types::AccountUpdate],
    ) -> Result<Option<ethrex_common::H256>, StoreError> {
        Err(StoreError::Custom(
            "preview_flat_v2_state_root not supported by backend".to_string(),
        ))
    }

    /// Opens an [`InlineMerkleV2PreviewBranch`] on `(parent_block_number, parent_block_hash,
    /// parent_state_root)` that takes at most `max_depth` blocks with state changes and whose
    /// private overlays may total at most `max_overlay_bytes` (further capped by the backend's
    /// own overlay budget). The branch pins the parent's state for as long as it lives, so
    /// later canonical commits, checkpoints and rollbacks do not change the roots it computes.
    ///
    /// Returns `Ok(None)` when the requested parent block/state is not currently held in the
    /// backend's readable snapshot window.
    fn begin_flat_v2_preview_branch(
        &self,
        _parent_block_number: u64,
        _parent_block_hash: ethrex_common::H256,
        _parent_state_root: ethrex_common::H256,
        _max_depth: usize,
        _max_overlay_bytes: usize,
    ) -> Result<Option<Box<dyn InlineMerkleV2PreviewBranch>>, StoreError> {
        Err(StoreError::Custom(
            "begin_flat_v2_preview_branch not supported by backend".to_string(),
        ))
    }

    /// Open a private, non-publishing incremental `StateBranch` session anchored at
    /// `(parent_block_number, parent_block_hash, parent_state_root)` for computing sequential
    /// pre-Byzantium per-transaction receipt state roots in O(delta) per transaction.
    ///
    /// Returns `Ok(None)` when the backend does not support inline-Merkle v2 or when the
    /// requested parent block/state is outside the readable snapshot window.
    fn begin_intermediate_root_session(
        &self,
        _parent_block_number: u64,
        _parent_block_hash: ethrex_common::H256,
        _parent_state_root: ethrex_common::H256,
        _max_depth: usize,
    ) -> Result<Option<Box<dyn IntermediateRootSession>>, StoreError> {
        Ok(None)
    }

    /// Begin a streaming Format v2 Unified Inline-Merkle block commit session overlapping page
    /// prefetching and speculative per-contract `storage_root` hashing with EVM execution.
    /// When `expected_generation` is `Some(gen)`, the backend verifies under its publication
    /// fence that the active generation still matches `gen` before opening the session.
    fn begin_inline_merkle_v2_session(
        &self,
        _parent_block_number: u64,
        _parent_block_hash: ethrex_common::H256,
        _parent_state_root: ethrex_common::H256,
        _block_number: u64,
        _block_hash: ethrex_common::H256,
        _expected_generation: Option<u64>,
    ) -> Result<Box<dyn InlineMerkleV2Session + '_>, StoreError> {
        Err(StoreError::Custom(
            "begin_inline_merkle_v2_session not supported by backend".to_string(),
        ))
    }

    /// [`Self::begin_inline_merkle_v2_session`] for a child of the head only: fails at once when
    /// the parent is not the head rather than roll back to it, and so never waits for the
    /// branch-mutation lock.
    fn begin_inline_merkle_v2_session_extending_head(
        &self,
        _parent_block_number: u64,
        _parent_block_hash: ethrex_common::H256,
        _parent_state_root: ethrex_common::H256,
        _block_number: u64,
        _block_hash: ethrex_common::H256,
        _expected_generation: Option<u64>,
    ) -> Result<Box<dyn InlineMerkleV2Session + '_>, StoreError> {
        Err(StoreError::Custom(
            "begin_inline_merkle_v2_session_extending_head not supported by backend".to_string(),
        ))
    }

    /// Independently recompute and verify the durable Format v2 inline-Merkle state root.
    fn verify_inline_merkle_v2(&self) -> Result<Option<ethrex_common::H256>, StoreError> {
        Ok(None)
    }

    /// Milestone 54: Inter-slot mempool prewarmer for Format v2 inline-Merkle working sets
    /// (`S3FifoPageCache`, `V2DeepAnchorCache`, and `HotStorageBucketCache`).
    /// Returns `(warmed_units, completed)` where `completed` is `false` if cancelled.
    fn prewarm_merkle_working_set(
        &self,
        _accounts: &[[u8; 32]],
        _slots: &[([u8; 32], [u8; 32])],
        _cancel: Option<&std::sync::atomic::AtomicBool>,
    ) -> (u64, bool) {
        (0, true)
    }

    /// Returns `(active_prepared, active_snapshots)` RAII pin counts for the Ira Shared Read Arena.
    fn ira_pin_counts(&self) -> (usize, usize) {
        (0, 0)
    }

    fn ira_activity_counts(&self) -> (u64, u64) {
        (0, 0)
    }

    fn ira_detailed_activity_counts(&self) -> (u64, u64, u64, u64) {
        (0, 0, 0, 0)
    }

    #[doc(hidden)]
    fn set_ira_arena_override(&self, _enabled: Option<bool>, _recommended: Option<bool>) {}

    /// Opens a read view pinned to the database as it is now: writes committed
    /// after it opens are not visible through it. For reads that must not see a
    /// commit land partway through, such as checking that a state root is held
    /// and then reading that state. Backends whose `begin_read` already reads a
    /// snapshot keep this default.
    ///
    /// Note: content-addressed immutable bytecode and bytecode-length lookups
    /// (`ACCOUNT_CODES` / `ACCOUNT_CODE_METADATA`) served from an append-only `CodeSlab`
    /// are keyed strictly by `keccak256(bytecode)` and therefore resolve identically
    /// regardless of snapshot epoch, while account/storage state and sidecar tables remain
    /// strictly snapshot-isolated.
    fn begin_snapshot_read(&self) -> Result<Arc<dyn StorageReadView>, StoreError> {
        self.begin_read()
    }

    /// Opens a read view pinned to a specific `state_root` when the backend supports multi-root
    /// MVCC snapshots (e.g. `ethrexdb` unsealed reorg window during a fork/reorg).
    fn begin_snapshot_read_at_state_root(
        &self,
        _state_root: ethrex_common::H256,
    ) -> Result<Arc<dyn StorageReadView>, StoreError> {
        self.begin_snapshot_read()
    }

    /// Opens a read view pinned to a specific `block_hash` when the backend supports multi-block
    /// MVCC snapshots (immune to equal-state-root children sharing a durable root).
    fn begin_snapshot_read_at_block_hash(
        &self,
        _block_hash: ethrex_common::types::BlockHash,
    ) -> Result<Arc<dyn StorageReadView>, StoreError> {
        self.begin_snapshot_read()
    }

    /// Creates a new write batch.
    fn begin_write(&self) -> Result<Box<dyn StorageWriteBatch + 'static>, StoreError>;

    /// Creates a locked snapshot for a specific table.
    ///
    /// This provides a persistent read-only view of a single table, optimized
    /// for batch read operations. The snapshot remains valid until dropped.
    fn begin_locked(
        &self,
        table_name: &'static str,
    ) -> Result<Box<dyn StorageLockedView + 'static>, StoreError>;

    // TODO: remove this and provide historic data via diff-layers
    /// Creates a checkpoint of the current database state at the specified path.
    fn create_checkpoint(&self, path: &Path) -> Result<(), StoreError>;

    /// Durably persists all buffered writes to disk, so a subsequent process
    /// start needs no crash recovery. Defaults to a no-op for backends that are
    /// already durable or purely in-memory.
    fn flush(&self) -> Result<(), StoreError> {
        Ok(())
    }

    /// Fsyncs the write-ahead log (WAL) without materializing memtables to SSTs.
    /// Fast (`~1 ms`) durability barrier used after canonical pivot commits and post-publication
    /// metadata updates so power loss can never lose committed RocksDB writes even when SST
    /// materialization runs asynchronously. Defaults to a no-op for in-memory backends.
    fn sync_wal(&self) -> Result<(), StoreError> {
        Ok(())
    }

    /// Returns a restricted, lock-retaining read-only handle to the underlying `ethrexdb` database
    /// when opened read-only via `EthrexDbHybridBackend::open_read_only`, enabling private CoW
    /// `ReadOnlyStateBranch` forks (`7.5 ns`) with real inline Merkle roots and `eth_getProof`
    /// witnesses without exposing raw database persistence APIs.
    #[cfg(feature = "ethrexdb")]
    fn read_only_ethrexdb(&self) -> Option<crate::backend::read_only::ReadOnlyEthrexDb> {
        None
    }

    /// Cooperative cancellable variant of [`Self::flush`] used by background post-snap
    /// maintenance so graceful shutdown or `Store::drop` can interrupt multi-CF memtable flushes
    /// between column families without delaying shutdown. Defaults to checking `cancel` before
    /// delegating to [`Self::flush`].
    fn flush_cancellable(&self, cancel: &std::sync::atomic::AtomicBool) -> Result<(), StoreError> {
        if cancel.load(std::sync::atomic::Ordering::Acquire) {
            return Ok(());
        }
        self.flush()
    }

    /// Durably flushes buffered metadata/WAL and canonical state on graceful
    /// shutdown so restarts minimize recovery work. Defaults to [`Self::flush`].
    fn flush_for_shutdown(&self) -> Result<(), StoreError> {
        self.flush()
    }

    /// [`Self::flush_for_shutdown`], leaving the `retain` newest canonical blocks above the
    /// durable head, so that a reorg of them after the restart needs no state from below it.
    /// Backends without durable checkpoints retain nothing.
    fn flush_for_shutdown_retaining(&self, _retain: u64) -> Result<(), StoreError> {
        self.flush_for_shutdown()
    }

    /// Makes the next durable checkpoint fail: with `sealed` unset, before the durable head
    /// advances, and otherwise after, as when only the last write of a checkpoint fails.
    #[cfg(any(test, feature = "testing"))]
    fn fail_next_checkpoint_for_test(&self, _sealed: bool) {}

    /// Flushes every column family to SST files and compacts them to the bottommost level.
    /// Used by offline tooling (such as PGO training DB seeding) to materialize real L6 SST
    /// files, Ribbon/Bloom filters, and BlobDB files before reopening the store.
    fn compact_all_cfs(&self) -> Result<(), StoreError> {
        Ok(())
    }

    /// Returns per-column-family and DB-wide RocksDB observability stats, or
    /// `None` for backends that don't expose them (e.g. in-memory).
    fn db_stats(&self) -> Option<RocksDbStats> {
        None
    }

    /// Lock-free sample of the shared block cache `(usage_bytes, capacity_bytes)` without
    /// acquiring the backend's global DB mutex, or `None` for backends without a bounded
    /// block cache.
    fn block_cache_usage_and_capacity(&self) -> Option<(u64, u64)> {
        None
    }

    /// Best-effort enumeration of live L1..L6 SST probe keys for the requested prioritized
    /// column families (capped at `max_keys`), ordered upper levels first (`L1..L5`) and
    /// then bottommost level (`L6`). Returns an empty list on backends without SST files.
    fn hot_sst_filter_probe_keys(
        &self,
        _tables: &[&'static str],
        _max_keys: usize,
        _should_stop: &(dyn Fn() -> bool + Sync),
    ) -> Result<Vec<SstFilterProbe>, StoreError> {
        Ok(Vec::new())
    }

    /// Rehydrate the backend's page cache from persisted hot-page hints (EthrexDB only),
    /// bounded by `max_bytes`, checking `cancel` and invoking `on_batch_yield()` before each
    /// I/O wave (returning `false` to stop immediately when foreground traffic arrives).
    /// Returns `Ok(Some((pages_admitted, pages_already_cached, stopped_early)))`, or `Ok(None)`
    /// for backends that do not support hot-page cache rehydration.
    fn warm_hot_pages_cancellable(
        &self,
        _max_bytes: usize,
        _cancel: &std::sync::atomic::AtomicBool,
        _on_batch_yield: &mut dyn FnMut() -> bool,
    ) -> Result<Option<(usize, usize, bool)>, StoreError> {
        Ok(None)
    }

    /// Atomically persist the backend's hot-page cache hints for periodic `SIGKILL`-resilient
    /// checkpointing (EthrexDB only).
    ///
    /// Cancellation and cooperative deadlines are checked before backend work and between bounded
    /// shard-snapshot chunks, CRC chunks, and `64 KiB` write chunks (outside cache locks), as well
    /// as immediately before `sync_data()` and atomic rename. Note that OS `sync_data()`/`fsync()`
    /// syscalls cannot be interrupted once entered; callers should gate admission with headroom
    /// before any latency-critical window.
    fn save_hot_pages_cancellable(
        &self,
        _cancel: &std::sync::atomic::AtomicBool,
        _on_chunk_yield: &mut dyn FnMut() -> bool,
    ) -> Result<SaveHotPagesOutcome, StoreError> {
        Ok(SaveHotPagesOutcome::Unsupported)
    }

    /// Best-effort non-blocking, cancellable SST filter warmup batch on a live (non-snapshot)
    /// view. Returns `(hits, attempted, completed)`.
    fn warm_sst_probe_batch_until(
        &self,
        table: &'static str,
        keys: &[&[u8]],
        should_stop: &(dyn Fn() -> bool + Sync),
    ) -> Result<(usize, usize, bool), StoreError> {
        if should_stop() || keys.is_empty() {
            return Ok((0, 0, !should_stop()));
        }
        let read_view = self.begin_read()?;
        Ok(read_view.warm_multi_get_until(table, keys, should_stop, None))
    }

    /// Opaque per-instance ownership token identifying this live backend instance (used to bind
    /// snap-sync reconciliation tokens and staged pivot handles strictly to the originating store).
    fn backend_instance_token(&self) -> Option<std::sync::Arc<()>> {
        None
    }

    /// Deeply verify every persisted `CodeSlab` record directly from disk (bypassing the SIEVE RAM
    /// cache: header CRC32C, record CRC32C, cryptographic `keccak256(payload) == code_hash`, and
    /// 1-to-1 index alignment). No-op on backends without a `CodeSlab`.
    fn scrub_code_slab_on_disk(&self) -> Result<(), StoreError> {
        Ok(())
    }

    /// Compacts the whole table now, so the space its deleted entries held is returned to
    /// the file system without waiting for background compaction. Blocks until done.
    /// Defaults to a no-op for backends that reclaim space as they delete.
    fn compact_table(&self, _table: &'static str) -> Result<(), StoreError> {
        Ok(())
    }

    /// A directory on the database's own file system for sorted files of rows the database
    /// takes whole (see [`Self::ingest_sst_files`]), so taking one in moves it instead of
    /// copying it; `None` for a backend that takes no such files, whose callers write rows
    /// instead.
    fn sst_ingest_dir(&self) -> Option<PathBuf> {
        None
    }

    /// A writer of a sorted file of rows for `table` at `path`, a file in
    /// [`Self::sst_ingest_dir`], built with the table's own options so the database reads it
    /// as one of the table's files. Defaults to an error for backends that take no such files.
    fn sst_file_writer<'a>(
        &'a self,
        table: &'static str,
        path: &Path,
    ) -> Result<Box<dyn SortedFileWriter + 'a>, StoreError> {
        let _ = path;
        Err(StoreError::Custom(format!(
            "this database takes no sorted files of rows into {table}"
        )))
    }

    /// Takes the sorted files at `paths`, written by [`Self::sst_file_writer`] for `table`
    /// and holding key ranges that do not overlap, into `table` whole, moving them. Defaults
    /// to an error for backends that take no such files.
    fn ingest_sst_files(&self, table: &'static str, paths: &[PathBuf]) -> Result<(), StoreError> {
        let _ = paths;
        Err(StoreError::Custom(format!(
            "this database takes no sorted files of rows into {table}"
        )))
    }

    /// Bulk-inserts raw contract bytecodes directly into an attached `CodeSlab`, returning
    /// `Ok(true)` when handled by `CodeSlab` (each entry is Keccak-256 verified and bypasses
    /// `compute_jumpdests`, RLP wrapping, and sidecar `ACCOUNT_CODE_METADATA` writes) or
    /// `Ok(false)` when callers should fall back to standard table writes.
    fn put_raw_codes_to_code_slab(
        &self,
        _codes: &[(ethrex_common::H256, &[u8])],
    ) -> Result<bool, StoreError> {
        Ok(false)
    }
}

/// Outcome of a cooperative periodic hot-page cache hint checkpoint.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SaveHotPagesOutcome {
    /// Atomically persisted `n` hot-page hints (`0` when the cache has no resident pages or is
    /// disabled, leaving any existing hints file untouched).
    Saved(usize),
    /// Cancelled cooperatively because foreground traffic, shutdown, or an authoritative save
    /// preempted the background checkpoint; any existing hints file is untouched and any temp
    /// file has been cleaned up.
    Cancelled,
    /// Backend does not support hot-page cache hint persistence.
    Unsupported,
}

/// A file of rows for one table, written in strictly ascending key order, that the database
/// takes whole (see [`StorageBackend::ingest_sst_files`]).
pub trait SortedFileWriter: Send {
    /// Adds the row `key` holding `value`: each key follows the one before.
    fn put(&mut self, key: &[u8], value: &[u8]) -> Result<(), StoreError>;

    /// Finishes the file and returns whether it holds rows. A file of none is removed
    /// instead: no database takes an empty one.
    fn finish(self: Box<Self>) -> Result<bool, StoreError>;
}

/// Best-effort SST filter/index warmup probe key for one live L1..L6 table file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SstFilterProbe {
    pub table: &'static str,
    pub level: i32,
    pub key: Vec<u8>,
}

/// Outcome of a speculative, non-blocking, cancellable batched read.
#[derive(Debug)]
pub enum SpeculativeBatchResult {
    /// Every input key produced a result in input order.
    Completed(Vec<Result<Option<Vec<u8>>, StoreError>>),
    /// Stopped early due to foreground cancellation or deadline.
    Cancelled,
    /// Speculative read pool was busy/full; caller should yield without blocking foreground work.
    Deferred,
}

/// Result slice delivered to [`StorageReadView::multi_get_pinned_with`] callbacks.
pub type PinnedSliceResult<'a> = Result<Option<&'a [u8]>, StoreError>;

/// Read-only transaction interface.
/// Provides methods to read data from the database
pub trait StorageReadView: Send + Sync {
    /// Retrieves a value by key from the specified table.
    fn get(&self, table: &'static str, key: &[u8]) -> Result<Option<Vec<u8>>, StoreError>;

    /// Zero-copy point lookup: invokes `f` with the value slice if present, returning whether a
    /// key existed. Backends supporting pinned slices (e.g. RocksDB `get_pinned_cf`) override this
    /// to avoid copying the value into a `Vec<u8>`.
    fn get_pinned_with(
        &self,
        table: &'static str,
        key: &[u8],
        f: &mut dyn FnMut(&[u8]),
    ) -> Result<bool, StoreError> {
        match self.get(table, key)? {
            Some(v) => {
                f(&v);
                Ok(true)
            }
            None => Ok(false),
        }
    }

    /// Zero-copy point lookup that avoids inserting missed blocks into backend block caches
    /// (e.g. RocksDB `ReadOptions::set_fill_cache(false)`). Always executes as a single-key
    /// point read and never enters batched foreground read pools.
    fn get_pinned_no_cache_with(
        &self,
        table: &'static str,
        key: &[u8],
        f: &mut dyn FnMut(&[u8]),
    ) -> Result<bool, StoreError> {
        self.get_pinned_with(table, key, f)
    }

    /// Returns `true` iff this read view implements native zero-RLP typed flat-KV reads.
    fn supports_typed_flat_reads(&self) -> bool {
        false
    }

    /// Returns `true` iff this read view belongs to an inline-Merkle v2 (EthrexDB v6) backend
    /// that maintains its own rollback ring and never writes `STATE_HISTORY` journal rows.
    fn is_inline_merkle_v2(&self) -> bool {
        false
    }

    /// Native zero-RLP typed account lookup by pre-hashed 32-byte account key.
    fn get_flat_account_typed(
        &self,
        _hashed_address: &[u8; 32],
    ) -> Option<Result<Option<ethrex_common::types::AccountState>, StoreError>> {
        None
    }

    /// Native zero-RLP typed storage lookup by pre-hashed 32-byte account and slot keys.
    fn get_flat_storage_typed(
        &self,
        _hashed_address: &[u8; 32],
        _hashed_slot: &[u8; 32],
    ) -> Option<Result<Option<ethrex_common::U256>, StoreError>> {
        None
    }

    /// Native zero-RLP batched account lookup by pre-hashed 32-byte account keys.
    fn multi_get_flat_accounts_typed(
        &self,
        _hashed_addresses: &[[u8; 32]],
    ) -> Option<Vec<Result<Option<ethrex_common::types::AccountState>, StoreError>>> {
        None
    }

    /// Native zero-RLP batched storage lookup by pre-hashed `(account, slot)` pairs.
    fn multi_get_flat_storage_typed(
        &self,
        _pairs: &[([u8; 32], [u8; 32])],
    ) -> Option<Vec<Result<Option<ethrex_common::U256>, StoreError>>> {
        None
    }

    /// Returns `true` iff this read view serves raw contract bytecode natively (e.g. `CodeSlab`).
    fn supports_raw_code_typed(&self) -> bool {
        false
    }

    /// Optional native raw-bytecode lookup bypassing RLP/jumpdest decoding (e.g. `ethrexdb::CodeSlab`).
    fn get_raw_code_typed(
        &self,
        _code_hash: &[u8; 32],
    ) -> Option<Result<Option<bytes::Bytes>, StoreError>> {
        None
    }

    /// Optional batched native raw-bytecode lookup (e.g. offset-sorted `ethrexdb::CodeSlab::get_batch`).
    fn get_raw_codes_batch_typed(
        &self,
        _code_hashes: &[[u8; 32]],
    ) -> Option<Vec<Result<Option<bytes::Bytes>, StoreError>>> {
        None
    }

    /// The proof of the account whose hashed address is `account_hash` and of the slots whose
    /// hashed keys are `slot_hashes` against the inline-Merkle state `state_root`, as
    /// [`StorageBackend::get_inline_merkle_v2_hashed_proof`] gives it, from this view's
    /// snapshot without opening that state again. `Ok(None)` when the view reads no
    /// inline-Merkle state or reads another root than `state_root`.
    fn inline_merkle_v2_hashed_proof(
        &self,
        _state_root: ethrex_common::H256,
        _account_hash: ethrex_common::H256,
        _slot_hashes: &[ethrex_common::H256],
    ) -> Result<Option<InlineMerkleV2Proof>, StoreError> {
        Ok(None)
    }

    /// Returns the state root pinned by this read view when known natively by the backend
    /// (e.g. inline-Merkle `ethrexdb` snapshots that do not store legacy `ACCOUNT_TRIE_NODES`).
    fn state_root(&self) -> Option<ethrex_common::H256> {
        None
    }

    /// Returns the mounted immutable chain-history generation visible to this read view, if any.
    fn mounted_history(&self) -> Option<Arc<dyn crate::history_router::MountedHistory>> {
        None
    }

    /// Visits every live `(hashed_address, AccountState)` whose 64-nibble account hash starts
    /// with `prefix_nibbles` (each byte `0..=15`) in strictly ascending order at this pinned
    /// snapshot. Returns `Ok(true)` when supported natively by the backend, `Ok(false)` otherwise.
    fn visit_flat_accounts_prefix(
        &self,
        _prefix_nibbles: &[u8],
        _visitor: &mut dyn FnMut(
            ethrex_common::H256,
            ethrex_common::types::AccountState,
        ) -> Result<(), StoreError>,
    ) -> Result<bool, StoreError> {
        Ok(false)
    }

    /// Visits every live `(hashed_slot, U256)` of `hashed_address` whose 64-nibble slot hash
    /// starts with `prefix_nibbles` (each byte `0..=15`) in strictly ascending order at this
    /// pinned snapshot (generation-isolated against prior wiped incarnations). Returns `Ok(true)`
    /// when supported natively by the backend, `Ok(false)` otherwise.
    fn visit_flat_storage_prefix(
        &self,
        _hashed_address: ethrex_common::H256,
        _prefix_nibbles: &[u8],
        _visitor: &mut dyn FnMut(
            ethrex_common::H256,
            ethrex_common::U256,
        ) -> Result<(), StoreError>,
    ) -> Result<bool, StoreError> {
        Ok(false)
    }

    /// Returns `true` when this read view is pinned to a historical snapshot rather than live
    /// storage; callers must bypass mutable live-head chunk caches for pinned views.
    fn is_pinned_snapshot(&self) -> bool {
        false
    }

    /// Extracts the 16 depth-1 state `NativeSubtreeSummary` anchors (`0x0..=0xf`) from an
    /// inline-Merkle v2/v6 snapshot in O(1) without scanning depth-3 buckets. Returns `Ok(None)`
    /// on legacy backends.
    fn extract_v6_state_level1_anchors(
        &self,
    ) -> Result<Option<[NativeSubtreeSummary; 16]>, StoreError> {
        Ok(None)
    }

    /// Extracts all 4,096 depth-3 state `NativeSubtreeSummary` anchors (`0x000..=0xfff`) from an
    /// inline-Merkle v2/v6 snapshot. Returns `Ok(None)` on legacy backends.
    fn extract_v6_state_level3_anchors(
        &self,
    ) -> Result<Option<Vec<NativeSubtreeSummary>>, StoreError> {
        Ok(None)
    }

    /// Extracts an adaptive deeper state `NativeSubtreeSummary` anchor at `prefix_nibbles`
    /// (`len >= 3`), routing to co-located `physical_root` vs `merkle_root`.
    fn extract_v6_state_anchor_routed(
        &self,
        _prefix_nibbles: &[u8],
        _colocated: bool,
    ) -> Result<Option<NativeSubtreeSummary>, StoreError> {
        Ok(None)
    }

    /// Extracts the root storage `NativeSubtreeSummary` anchor for `hashed_address` at its active
    /// generation.
    fn extract_v6_storage_root_anchor(
        &self,
        _hashed_address: ethrex_common::H256,
    ) -> Result<Option<NativeSubtreeSummary>, StoreError> {
        Ok(None)
    }

    /// Extracts an adaptive deeper storage `NativeSubtreeSummary` anchor for `hashed_address` at
    /// `prefix_nibbles`.
    fn extract_v6_storage_anchor_routed(
        &self,
        _hashed_address: ethrex_common::H256,
        _prefix_nibbles: &[u8],
        _colocated: bool,
    ) -> Result<Option<NativeSubtreeSummary>, StoreError> {
        Ok(None)
    }

    /// Sequentially visits all verified `(code_hash, raw_bytecode)` entries held in an
    /// out-of-band bytecode slab (such as EthrexDB's `CodeSlab`). Returns `Ok(true)` if a slab
    /// was scanned or `Ok(false)` if no bytecode slab is attached.
    fn visit_code_slab_codes(&self, _visitor: CodeVisitor<'_>) -> Result<bool, StoreError> {
        Ok(false)
    }

    /// Returns `true` iff this read view supports the Ira Shared Physical Read Arena.
    fn supports_ira_read_arena(&self) -> bool {
        false
    }

    /// Returns `true` iff adaptive admission recommends activating the Ira Shared Read Arena
    /// for pre-BAL speculative block warming (false on warm DRAM caches to ensure zero overhead).
    fn ira_arena_recommended(&self) -> bool {
        false
    }

    /// Prepares the primary immutable wave of the Ira Shared Read Arena (via
    /// `EthrexStateView::prepare_reads`) for the given pre-hashed accounts and storage slots.
    fn prepare_ira_primary(
        &self,
        _hashed_accounts: &[[u8; 32]],
        _hashed_slots: &[([u8; 32], [u8; 32])],
        _cancel: &std::sync::atomic::AtomicBool,
    ) -> Result<bool, StoreError> {
        Ok(false)
    }

    /// Prepares the primary immutable wave of the Ira Shared Read Arena directly from an
    /// EIP-7928 `BlockAccessList`.
    fn prepare_ira_from_bal(
        &self,
        _bal: &ethrex_common::types::block_access_list::BlockAccessList,
        _cancel: &std::sync::atomic::AtomicBool,
    ) -> Result<bool, StoreError> {
        Ok(false)
    }

    /// Coalesced mixed account + storage batch lookup through the Ira Shared Read Arena
    /// (`multi_get_mixed_direct_with_stats`). Returns `None` if unsupported or cancelled.
    #[allow(clippy::type_complexity)]
    fn multi_get_flat_mixed_typed(
        &self,
        _hashed_addresses: &[[u8; 32]],
        _storage_pairs: &[([u8; 32], [u8; 32])],
        _cancel: Option<&std::sync::atomic::AtomicBool>,
    ) -> Option<
        Result<
            (
                Vec<Option<ethrex_common::types::AccountState>>,
                Vec<Option<ethrex_common::U256>>,
            ),
            StoreError,
        >,
    > {
        None
    }

    /// Cancels in-flight Ira Read Arena preparation and releases prepared pins immediately.
    fn cancel_ira_arena(&self) {}

    /// Returns `true` iff this read view's Ira Read Arena has been terminally cancelled.
    fn is_ira_arena_cancelled(&self) -> bool {
        false
    }

    /// Batched lookup delivering callback-scoped slices: invokes `f(idx, res)` exactly once
    /// for every index in `0..keys.len()`, borrowing each present value for the duration of
    /// the callback.
    ///
    /// Backends that support pinned slices (e.g. RocksDB inline and point-read routes) avoid
    /// copying hit values into a `Vec<u8>` as an optimization; the default implementation and
    /// RocksDB's pooled `rocksdb-io-uring` route copy values before invoking `f` on the caller
    /// thread.
    ///
    /// Callback invocation order across indices is unspecified (for example, on unsorted or
    /// duplicate inputs, RocksDB's inline and point-read routes deliver callbacks in sorted-key
    /// order passing each key's original input index `idx`, whereas its pooled
    /// `rocksdb-io-uring` route scatters results back into input order before invoking `f`).
    ///
    /// Implementations MUST deliver one callback per input index (no omissions or duplicates);
    /// callers treat missing or duplicate indices as a backend error.
    fn multi_get_pinned_with(
        &self,
        table: &'static str,
        keys: &[&[u8]],
        f: &mut dyn FnMut(usize, PinnedSliceResult<'_>),
    ) {
        for (idx, res) in self.multi_get(table, keys).into_iter().enumerate() {
            match res {
                Ok(Some(v)) => f(idx, Ok(Some(v.as_slice()))),
                Ok(None) => f(idx, Ok(None)),
                Err(e) => f(idx, Err(e)),
            }
        }
    }

    /// Warming-only batched read: populates backend caches and returns
    /// `(hits, attempted, completed)` without copying every value into a `Vec<u8>`. Polls
    /// `should_stop` between point reads when supported by the backend; `attempted` (and
    /// optional live `attempted_counter`) reflects the exact number of keys actually issued to
    /// the backend, and `completed` is `true` iff every lookup completed without a backend error
    /// or early stop.
    fn warm_multi_get_until(
        &self,
        table: &'static str,
        keys: &[&[u8]],
        should_stop: &(dyn Fn() -> bool + Sync),
        attempted_counter: Option<&std::sync::atomic::AtomicUsize>,
    ) -> (usize, usize, bool) {
        let mut hits = 0usize;
        let mut attempted = 0usize;
        let mut all_ok = true;
        for key in keys {
            if should_stop() {
                return (hits, attempted, false);
            }
            attempted += 1;
            if let Some(c) = attempted_counter {
                c.fetch_add(1, std::sync::atomic::Ordering::Release);
            }
            match self.get(table, key) {
                Ok(Some(_)) => hits += 1,
                Ok(None) => {}
                Err(_) => all_ok = false,
            }
        }
        (hits, attempted, all_ok && !should_stop())
    }

    /// Warming-only batched read: populates backend caches and returns `(hits, all_ok)` without
    /// copying every value into a `Vec<u8>`. `all_ok` is `true` iff every lookup completed without
    /// a backend error (distinguishing absent keys from failed reads).
    fn warm_multi_get_checked(&self, table: &'static str, keys: &[&[u8]]) -> (usize, bool) {
        let (hits, _, ok) = self.warm_multi_get_until(table, keys, &|| false, None);
        (hits, ok)
    }

    /// Warming-only batched read: populates backend caches and returns the number of keys found
    /// without copying every value into a `Vec<u8>`.
    fn warm_multi_get(&self, table: &'static str, keys: &[&[u8]]) -> usize {
        self.warm_multi_get_checked(table, keys).0
    }

    /// Speculative, non-blocking, cancellable batched read on the background lane (never enters
    /// foreground read queues). Optionally fills backend block caches when `fill_cache == true`
    /// and rejects values larger than `max_value_bytes` before copying into heap memory.
    fn speculative_multi_get_until(
        &self,
        table: &'static str,
        keys: &[&[u8]],
        fill_cache: bool,
        max_value_bytes: Option<usize>,
        should_stop: &(dyn Fn() -> bool + Sync),
    ) -> SpeculativeBatchResult {
        if should_stop() {
            return SpeculativeBatchResult::Cancelled;
        }
        let mut out = Vec::with_capacity(keys.len());
        for &key in keys {
            if should_stop() {
                return SpeculativeBatchResult::Cancelled;
            }
            let mut val: Option<Result<Vec<u8>, StoreError>> = None;
            let res = if fill_cache {
                self.get_pinned_with(table, key, &mut |bytes| {
                    if max_value_bytes.is_some_and(|max| bytes.len() > max) {
                        val = Some(Err(StoreError::Custom(format!(
                            "speculative read value exceeds max size ({} bytes)",
                            bytes.len()
                        ))));
                    } else {
                        val = Some(Ok(bytes.to_vec()));
                    }
                })
            } else {
                self.get_pinned_no_cache_with(table, key, &mut |bytes| {
                    if max_value_bytes.is_some_and(|max| bytes.len() > max) {
                        val = Some(Err(StoreError::Custom(format!(
                            "speculative read value exceeds max size ({} bytes)",
                            bytes.len()
                        ))));
                    } else {
                        val = Some(Ok(bytes.to_vec()));
                    }
                })
            };
            match res {
                Ok(true) => match val {
                    Some(Ok(v)) => out.push(Ok(Some(v))),
                    Some(Err(e)) => out.push(Err(e)),
                    None => out.push(Ok(None)),
                },
                Ok(false) => out.push(Ok(None)),
                Err(e) => out.push(Err(e)),
            }
        }
        if should_stop() {
            return SpeculativeBatchResult::Cancelled;
        }
        SpeculativeBatchResult::Completed(out)
    }

    /// Retrieves multiple values by key from the specified table.
    /// Returns results in the same order as the input keys.
    /// Backends that support batched reads (e.g. RocksDB `multi_get_cf`)
    /// should override this for better throughput. Callers should not
    /// assume `multi_get` is asymptotically faster than `get`; on backends
    /// without a batched read primitive (e.g. the in-memory backend) the
    /// default impl below is equivalent to N independent `get` calls.
    fn multi_get(
        &self,
        table: &'static str,
        keys: &[&[u8]],
    ) -> Vec<Result<Option<Vec<u8>>, StoreError>> {
        keys.iter().map(|k| self.get(table, k)).collect()
    }

    /// Returns the key-value pairs of `table` from the first key not less than `prefix`
    /// onward, in key order. The iterator does not stop where keys stop starting with
    /// `prefix`: the RocksDB backend configures no prefix extractor, so this is a plain
    /// seek. Callers stop once keys leave the range they want, and may seek into the
    /// middle of a prefix.
    fn prefix_iterator(
        &self,
        table: &'static str,
        prefix: &[u8],
    ) -> Result<Box<dyn Iterator<Item = PrefixResult> + '_>, StoreError>;

    /// Returns the key-value pairs of `table` in `[start, end)` (or from `start` onward
    /// when `end` is `None`), in key order, for a scan that reads each of them once.
    /// Backends that cache what they read leave these blocks out of their cache and read
    /// the files ahead.
    fn range_scan_iterator(
        &self,
        table: &'static str,
        start: &[u8],
        end: Option<&[u8]>,
    ) -> Result<Box<dyn Iterator<Item = PrefixResult> + '_>, StoreError> {
        let end = end.map(<[u8]>::to_vec);
        Ok(Box::new(self.prefix_iterator(table, start)?.take_while(
            move |entry| match (entry, &end) {
                (Ok((key, _)), Some(end)) => key.as_ref() < end.as_slice(),
                _ => true,
            },
        )))
    }

    /// Returns the lowest key in `table` by lexicographic order, or `None` if the table is
    /// empty. Backends that support forward iteration (e.g. RocksDB `IteratorMode::Start`)
    /// should implement this in O(1).
    fn first_key(&self, table: &'static str) -> Result<Option<Vec<u8>>, StoreError>;

    /// Returns the highest key in `table` by lexicographic order, or `None` if the table is
    /// empty. Backends that support reverse iteration (e.g. RocksDB `IteratorMode::End`) should
    /// implement this in O(1).
    fn last_key(&self, table: &'static str) -> Result<Option<Vec<u8>>, StoreError>;
}

/// Write transaction interface.
///
/// Note that this does not provide read access, since we don't currently use that functionality.
///
/// Changes are not persisted until [`commit()`](StorageWriteBatch::commit) is called.
pub trait StorageWriteBatch: Send {
    /// Stores a key-value pair in the specified table.
    fn put(&mut self, table: &'static str, key: &[u8], value: &[u8]) -> Result<(), StoreError> {
        self.put_batch(table, vec![(key.to_vec(), value.to_vec())])
    }

    /// Stores multiple key-value pairs in the specified table within the transaction.
    fn put_batch(
        &mut self,
        table: &'static str,
        batch: Vec<(Vec<u8>, Vec<u8>)>,
    ) -> Result<(), StoreError>;

    /// Removes a key-value pair from the specified table.
    fn delete(&mut self, table: &'static str, key: &[u8]) -> Result<(), StoreError>;

    /// Stages every entry of `entries` in `table`, in order: a put of the value, or a delete
    /// for `None`. Backends that look a table up per write override it to look it up once.
    fn write_slice_batch(
        &mut self,
        table: &'static str,
        entries: &[(&[u8], Option<&[u8]>)],
    ) -> Result<(), StoreError> {
        for (key, value) in entries {
            match value {
                Some(value) => self.put(table, key, value)?,
                None => self.delete(table, key)?,
            }
        }
        Ok(())
    }

    /// Removes every key in `[start, end)` from the specified table.
    ///
    /// Half-open range; `end` is exclusive. Equivalent to enumerating each key
    /// in the range and calling [`delete`], but backends with native range-delete
    /// support (e.g. RocksDB's `delete_range_cf`) can implement it more efficiently.
    ///
    /// Lexicographic byte order is used for the range bounds — callers using
    /// numeric keys must encode them in a representation whose lex order matches
    /// numeric order (e.g. `u64::to_be_bytes()`).
    fn delete_range(
        &mut self,
        table: &'static str,
        start: &[u8],
        end: &[u8],
    ) -> Result<(), StoreError>;

    /// Appends a merge operand for the given key in the specified table.
    ///
    /// The actual combine step is deferred — backends with a registered merge
    /// operator (RocksDB) apply it at read or compaction time; backends without
    /// (InMemory) dispatch by table and resolve the operand when the batch commits.
    ///
    /// Currently used for `TRANSACTION_LOCATIONS`. Calling on a table without
    /// a registered merge function is an error.
    fn merge(&mut self, table: &'static str, key: &[u8], operand: &[u8]) -> Result<(), StoreError>;

    /// Hints that about `bytes` of writes are about to be staged, so a backend can size its
    /// batch for them at once. Only a hint: backends may ignore it, and staging more or less
    /// is fine.
    fn reserve_bytes(&mut self, _bytes: usize) {}

    /// Commits all changes made in this transaction.
    fn commit(&mut self) -> Result<(), StoreError>;
}

/// Locked snapshot interface for batch read operations.
/// Provides read-only access to a specific table with a persistent snapshot.
/// This is optimized for scenarios where many reads are performed on the same
/// table, such as trie traversal operations.
/// This is currently only used in snapsync stage.
// TODO: Check if we can remove this trait and use [`StorageReadView`] instead.
pub trait StorageLockedView: Send + Sync {
    /// Retrieves a value by key from the locked table.
    fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>, StoreError>;
}
