//! Fail-closed read-only [`StorageBackend`] wrapper.
//!
//! Guarantees at the backend trait boundary that no write, flush, checkpoint, compaction,
//! rollback, bulk-load, or sidecar-persistence API can ever mutate an underlying datadir opened
//! via [`crate::Store::open_read_only`].

use std::{any::Any, path::Path, sync::Arc};

use crate::api::{
    BulkAccountIter, FlatStateSlotOpener, InlineMerkleV2PreviewBranch, InlineMerkleV2Proof,
    InlineMerkleV2ProofReader, InlineMerkleV2Session, PinnedSliceResult, PrefixResult,
    PreviewChainBlock, SaveHotPagesOutcome, ShardedBulkLoadSession, ShardedFlatStateSource,
    SpeculativeBatchResult, SstFilterProbe, StagedInlineMerkleV2Pivot, StorageBackend,
    StorageLockedView, StorageReadView, StorageStats, StorageWriteBatch, V2BranchGuard,
    V2CommitOutput, V2PreviewBlockRoots,
};
use crate::error::StoreError;

type LockGuard = Arc<dyn Any + Send + Sync>;

/// Read-only view wrapper that retains the backend's shared datadir lock guard until the view
/// itself is dropped (even if the originating [`crate::Store`] has already been dropped).
///
/// Field declaration order is significant: `inner` is declared BEFORE `_datadir_lock` so the
/// underlying database snapshot/view drops before the shared OS lock is released.
struct ReadOnlyReadView {
    inner: Arc<dyn StorageReadView>,
    _datadir_lock: Option<LockGuard>,
}

impl StorageReadView for ReadOnlyReadView {
    fn get(&self, table: &'static str, key: &[u8]) -> Result<Option<Vec<u8>>, StoreError> {
        self.inner.get(table, key)
    }

    fn get_pinned_with(
        &self,
        table: &'static str,
        key: &[u8],
        f: &mut dyn FnMut(&[u8]),
    ) -> Result<bool, StoreError> {
        self.inner.get_pinned_with(table, key, f)
    }

    fn get_pinned_no_cache_with(
        &self,
        table: &'static str,
        key: &[u8],
        f: &mut dyn FnMut(&[u8]),
    ) -> Result<bool, StoreError> {
        self.inner.get_pinned_no_cache_with(table, key, f)
    }

    fn supports_typed_flat_reads(&self) -> bool {
        self.inner.supports_typed_flat_reads()
    }

    fn is_inline_merkle_v2(&self) -> bool {
        self.inner.is_inline_merkle_v2()
    }

    fn get_flat_account_typed(
        &self,
        hashed_address: &[u8; 32],
    ) -> Option<Result<Option<ethrex_common::types::AccountState>, StoreError>> {
        self.inner.get_flat_account_typed(hashed_address)
    }

    fn get_flat_storage_typed(
        &self,
        hashed_address: &[u8; 32],
        hashed_slot: &[u8; 32],
    ) -> Option<Result<Option<ethrex_common::U256>, StoreError>> {
        self.inner
            .get_flat_storage_typed(hashed_address, hashed_slot)
    }

    fn multi_get_flat_accounts_typed(
        &self,
        hashed_addresses: &[[u8; 32]],
    ) -> Option<Vec<Result<Option<ethrex_common::types::AccountState>, StoreError>>> {
        self.inner.multi_get_flat_accounts_typed(hashed_addresses)
    }

    fn multi_get_flat_storage_typed(
        &self,
        pairs: &[([u8; 32], [u8; 32])],
    ) -> Option<Vec<Result<Option<ethrex_common::U256>, StoreError>>> {
        self.inner.multi_get_flat_storage_typed(pairs)
    }

    fn supports_raw_code_typed(&self) -> bool {
        self.inner.supports_raw_code_typed()
    }

    fn get_raw_code_typed(
        &self,
        code_hash: &[u8; 32],
    ) -> Option<Result<Option<bytes::Bytes>, StoreError>> {
        self.inner.get_raw_code_typed(code_hash)
    }

    fn get_raw_codes_batch_typed(
        &self,
        code_hashes: &[[u8; 32]],
    ) -> Option<Vec<Result<Option<bytes::Bytes>, StoreError>>> {
        self.inner.get_raw_codes_batch_typed(code_hashes)
    }

    fn inline_merkle_v2_hashed_proof(
        &self,
        state_root: ethrex_common::H256,
        account_hash: ethrex_common::H256,
        slot_hashes: &[ethrex_common::H256],
    ) -> Result<Option<InlineMerkleV2Proof>, StoreError> {
        self.inner
            .inline_merkle_v2_hashed_proof(state_root, account_hash, slot_hashes)
    }

    fn supports_ira_read_arena(&self) -> bool {
        self.inner.supports_ira_read_arena()
    }

    fn ira_arena_recommended(&self) -> bool {
        self.inner.ira_arena_recommended()
    }

    fn prepare_ira_primary(
        &self,
        hashed_accounts: &[[u8; 32]],
        hashed_slots: &[([u8; 32], [u8; 32])],
        cancel: &std::sync::atomic::AtomicBool,
    ) -> Result<bool, StoreError> {
        self.inner
            .prepare_ira_primary(hashed_accounts, hashed_slots, cancel)
    }

    fn prepare_ira_from_bal(
        &self,
        bal: &ethrex_common::types::block_access_list::BlockAccessList,
        cancel: &std::sync::atomic::AtomicBool,
    ) -> Result<bool, StoreError> {
        self.inner.prepare_ira_from_bal(bal, cancel)
    }

    #[allow(clippy::type_complexity)]
    fn multi_get_flat_mixed_typed(
        &self,
        hashed_addresses: &[[u8; 32]],
        storage_pairs: &[([u8; 32], [u8; 32])],
        cancel: Option<&std::sync::atomic::AtomicBool>,
    ) -> Option<
        Result<
            (
                Vec<Option<ethrex_common::types::AccountState>>,
                Vec<Option<ethrex_common::U256>>,
            ),
            StoreError,
        >,
    > {
        self.inner
            .multi_get_flat_mixed_typed(hashed_addresses, storage_pairs, cancel)
    }

    fn cancel_ira_arena(&self) {
        self.inner.cancel_ira_arena();
    }

    fn is_ira_arena_cancelled(&self) -> bool {
        self.inner.is_ira_arena_cancelled()
    }

    fn multi_get_pinned_with(
        &self,
        table: &'static str,
        keys: &[&[u8]],
        f: &mut dyn FnMut(usize, PinnedSliceResult<'_>),
    ) {
        self.inner.multi_get_pinned_with(table, keys, f);
    }

    fn warm_multi_get_until(
        &self,
        table: &'static str,
        keys: &[&[u8]],
        should_stop: &(dyn Fn() -> bool + Sync),
        attempted_counter: Option<&std::sync::atomic::AtomicUsize>,
    ) -> (usize, usize, bool) {
        self.inner
            .warm_multi_get_until(table, keys, should_stop, attempted_counter)
    }

    fn warm_multi_get_checked(&self, table: &'static str, keys: &[&[u8]]) -> (usize, bool) {
        self.inner.warm_multi_get_checked(table, keys)
    }

    fn warm_multi_get(&self, table: &'static str, keys: &[&[u8]]) -> usize {
        self.inner.warm_multi_get(table, keys)
    }

    fn speculative_multi_get_until(
        &self,
        table: &'static str,
        keys: &[&[u8]],
        fill_cache: bool,
        max_value_bytes: Option<usize>,
        should_stop: &(dyn Fn() -> bool + Sync),
    ) -> SpeculativeBatchResult {
        self.inner.speculative_multi_get_until(
            table,
            keys,
            fill_cache,
            max_value_bytes,
            should_stop,
        )
    }

    fn multi_get(
        &self,
        table: &'static str,
        keys: &[&[u8]],
    ) -> Vec<Result<Option<Vec<u8>>, StoreError>> {
        self.inner.multi_get(table, keys)
    }

    fn prefix_iterator(
        &self,
        table: &'static str,
        prefix: &[u8],
    ) -> Result<Box<dyn Iterator<Item = PrefixResult> + '_>, StoreError> {
        self.inner.prefix_iterator(table, prefix)
    }

    fn first_key(&self, table: &'static str) -> Result<Option<Vec<u8>>, StoreError> {
        self.inner.first_key(table)
    }

    fn last_key(&self, table: &'static str) -> Result<Option<Vec<u8>>, StoreError> {
        self.inner.last_key(table)
    }
}

/// Locked read-only view wrapper that retains the backend's shared datadir lock guard until
/// dropped. Field declaration order ensures `inner` drops before `_datadir_lock`.
struct ReadOnlyLockedView {
    inner: Box<dyn StorageLockedView + 'static>,
    _datadir_lock: Option<LockGuard>,
}

impl StorageLockedView for ReadOnlyLockedView {
    fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>, StoreError> {
        self.inner.get(key)
    }
}

/// Proof reader wrapper that retains the backend's shared datadir lock guard until dropped,
/// as a read view does. Field declaration order ensures `inner`, with the state it pins, drops
/// before `_datadir_lock`.
struct ReadOnlyProofReader {
    inner: Arc<dyn InlineMerkleV2ProofReader>,
    _datadir_lock: Option<LockGuard>,
}

impl InlineMerkleV2ProofReader for ReadOnlyProofReader {
    fn state_root(&self) -> ethrex_common::H256 {
        self.inner.state_root()
    }

    fn prove_hashed(
        &self,
        account_hash: ethrex_common::H256,
        slot_hashes: &[ethrex_common::H256],
    ) -> Result<InlineMerkleV2Proof, StoreError> {
        self.inner.prove_hashed(account_hash, slot_hashes)
    }
}

/// Preview branch wrapper that retains the backend's shared datadir lock guard until dropped.
/// The branch's overlays are private and in memory, so applying blocks to it writes nothing to
/// the datadir. Field declaration order ensures `inner`, with the state it pins, drops before
/// `_datadir_lock`.
struct ReadOnlyPreviewBranch {
    inner: Box<dyn InlineMerkleV2PreviewBranch>,
    _datadir_lock: Option<LockGuard>,
}

impl InlineMerkleV2PreviewBranch for ReadOnlyPreviewBranch {
    fn state_root(&self) -> ethrex_common::H256 {
        self.inner.state_root()
    }

    fn apply_block(
        &mut self,
        updates: &[ethrex_common::types::AccountUpdate],
    ) -> Result<ethrex_common::H256, StoreError> {
        self.inner.apply_block(updates)
    }

    fn account_storage_root(
        &self,
        address: ethrex_common::Address,
    ) -> Result<Option<ethrex_common::H256>, StoreError> {
        self.inner.account_storage_root(address)
    }

    fn apply_block_with_storage_roots(
        &mut self,
        updates: &[ethrex_common::types::AccountUpdate],
    ) -> Result<V2PreviewBlockRoots, StoreError> {
        self.inner.apply_block_with_storage_roots(updates)
    }

    fn apply_block_chain(
        &mut self,
        parent_hash: ethrex_common::H256,
        blocks: Vec<PreviewChainBlock>,
        block_hash: &mut dyn FnMut(
            usize,
            ethrex_common::H256,
        ) -> Result<ethrex_common::H256, StoreError>,
    ) -> Result<Vec<V2PreviewBlockRoots>, StoreError> {
        self.inner
            .apply_block_chain(parent_hash, blocks, block_hash)
    }

    fn estimated_overlay_bytes(&self) -> usize {
        self.inner.estimated_overlay_bytes()
    }

    fn ensure_rows_fit(&self, accounts: usize, slots: usize) -> Result<(), StoreError> {
        self.inner.ensure_rows_fit(accounts, slots)
    }
}

/// Restricted, lock-retaining read-only handle to an [`ethrexdb::Database`].
///
/// Encapsulates the underlying `Arc<ethrexdb::Database>` privately so callers can only invoke
/// pure read / in-memory `StateBranch` APIs (compile-time prevention of sidecar-writing APIs such
/// as `save_hot_page_hints` or `snapshot_to_file`), while retaining the shared datadir lock guard
/// until every handle and [`ReadOnlyStateBranch`] derived from it has dropped.
///
/// Field declaration order is significant: `db` is declared BEFORE `_datadir_lock` so the
/// database drops before `.ethrex_datadir.lock` (`LOCK_SH`) is released.
#[cfg(feature = "ethrexdb")]
#[derive(Clone)]
pub struct ReadOnlyEthrexDb {
    db: Arc<ethrexdb::Database>,
    _datadir_lock: Option<LockGuard>,
}

#[cfg(feature = "ethrexdb")]
impl ReadOnlyEthrexDb {
    pub(crate) fn new(db: Arc<ethrexdb::Database>) -> Option<Self> {
        db.is_read_only().then_some(Self {
            db,
            _datadir_lock: None,
        })
    }

    pub(crate) fn with_lock_guard(mut self, datadir_lock: Option<LockGuard>) -> Self {
        self._datadir_lock = datadir_lock;
        self
    }

    /// Always returns `true` for handles constructed by [`Self::new`].
    pub fn is_read_only(&self) -> bool {
        self.db.is_read_only()
    }

    /// Returns the durable head [`ethrexdb::BlockId`] of the mounted read-only database.
    pub fn head_block(&self) -> ethrexdb::BlockId {
        self.db.head_block()
    }

    /// Opens an immutable, private in-memory copy-on-write [`ReadOnlyStateBranch`] that retains
    /// the shared datadir lock guard for its entire lifetime.
    pub fn begin_branch(
        &self,
        at: ethrexdb::At,
        limits: ethrexdb::BranchLimits,
    ) -> Result<ReadOnlyStateBranch, ethrexdb::DbError> {
        let branch = self.db.begin_branch(at, limits)?;
        Ok(ReadOnlyStateBranch {
            branch,
            _datadir_lock: self._datadir_lock.clone(),
        })
    }
}

/// Lock-retaining wrapper around [`ethrexdb::StateBranch`].
///
/// Encapsulates the underlying [`ethrexdb::StateBranch`] privately (without `Deref` or raw
/// snapshot access) so callers cannot extract a cloneable raw `StateBranch` or `ReadSnapshot`
/// that outlives `.ethrex_datadir.lock` (`LOCK_SH`).
///
/// Field declaration order is significant: `branch` is declared BEFORE `_datadir_lock` so the
/// branch's internal `Arc<ethrexdb::Database>` drops before `.ethrex_datadir.lock` (`LOCK_SH`)
/// is released.
#[cfg(feature = "ethrexdb")]
pub struct ReadOnlyStateBranch {
    branch: ethrexdb::StateBranch,
    _datadir_lock: Option<LockGuard>,
}

#[cfg(feature = "ethrexdb")]
impl ReadOnlyStateBranch {
    /// Returns the [`ethrexdb::BlockId`] pinned by this branch.
    pub fn block(&self) -> ethrexdb::BlockId {
        self.branch.block()
    }

    /// Returns the inline Merkle state root of this branch.
    pub fn state_root(&self) -> ethrexdb::H256 {
        self.branch.state_root()
    }

    /// Generates an EIP-1186 Format v6 account and storage proof from this branch without
    /// exposing a cloneable raw snapshot handle.
    pub fn get_proof_v6(
        &self,
        account: ethrexdb::AccountHash,
        slots: &[ethrexdb::SlotHash],
    ) -> Result<ethrexdb::AccountProofV2, ethrexdb::DbError> {
        self.branch.snapshot().get_proof_v6(account, slots)
    }

    /// Forks this immutable branch in O(1) while propagating the shared datadir lock guard.
    pub fn fork(&self) -> Self {
        Self {
            branch: self.branch.fork(),
            _datadir_lock: self._datadir_lock.clone(),
        }
    }

    /// Applies `update` to produce a private child branch while propagating the shared datadir
    /// lock guard. Never mutates `self` or disk.
    pub fn apply(&self, update: &ethrexdb::FlatBlockUpdate) -> Result<Self, ethrexdb::BranchError> {
        let next = self.branch.apply(update)?;
        Ok(Self {
            branch: next,
            _datadir_lock: self._datadir_lock.clone(),
        })
    }
}

/// Fail-closed read-only wrapper around any [`StorageBackend`].
///
/// Every pure read, snapshot, proof, verification, stats, and RAM-only cache warmup method
/// delegates to the inner backend. Every mutating, flushing, checkpointing, rolling-back,
/// compacting, or sidecar-writing method fails closed with [`StoreError`].
///
/// Field declaration order is significant: `inner` is declared BEFORE `_datadir_lock` so the
/// underlying database closes all file descriptors before any held datadir lock guard is dropped.
#[derive(Debug)]
pub struct ReadOnlyBackend {
    inner: Arc<dyn StorageBackend>,
    _datadir_lock: Option<LockGuard>,
}

impl ReadOnlyBackend {
    /// Wraps `inner` in a fail-closed read-only guard.
    pub fn new(inner: Arc<dyn StorageBackend>) -> Self {
        Self {
            inner,
            _datadir_lock: None,
        }
    }

    /// Wraps `inner` in a fail-closed read-only guard while tying `datadir_lock`'s lifetime to this
    /// backend and every [`StorageReadView`] / [`StorageLockedView`] created from it.
    #[cfg(any(test, feature = "ethrexdb"))]
    pub(crate) fn with_lock_guard(inner: Arc<dyn StorageBackend>, datadir_lock: LockGuard) -> Self {
        Self {
            inner,
            _datadir_lock: Some(datadir_lock),
        }
    }

    fn wrap_read_view(&self, view: Arc<dyn StorageReadView>) -> Arc<dyn StorageReadView> {
        if let Some(lock) = &self._datadir_lock {
            Arc::new(ReadOnlyReadView {
                inner: view,
                _datadir_lock: Some(Arc::clone(lock)),
            })
        } else {
            view
        }
    }

    fn reject(op: &str) -> StoreError {
        StoreError::Custom(format!("cannot {op}: store opened read-only"))
    }
}

impl StorageBackend for ReadOnlyBackend {
    fn clear_table(&self, _table: &'static str) -> Result<(), StoreError> {
        Err(Self::reject("clear_table"))
    }

    fn begin_read(&self) -> Result<Arc<dyn StorageReadView>, StoreError> {
        Ok(self.wrap_read_view(self.inner.begin_read()?))
    }

    fn begin_history_read(&self) -> Result<Arc<dyn StorageReadView>, StoreError> {
        Ok(self.wrap_read_view(self.inner.begin_history_read()?))
    }

    fn has_read_cache(&self) -> bool {
        self.inner.has_read_cache()
    }

    fn get_pinned_with(
        &self,
        table: &'static str,
        key: &[u8],
        f: &mut dyn FnMut(&[u8]),
    ) -> Result<bool, StoreError> {
        self.inner.get_pinned_with(table, key, f)
    }

    fn get_pinned_no_cache_with(
        &self,
        table: &'static str,
        key: &[u8],
        f: &mut dyn FnMut(&[u8]),
    ) -> Result<bool, StoreError> {
        self.inner.get_pinned_no_cache_with(table, key, f)
    }

    fn get_flat_account_typed(
        &self,
        hashed_address: &[u8; 32],
    ) -> Option<Result<Option<ethrex_common::types::AccountState>, StoreError>> {
        self.inner.get_flat_account_typed(hashed_address)
    }

    fn get_raw_code_typed(
        &self,
        code_hash: &[u8; 32],
    ) -> Option<Result<Option<bytes::Bytes>, StoreError>> {
        self.inner.get_raw_code_typed(code_hash)
    }

    fn contains_raw_code_typed(&self, code_hash: &[u8; 32]) -> Option<bool> {
        self.inner.contains_raw_code_typed(code_hash)
    }

    fn is_inline_merkle_v2(&self) -> bool {
        self.inner.is_inline_merkle_v2()
    }

    fn inline_merkle_v2_has_root(&self, state_root: ethrex_common::H256) -> bool {
        self.inner.inline_merkle_v2_has_root(state_root)
    }

    fn inline_merkle_v2_can_extend_root(&self, _state_root: ethrex_common::H256) -> bool {
        false
    }

    fn inline_merkle_v2_has_block(
        &self,
        block_number: u64,
        block_hash: ethrex_common::H256,
        state_root: ethrex_common::H256,
    ) -> bool {
        self.inner
            .inline_merkle_v2_has_block(block_number, block_hash, state_root)
    }

    fn inline_merkle_v2_can_extend_block(
        &self,
        _block_number: u64,
        _block_hash: ethrex_common::H256,
        _state_root: ethrex_common::H256,
    ) -> bool {
        false
    }

    fn inline_merkle_v2_rollback_window(&self) -> usize {
        0
    }

    fn inline_merkle_v2_rollback_floor(&self) -> Option<u64> {
        self.inner.inline_merkle_v2_rollback_floor()
    }

    fn inline_merkle_v2_unsealed_depth(&self) -> usize {
        self.inner.inline_merkle_v2_unsealed_depth()
    }

    fn inline_merkle_v2_in_flight_checkpoint_target(&self) -> Option<(u64, ethrex_common::H256)> {
        None
    }

    fn lock_v2_branch_mutation(&self) -> Result<Option<V2BranchGuard<'_>>, StoreError> {
        Err(Self::reject("lock_v2_branch_mutation"))
    }

    fn inline_merkle_v2_head_root(&self) -> Option<ethrex_common::H256> {
        self.inner.inline_merkle_v2_head_root()
    }

    fn inline_merkle_v2_head_block(
        &self,
    ) -> Option<(u64, ethrex_common::H256, ethrex_common::H256)> {
        self.inner.inline_merkle_v2_head_block()
    }

    fn inline_merkle_v2_durable_head_block(
        &self,
    ) -> Option<(u64, ethrex_common::H256, ethrex_common::H256)> {
        self.inner.inline_merkle_v2_durable_head_block()
    }

    fn get_inline_merkle_v2_hashed_proof(
        &self,
        state_root: ethrex_common::H256,
        account_hash: ethrex_common::H256,
        slot_hashes: &[ethrex_common::H256],
    ) -> Result<Option<InlineMerkleV2Proof>, StoreError> {
        self.inner
            .get_inline_merkle_v2_hashed_proof(state_root, account_hash, slot_hashes)
    }

    fn open_inline_merkle_v2_proof_reader(
        &self,
        state_root: ethrex_common::H256,
    ) -> Result<Option<Arc<dyn InlineMerkleV2ProofReader>>, StoreError> {
        let Some(reader) = self.inner.open_inline_merkle_v2_proof_reader(state_root)? else {
            return Ok(None);
        };
        Ok(Some(match &self._datadir_lock {
            Some(lock) => Arc::new(ReadOnlyProofReader {
                inner: reader,
                _datadir_lock: Some(Arc::clone(lock)),
            }),
            None => reader,
        }))
    }

    fn inline_merkle_v2_generation(&self) -> u64 {
        self.inner.inline_merkle_v2_generation()
    }

    fn rollback_inline_merkle_v2_if_head(
        &self,
        _block_number: u64,
        _block_hash: ethrex_common::H256,
        _state_root: ethrex_common::H256,
    ) -> Result<bool, StoreError> {
        Err(Self::reject("rollback_inline_merkle_v2_if_head"))
    }

    fn rollback_inline_merkle_v2_to_block(
        &self,
        _block_number: u64,
        _block_hash: ethrex_common::H256,
        _state_root: ethrex_common::H256,
    ) -> Result<(), StoreError> {
        Err(Self::reject("rollback_inline_merkle_v2_to_block"))
    }

    fn checkpoint_inline_merkle_v2_through(
        &self,
        _block_hash: ethrex_common::H256,
    ) -> Result<(), StoreError> {
        Err(Self::reject("checkpoint_inline_merkle_v2_through"))
    }

    fn flush_code_slab(&self) -> Result<(), StoreError> {
        Err(Self::reject("flush_code_slab"))
    }

    fn bulk_load_inline_merkle_v2(
        &self,
        _block_number: u64,
        _block_hash: ethrex_common::H256,
        _expected_state_root: Option<ethrex_common::H256>,
        _verify_merkle_after_load: bool,
        _accounts: BulkAccountIter<'_>,
        _slot_opener: &dyn FlatStateSlotOpener,
    ) -> Result<ethrex_common::H256, StoreError> {
        Err(Self::reject("bulk_load_inline_merkle_v2"))
    }

    fn bulk_load_inline_merkle_v2_staged_pivot(
        &self,
        _block_number: u64,
        _block_hash: ethrex_common::H256,
        _expected_state_root: Option<ethrex_common::H256>,
        _verify_merkle_after_load: bool,
        _accounts: BulkAccountIter<'_>,
        _slot_opener: &dyn FlatStateSlotOpener,
    ) -> Result<ethrex_common::H256, StoreError> {
        Err(Self::reject("bulk_load_inline_merkle_v2_staged_pivot"))
    }

    fn bulk_load_inline_merkle_v2_sharded_staged_pivot(
        &self,
        _block_number: u64,
        _block_hash: ethrex_common::H256,
        _expected_state_root: Option<ethrex_common::H256>,
        _verify_merkle_after_load: bool,
        _source: &dyn ShardedFlatStateSource,
    ) -> Result<ethrex_common::H256, StoreError> {
        Err(Self::reject(
            "bulk_load_inline_merkle_v2_sharded_staged_pivot",
        ))
    }

    fn stage_inline_merkle_v2_pivot(
        &self,
        _block_number: u64,
        _block_hash: ethrex_common::H256,
        _expected_state_root: Option<ethrex_common::H256>,
        _verify_merkle_after_load: bool,
        _accounts: BulkAccountIter<'_>,
        _slot_opener: &dyn FlatStateSlotOpener,
    ) -> Result<Box<dyn StagedInlineMerkleV2Pivot>, StoreError> {
        Err(Self::reject("stage_inline_merkle_v2_pivot"))
    }

    fn stage_inline_merkle_v2_sharded_pivot(
        &self,
        _block_number: u64,
        _block_hash: ethrex_common::H256,
        _expected_state_root: Option<ethrex_common::H256>,
        _verify_merkle_after_load: bool,
        _source: &dyn ShardedFlatStateSource,
    ) -> Result<Box<dyn StagedInlineMerkleV2Pivot>, StoreError> {
        Err(Self::reject("stage_inline_merkle_v2_sharded_pivot"))
    }

    fn open_inline_merkle_v2_sharded_bulk_session(
        &self,
        _shard_ranges: &[(u8, u8)],
    ) -> Result<Box<dyn ShardedBulkLoadSession>, StoreError> {
        Err(Self::reject("open_inline_merkle_v2_sharded_bulk_session"))
    }

    fn open_durable_sharded_bulk_session(
        &self,
        _shard_ranges: &[(u8, u8)],
        _records: &[Vec<u8>],
    ) -> Result<Option<Box<dyn ShardedBulkLoadSession>>, StoreError> {
        Err(Self::reject("open_durable_sharded_bulk_session"))
    }

    fn reclaim_durable_bulk_space(&self, _records: &[Vec<u8>]) -> Result<(), StoreError> {
        Err(Self::reject("reclaim_durable_bulk_space"))
    }

    fn discard_durable_bulk_session(&self) -> Result<(), StoreError> {
        Err(Self::reject("discard_durable_bulk_session"))
    }

    fn finish_inline_merkle_v2_sharded_bulk_session(
        &self,
        _session: Box<dyn ShardedBulkLoadSession>,
        _block_number: u64,
        _block_hash: ethrex_common::H256,
        _expected_state_root: Option<ethrex_common::H256>,
    ) -> Result<Box<dyn StagedInlineMerkleV2Pivot>, StoreError> {
        Err(Self::reject("finish_inline_merkle_v2_sharded_bulk_session"))
    }

    fn activate_staged_inline_merkle_v2_pivot(
        &self,
        _staged: Box<dyn StagedInlineMerkleV2Pivot>,
        _keep_manifest: bool,
    ) -> Result<ethrex_common::H256, StoreError> {
        Err(Self::reject("activate_staged_inline_merkle_v2_pivot"))
    }

    fn rollback_pending_pivot_installation(&self) -> Result<(), StoreError> {
        Err(Self::reject("rollback_pending_pivot_installation"))
    }

    fn complete_pivot_installation(
        &self,
        _block_number: u64,
        _block_hash: ethrex_common::H256,
        _state_root: ethrex_common::H256,
    ) -> Result<(), StoreError> {
        Err(Self::reject("complete_pivot_installation"))
    }

    fn visit_inline_merkle_v2_accounts(
        &self,
        visitor: &mut dyn FnMut(
            ethrex_common::H256,
            ethrex_common::types::AccountState,
        ) -> Result<(), StoreError>,
    ) -> Result<bool, StoreError> {
        self.inner.visit_inline_merkle_v2_accounts(visitor)
    }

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
        Err(Self::reject("commit_flat_v2_block"))
    }

    fn preview_flat_v2_state_root(
        &self,
        parent_block_number: u64,
        parent_block_hash: ethrex_common::H256,
        parent_state_root: ethrex_common::H256,
        updates: &[ethrex_common::types::AccountUpdate],
    ) -> Result<Option<ethrex_common::H256>, StoreError> {
        self.inner.preview_flat_v2_state_root(
            parent_block_number,
            parent_block_hash,
            parent_state_root,
            updates,
        )
    }

    fn begin_flat_v2_preview_branch(
        &self,
        parent_block_number: u64,
        parent_block_hash: ethrex_common::H256,
        parent_state_root: ethrex_common::H256,
        max_depth: usize,
        max_overlay_bytes: usize,
    ) -> Result<Option<Box<dyn InlineMerkleV2PreviewBranch>>, StoreError> {
        let Some(branch) = self.inner.begin_flat_v2_preview_branch(
            parent_block_number,
            parent_block_hash,
            parent_state_root,
            max_depth,
            max_overlay_bytes,
        )?
        else {
            return Ok(None);
        };
        Ok(Some(match &self._datadir_lock {
            Some(lock) => Box::new(ReadOnlyPreviewBranch {
                inner: branch,
                _datadir_lock: Some(Arc::clone(lock)),
            }),
            None => branch,
        }))
    }

    fn begin_inline_merkle_v2_session(
        &self,
        _parent_block_number: u64,
        _parent_block_hash: ethrex_common::H256,
        _parent_state_root: ethrex_common::H256,
        _block_number: u64,
        _block_hash: ethrex_common::H256,
        _expected_generation: Option<u64>,
    ) -> Result<Box<dyn InlineMerkleV2Session + '_>, StoreError> {
        Err(Self::reject("begin_inline_merkle_v2_session"))
    }

    fn verify_inline_merkle_v2(&self) -> Result<Option<ethrex_common::H256>, StoreError> {
        self.inner.verify_inline_merkle_v2()
    }

    fn prewarm_merkle_working_set(
        &self,
        accounts: &[[u8; 32]],
        slots: &[([u8; 32], [u8; 32])],
        cancel: Option<&std::sync::atomic::AtomicBool>,
    ) -> (u64, bool) {
        self.inner
            .prewarm_merkle_working_set(accounts, slots, cancel)
    }

    fn ira_pin_counts(&self) -> (usize, usize) {
        self.inner.ira_pin_counts()
    }

    fn ira_activity_counts(&self) -> (u64, u64) {
        self.inner.ira_activity_counts()
    }

    fn ira_detailed_activity_counts(&self) -> (u64, u64, u64, u64) {
        self.inner.ira_detailed_activity_counts()
    }

    fn set_ira_arena_override(&self, _enabled: Option<bool>, _recommended: Option<bool>) {}

    fn begin_snapshot_read(&self) -> Result<Arc<dyn StorageReadView>, StoreError> {
        Ok(self.wrap_read_view(self.inner.begin_snapshot_read()?))
    }

    fn begin_snapshot_read_at_state_root(
        &self,
        state_root: ethrex_common::H256,
    ) -> Result<Arc<dyn StorageReadView>, StoreError> {
        Ok(self.wrap_read_view(self.inner.begin_snapshot_read_at_state_root(state_root)?))
    }

    fn begin_write(&self) -> Result<Box<dyn StorageWriteBatch + 'static>, StoreError> {
        Err(Self::reject("begin_write"))
    }

    fn begin_locked(
        &self,
        table_name: &'static str,
    ) -> Result<Box<dyn StorageLockedView + 'static>, StoreError> {
        let view = self.inner.begin_locked(table_name)?;
        if let Some(lock) = &self._datadir_lock {
            Ok(Box::new(ReadOnlyLockedView {
                inner: view,
                _datadir_lock: Some(Arc::clone(lock)),
            }))
        } else {
            Ok(view)
        }
    }

    fn create_checkpoint(&self, _path: &Path) -> Result<(), StoreError> {
        Err(Self::reject("create_checkpoint"))
    }

    fn flush(&self) -> Result<(), StoreError> {
        Err(Self::reject("flush"))
    }

    fn sync_wal(&self) -> Result<(), StoreError> {
        Err(Self::reject("sync_wal"))
    }

    /// Exposes a restricted, lock-retaining [`ReadOnlyEthrexDb`] handle when backed by a read-only
    /// `EthrexDbHybridBackend`, keeping `.ethrex_datadir.lock` (`LOCK_SH`) held until every
    /// returned handle and [`ReadOnlyStateBranch`] drops.
    #[cfg(feature = "ethrexdb")]
    fn read_only_ethrexdb(&self) -> Option<ReadOnlyEthrexDb> {
        self.inner.read_only_ethrexdb().map(|handle| {
            if let Some(lock) = &self._datadir_lock {
                handle.with_lock_guard(Some(Arc::clone(lock)))
            } else {
                handle
            }
        })
    }

    fn flush_cancellable(&self, _cancel: &std::sync::atomic::AtomicBool) -> Result<(), StoreError> {
        Err(Self::reject("flush_cancellable"))
    }

    fn flush_for_shutdown(&self) -> Result<(), StoreError> {
        Err(Self::reject("flush_for_shutdown"))
    }

    fn compact_all_cfs(&self) -> Result<(), StoreError> {
        Err(Self::reject("compact_all_cfs"))
    }

    fn db_stats(&self) -> Option<StorageStats> {
        self.inner.db_stats()
    }

    fn block_cache_usage_and_capacity(&self) -> Option<(u64, u64)> {
        self.inner.block_cache_usage_and_capacity()
    }

    fn hot_sst_filter_probe_keys(
        &self,
        tables: &[&'static str],
        max_keys: usize,
        should_stop: &(dyn Fn() -> bool + Sync),
    ) -> Result<Vec<SstFilterProbe>, StoreError> {
        self.inner
            .hot_sst_filter_probe_keys(tables, max_keys, should_stop)
    }

    fn warm_hot_pages_cancellable(
        &self,
        max_bytes: usize,
        cancel: &std::sync::atomic::AtomicBool,
        on_batch_yield: &mut dyn FnMut() -> bool,
    ) -> Result<Option<(usize, usize, bool)>, StoreError> {
        self.inner
            .warm_hot_pages_cancellable(max_bytes, cancel, on_batch_yield)
    }

    fn save_hot_pages_cancellable(
        &self,
        _cancel: &std::sync::atomic::AtomicBool,
        _on_chunk_yield: &mut dyn FnMut() -> bool,
    ) -> Result<SaveHotPagesOutcome, StoreError> {
        Err(Self::reject("save_hot_pages_cancellable"))
    }

    fn warm_sst_probe_batch_until(
        &self,
        table: &'static str,
        keys: &[&[u8]],
        should_stop: &(dyn Fn() -> bool + Sync),
    ) -> Result<(usize, usize, bool), StoreError> {
        self.inner
            .warm_sst_probe_batch_until(table, keys, should_stop)
    }

    fn backend_instance_token(&self) -> Option<Arc<()>> {
        self.inner.backend_instance_token()
    }

    fn archived_headers_end(&self) -> Result<u64, StoreError> {
        self.inner.archived_headers_end()
    }

    fn archive_headers(
        &self,
        _end: u64,
        _stop: &std::sync::atomic::AtomicBool,
    ) -> Result<usize, StoreError> {
        Err(Self::reject("archive_headers"))
    }

    fn codes_in_history(
        &self,
        stop: &std::sync::atomic::AtomicBool,
    ) -> Result<std::collections::HashSet<ethrex_common::H256>, StoreError> {
        self.inner.codes_in_history(stop)
    }

    fn live_account_codes(
        &self,
    ) -> Result<std::collections::HashSet<ethrex_common::H256>, StoreError> {
        self.inner.live_account_codes()
    }

    fn scrub_code_slab_on_disk(&self) -> Result<(), StoreError> {
        Err(Self::reject("scrub_code_slab_on_disk"))
    }

    fn audit_state_pages(&self, _deep: bool) -> Result<(), StoreError> {
        Err(Self::reject("audit_state_pages"))
    }

    fn audit_state(&self) -> Result<Option<crate::api::AuditedState>, StoreError> {
        Err(Self::reject("audit_state"))
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, Ordering};

    use ethrex_common::H256;

    use super::*;
    use crate::api::tables::CHAIN_DATA;
    use crate::api::{
        BulkSlotIter, ShardedBulkLoadSession, ShardedFlatStateSlotOpener, StagedInlineMerkleV2Pivot,
    };
    use crate::backend::in_memory::InMemoryBackend;

    struct DummySlotOpener;
    impl FlatStateSlotOpener for DummySlotOpener {
        fn open_slots(&self, _account_hash: H256) -> Result<BulkSlotIter<'_>, StoreError> {
            Ok(Box::new(std::iter::empty()))
        }
    }

    struct DummyShardedSlotOpener;
    impl<'a> ShardedFlatStateSlotOpener<'a> for DummyShardedSlotOpener {
        fn open_slots(&mut self, _account_hash: H256) -> Result<BulkSlotIter<'a>, StoreError> {
            Ok(Box::new(std::iter::empty()))
        }
    }

    struct DummyShardedSource;
    impl ShardedFlatStateSource for DummyShardedSource {
        fn shard_ranges(&self) -> &[(u8, u8)] {
            &[]
        }

        fn open_shard<'a>(
            &'a self,
            _shard_idx: usize,
            _bucket_lo: u8,
            _bucket_hi: u8,
        ) -> Result<
            (
                BulkAccountIter<'a>,
                Box<dyn ShardedFlatStateSlotOpener<'a> + 'a>,
            ),
            StoreError,
        > {
            Ok((
                Box::new(std::iter::empty()),
                Box::new(DummyShardedSlotOpener),
            ))
        }
    }

    struct DummySession;
    impl ShardedBulkLoadSession for DummySession {
        fn max_workers(&self) -> usize {
            1
        }

        fn completed_shards(&self) -> usize {
            0
        }

        fn is_shard_completed(&self, _shard_idx: usize) -> bool {
            false
        }

        fn staging_file_bytes(&self) -> Option<u64> {
            Some(0)
        }

        fn build_and_verify_shard(
            &self,
            _shard_idx: usize,
            _source: &dyn ShardedFlatStateSource,
        ) -> Result<(), StoreError> {
            Ok(())
        }

        fn into_any(self: Box<Self>) -> Box<dyn Any + Send + Sync> {
            self
        }
    }

    struct DummyStagedPivot;
    impl StagedInlineMerkleV2Pivot for DummyStagedPivot {
        fn computed_root(&self) -> H256 {
            H256::zero()
        }

        fn into_any(self: Box<Self>) -> Box<dyn Any + Send> {
            self
        }
    }

    struct DropFlag(Arc<AtomicBool>);
    impl Drop for DropFlag {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
        }
    }

    #[test]
    fn read_only_backend_allows_reads_and_fails_closed_on_all_writes() {
        let inner = Arc::new(InMemoryBackend::open().expect("open in-memory"));
        {
            let mut tx = inner.begin_write().expect("begin_write");
            tx.put(CHAIN_DATA, b"k", b"v").expect("put");
            tx.commit().expect("commit");
        }

        let ro = ReadOnlyBackend::new(inner);
        assert_eq!(
            ro.begin_read()
                .expect("read")
                .get(CHAIN_DATA, b"k")
                .expect("get"),
            Some(b"v".to_vec())
        );

        assert!(ro.begin_write().is_err());
        assert!(ro.clear_table(CHAIN_DATA).is_err());
        assert!(ro.flush().is_err());
        assert!(ro.sync_wal().is_err());
        assert!(ro.flush_cancellable(&AtomicBool::new(false)).is_err());
        assert!(ro.flush_for_shutdown().is_err());
        assert!(ro.compact_all_cfs().is_err());
        assert!(ro.create_checkpoint(Path::new("/tmp/unused")).is_err());
        assert!(ro.lock_v2_branch_mutation().is_err());
        assert!(!ro.inline_merkle_v2_can_extend_root(H256::zero()));
        assert!(!ro.inline_merkle_v2_can_extend_block(0, H256::zero(), H256::zero()));
        assert_eq!(ro.inline_merkle_v2_rollback_window(), 0);
        assert!(
            ro.rollback_inline_merkle_v2_if_head(0, H256::zero(), H256::zero())
                .is_err()
        );
        assert!(
            ro.rollback_inline_merkle_v2_to_block(0, H256::zero(), H256::zero())
                .is_err()
        );
        assert!(
            ro.checkpoint_inline_merkle_v2_through(H256::zero())
                .is_err()
        );
        assert!(ro.flush_code_slab().is_err());
        assert!(ro.scrub_code_slab_on_disk().is_err());
        assert!(ro.rollback_pending_pivot_installation().is_err());
        assert!(
            ro.complete_pivot_installation(0, H256::zero(), H256::zero())
                .is_err()
        );
        assert!(
            ro.bulk_load_inline_merkle_v2(
                0,
                H256::zero(),
                None,
                false,
                Box::new(std::iter::empty()),
                &DummySlotOpener,
            )
            .is_err()
        );
        assert!(
            ro.bulk_load_inline_merkle_v2_staged_pivot(
                0,
                H256::zero(),
                None,
                false,
                Box::new(std::iter::empty()),
                &DummySlotOpener,
            )
            .is_err()
        );
        assert!(
            ro.bulk_load_inline_merkle_v2_sharded_staged_pivot(
                0,
                H256::zero(),
                None,
                false,
                &DummyShardedSource,
            )
            .is_err()
        );
        assert!(
            ro.stage_inline_merkle_v2_pivot(
                0,
                H256::zero(),
                None,
                false,
                Box::new(std::iter::empty()),
                &DummySlotOpener,
            )
            .is_err()
        );
        assert!(
            ro.stage_inline_merkle_v2_sharded_pivot(
                0,
                H256::zero(),
                None,
                false,
                &DummyShardedSource,
            )
            .is_err()
        );
        assert!(
            ro.open_inline_merkle_v2_sharded_bulk_session(&[(0, 255)])
                .is_err()
        );
        assert!(
            ro.finish_inline_merkle_v2_sharded_bulk_session(
                Box::new(DummySession),
                0,
                H256::zero(),
                None,
            )
            .is_err()
        );
        assert!(
            ro.activate_staged_inline_merkle_v2_pivot(Box::new(DummyStagedPivot), false)
                .is_err()
        );
        assert!(
            ro.commit_flat_v2_block(0, H256::zero(), H256::zero(), 1, H256::zero(), None, &[])
                .is_err()
        );
        assert!(
            ro.begin_inline_merkle_v2_session(0, H256::zero(), H256::zero(), 1, H256::zero(), None)
                .is_err()
        );
        assert!(
            ro.save_hot_pages_cancellable(&AtomicBool::new(false), &mut || true)
                .is_err()
        );
    }

    #[test]
    fn escaping_read_views_keep_datadir_lock_guard_alive_after_backend_drops() {
        let inner = Arc::new(InMemoryBackend::open().expect("open in-memory"));
        let dropped = Arc::new(AtomicBool::new(false));
        let guard: LockGuard = Arc::new(DropFlag(Arc::clone(&dropped)));
        let ro = ReadOnlyBackend::with_lock_guard(inner, guard);

        let view = ro.begin_snapshot_read().expect("begin_snapshot_read");
        let locked = ro.begin_locked(CHAIN_DATA).expect("begin_locked");
        drop(ro);
        assert!(
            !dropped.load(Ordering::SeqCst),
            "lock guard must remain alive while escaping read views exist"
        );

        drop(view);
        assert!(
            !dropped.load(Ordering::SeqCst),
            "lock guard must remain alive while locked view exists"
        );

        drop(locked);
        assert!(
            dropped.load(Ordering::SeqCst),
            "lock guard must drop once all backends and views drop"
        );
    }

    /// `begin_history_read` hands out the inner backend's chain history view, which opens no
    /// state snapshot and refuses state reads, and that view keeps the wrapper's lock guard
    /// alive after the wrapper drops.
    #[cfg(feature = "ethrexdb")]
    #[tokio::test]
    async fn history_read_opens_no_state_snapshot_and_keeps_lock_guard_alive() {
        use crate::api::tables::ACCOUNT_FLATKEYVALUE;
        use crate::backend::ethrexdb_hybrid::EthrexDbHybridBackend;
        use crate::{EngineType, Store, store::EthrexDbConfig};
        use ethrex_common::{
            Address, U256,
            types::{Genesis, GenesisAccount},
        };

        let dir = tempfile::tempdir().expect("tempdir");
        let address = Address::from_low_u64_be(0xCAFE);
        let mut genesis = Genesis::default();
        genesis.alloc.insert(
            address,
            GenesisAccount {
                code: Default::default(),
                storage: Default::default(),
                balance: U256::from(1u64),
                nonce: 1,
            },
        );
        {
            let mut store =
                Store::new(dir.path(), EngineType::EthrexDbHybrid).expect("open hybrid");
            store.add_initial_state(genesis).await.expect("add genesis");
            store.shutdown().await.expect("shutdown writer");
        }

        let raw = Arc::new(
            EthrexDbHybridBackend::open_read_only(dir.path(), &EthrexDbConfig::default())
                .expect("open read-only"),
        );
        let dropped = Arc::new(AtomicBool::new(false));
        let guard: LockGuard = Arc::new(DropFlag(Arc::clone(&dropped)));
        let ro =
            ReadOnlyBackend::with_lock_guard(Arc::clone(&raw) as Arc<dyn StorageBackend>, guard);
        let hashed_address: [u8; 32] = crate::hash_address(&address)
            .try_into()
            .expect("hashed address is 32 bytes");
        let head_root = raw
            .inline_merkle_v2_head_root()
            .expect("the store is inline-Merkle");
        let account_hash = ethrex_common::H256(hashed_address);

        let opened_before = raw.state_snapshots_opened();
        let history = ro.begin_history_read().expect("begin_history_read");
        assert_eq!(
            raw.state_snapshots_opened(),
            opened_before,
            "a history read must not open an EthrexDB state snapshot"
        );
        assert!(matches!(
            history.get_flat_account_typed(&hashed_address),
            Some(Err(_))
        ));
        assert!(history.get(ACCOUNT_FLATKEYVALUE, &hashed_address).is_err());
        // The wrapper forwards the proof call, so the history view's refusal is not replaced
        // by the trait default `Ok(None)`.
        assert!(
            history
                .inline_merkle_v2_hashed_proof(head_root, account_hash, &[])
                .is_err()
        );

        // The full read view does pin the state, and the counter counts it.
        let full = ro.begin_read().expect("begin_read");
        assert_eq!(raw.state_snapshots_opened(), opened_before + 1);
        assert!(matches!(
            full.get_flat_account_typed(&hashed_address),
            Some(Ok(Some(_)))
        ));
        assert!(matches!(
            full.inline_merkle_v2_hashed_proof(head_root, account_hash, &[]),
            Ok(Some(_))
        ));
        drop(full);

        drop(ro);
        drop(raw);
        assert!(
            !dropped.load(Ordering::SeqCst),
            "lock guard must remain alive while the history read view exists"
        );
        drop(history);
        assert!(
            dropped.load(Ordering::SeqCst),
            "lock guard must drop once the history read view drops"
        );
    }

    /// The wrapper's preview branch SHALL take a block's storage roots, and those of a chain,
    /// from the inner branch's own implementation, not from the trait's defaults.
    #[test]
    fn preview_branch_forwards_the_block_storage_roots() {
        use ethrex_common::{Address, H256, types::AccountUpdate};

        struct StorageRootsOnly;
        impl InlineMerkleV2PreviewBranch for StorageRootsOnly {
            fn state_root(&self) -> H256 {
                H256::zero()
            }
            fn apply_block(&mut self, _: &[AccountUpdate]) -> Result<H256, StoreError> {
                Err(StoreError::Custom("read-back".to_string()))
            }
            fn apply_block_with_storage_roots(
                &mut self,
                updates: &[AccountUpdate],
            ) -> Result<V2PreviewBlockRoots, StoreError> {
                let roots = updates.iter().map(|update| (update.address, H256::zero()));
                Ok((H256::repeat_byte(0x51), roots.collect()))
            }
            fn apply_block_chain(
                &mut self,
                parent_hash: H256,
                blocks: Vec<PreviewChainBlock>,
                block_hash: &mut dyn FnMut(usize, H256) -> Result<H256, StoreError>,
            ) -> Result<Vec<V2PreviewBlockRoots>, StoreError> {
                Ok(vec![(block_hash(blocks.len(), parent_hash)?, Vec::new())])
            }
            fn account_storage_root(&self, _: Address) -> Result<Option<H256>, StoreError> {
                Err(StoreError::Custom("read-back".to_string()))
            }
            fn estimated_overlay_bytes(&self) -> usize {
                0
            }
            fn ensure_rows_fit(&self, _: usize, _: usize) -> Result<(), StoreError> {
                Ok(())
            }
        }

        let mut branch = ReadOnlyPreviewBranch {
            inner: Box::new(StorageRootsOnly),
            _datadir_lock: None,
        };
        let address = Address::repeat_byte(7);
        assert_eq!(
            branch
                .apply_block_with_storage_roots(&[AccountUpdate::new(address)])
                .expect("forwarded"),
            (H256::repeat_byte(0x51), vec![(address, H256::zero())])
        );
        let chain = vec![PreviewChainBlock::default()];
        let parent_hash = H256::repeat_byte(0x52);
        assert_eq!(
            branch
                .apply_block_chain(parent_hash, chain, &mut |blocks, hash| {
                    assert_eq!((blocks, hash), (1, parent_hash));
                    Ok(H256::repeat_byte(0x53))
                })
                .expect("forwarded"),
            vec![(H256::repeat_byte(0x53), Vec::new())]
        );
    }

    /// The wrapper SHALL hand out the inner backend's proof reader and preview branch, which
    /// prove and compute what the inner backend's own do, and each of them, on its own, SHALL
    /// keep the wrapper's lock guard alive after the wrapper and the inner backend drop, until
    /// it drops.
    #[cfg(feature = "ethrexdb")]
    #[tokio::test]
    async fn proof_reader_and_preview_branch_keep_lock_guard_alive() {
        use crate::backend::ethrexdb_hybrid::EthrexDbHybridBackend;
        use crate::{EngineType, Store, store::EthrexDbConfig};
        use ethrex_common::{
            Address, U256,
            types::{AccountInfo, AccountUpdate, Genesis, GenesisAccount},
        };

        let dir = tempfile::tempdir().expect("tempdir");
        let address = Address::from_low_u64_be(0xCAFE);
        let mut genesis = Genesis::default();
        genesis.alloc.insert(
            address,
            GenesisAccount {
                code: Default::default(),
                storage: Default::default(),
                balance: U256::from(1u64),
                nonce: 1,
            },
        );
        let header = genesis.get_block().header;
        {
            let mut store =
                Store::new(dir.path(), EngineType::EthrexDbHybrid).expect("open hybrid");
            store.add_initial_state(genesis).await.expect("add genesis");
            store.shutdown().await.expect("shutdown writer");
        }
        let open_raw = || {
            Arc::new(
                EthrexDbHybridBackend::open_read_only(dir.path(), &EthrexDbConfig::default())
                    .expect("open read-only"),
            ) as Arc<dyn StorageBackend>
        };
        // A wrapper owning the only handle to its inner backend, and whether its guard dropped.
        let open_wrapper = || {
            let dropped = Arc::new(AtomicBool::new(false));
            let guard: LockGuard = Arc::new(DropFlag(Arc::clone(&dropped)));
            (ReadOnlyBackend::with_lock_guard(open_raw(), guard), dropped)
        };
        let account_hash = H256::from_slice(&crate::hash_address(&address));
        let mut update = AccountUpdate::new(address);
        update.info = Some(AccountInfo {
            balance: U256::from(2u64),
            nonce: 2,
            ..Default::default()
        });
        let updates = [update];

        let raw = open_raw();
        let expected_proof = raw
            .open_inline_merkle_v2_proof_reader(header.state_root)
            .expect("open the inner backend's proof reader")
            .expect("the inner backend holds the genesis state")
            .prove_hashed(account_hash, &[])
            .expect("prove through the inner backend");
        let expected_root = raw
            .begin_flat_v2_preview_branch(0, header.hash(), header.state_root, 1, 1 << 20)
            .expect("begin the inner backend's preview branch")
            .expect("the inner backend holds the genesis block")
            .apply_block(&updates)
            .expect("apply through the inner backend");
        assert_ne!(expected_root, header.state_root);
        drop(raw);

        let (ro, dropped) = open_wrapper();
        let reader = ro
            .open_inline_merkle_v2_proof_reader(header.state_root)
            .expect("open proof reader")
            .expect("the wrapper forwards the proof reader");
        drop(ro);
        assert!(
            !dropped.load(Ordering::SeqCst),
            "lock guard must remain alive while the proof reader exists"
        );
        assert_eq!(reader.state_root(), header.state_root);
        let proof = reader
            .prove_hashed(account_hash, &[])
            .expect("prove after the wrapper drops");
        assert_eq!(proof.account_proof, expected_proof.account_proof);
        assert_eq!(proof.account, expected_proof.account);
        drop(reader);
        assert!(
            dropped.load(Ordering::SeqCst),
            "lock guard must drop once the proof reader drops"
        );

        let (ro, dropped) = open_wrapper();
        let mut branch = ro
            .begin_flat_v2_preview_branch(0, header.hash(), header.state_root, 1, 1 << 20)
            .expect("begin preview branch")
            .expect("the wrapper forwards the preview branch");
        drop(ro);
        assert!(
            !dropped.load(Ordering::SeqCst),
            "lock guard must remain alive while the preview branch exists"
        );
        assert_eq!(
            branch
                .apply_block(&updates)
                .expect("apply after the wrapper drops"),
            expected_root
        );
        drop(branch);
        assert!(
            dropped.load(Ordering::SeqCst),
            "lock guard must drop once the preview branch drops"
        );
    }
}
