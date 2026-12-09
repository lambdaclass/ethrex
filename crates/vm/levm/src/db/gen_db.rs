use std::sync::{Arc, Mutex, Weak};

use ethrex_common::Address;
use ethrex_common::H256;
use ethrex_common::U256;
use ethrex_common::types::Account;
use ethrex_common::types::AccountInfo;
use ethrex_common::types::Code;
use ethrex_common::types::CodeMetadata;
#[cfg(feature = "rayon")]
use ethrex_common::types::block_access_list::SlotChange;
use ethrex_common::types::block_access_list::{
    BalAddressIndex, BlockAccessList, BlockAccessListRecorder,
};
use ethrex_common::utils::ZERO_U256;

use super::Database;
use crate::account::AccountStatus;
use crate::account::LevmAccount;
use crate::call_frame::CallFrameBackup;
use crate::errors::InternalError;
use crate::errors::VMError;
use crate::precompiles::PrecompileMoves;
use crate::utils::account_to_levm_account;
use crate::utils::restore_cache_state;
use crate::vm::VM;
use ethrex_common::seeded_hash::{SeededHashMap, SeededHashSet};
pub use ethrex_common::types::AccountUpdate;
use rustc_hash::FxHashMap;
use std::collections::hash_map::Entry;

/// Accounts touched by execution, by address. Seeded: contracts choose which addresses
/// they touch (see [`SeededHashMap`]).
pub type CacheDB = SeededHashMap<Address, LevmAccount>;

/// Per-tx BAL cursor for lazy on-read prefix materialization.
/// `bal_index = tx_idx + 1`; cursor's effective max_idx is `bal_index - 1`,
/// matching `seed_db_from_bal`'s `max_idx = tx_idx` semantics.
#[derive(Clone)]
pub struct LazyBalCursor {
    pub bal: Arc<BlockAccessList>,
    pub bal_index: u32,
    pub index: Arc<BalAddressIndex>,
}

/// Apply balance, nonce, and code fields from BAL for a single account into `db`.
///
/// Returns `true` if any info field was applied; `false` if all field positions
/// were 0 (no info changes for this account at indices <= max_idx).
/// Does NOT touch `account.storage`.
#[cfg(feature = "rayon")]
pub fn seed_one_address_info_from_bal(
    db: &mut GeneralizedDatabase,
    bal: &BlockAccessList,
    acct_idx: usize,
    max_idx: u32,
) -> Result<bool, InternalError> {
    use ethrex_common::types::AccountInfo;

    let acct_changes = bal
        .accounts()
        .get(acct_idx)
        .ok_or(InternalError::AccountNotFound)?;
    let addr = acct_changes.address;

    let balance_pos = acct_changes
        .balance_changes
        .partition_point(|c| c.block_access_index <= max_idx);
    let nonce_pos = acct_changes
        .nonce_changes
        .partition_point(|c| c.block_access_index <= max_idx);
    let code_pos = acct_changes
        .code_changes
        .partition_point(|c| c.block_access_index <= max_idx);

    if balance_pos == 0 && nonce_pos == 0 && code_pos == 0 {
        return Ok(false);
    }

    // Compute code update before borrowing acc (borrow checker: can't access
    // db.codes while acc holds a mutable borrow of db).
    let code_update = if code_pos > 0 {
        let entry = acct_changes
            .code_changes
            .get(code_pos.saturating_sub(1))
            .ok_or(InternalError::AccountNotFound)?;
        Some(code_from_bal(&entry.new_code))
    } else {
        None
    };

    // When BAL covers all account info fields (balance + nonce + code), insert
    // a default LevmAccount directly to skip the store/shared_base lookup.
    // For partial coverage, load from store to fill missing fields.
    //
    // Invariant: `account.storage` is left empty here. Storage is materialized
    // lazily through `get_storage_value` (which also consults the cursor).
    // Callers must NOT assume `account.storage` is fully populated after this
    // path — iterate-all-keys / bulk-read patterns will see an empty map.
    let has_all_info = balance_pos > 0 && nonce_pos > 0 && code_pos > 0;
    if has_all_info {
        use ethrex_common::constants::EMPTY_KECCAK_HASH;
        let balance = acct_changes
            .balance_changes
            .get(balance_pos.saturating_sub(1))
            .ok_or(InternalError::AccountNotFound)?
            .post_balance;
        let nonce = acct_changes
            .nonce_changes
            .get(nonce_pos.saturating_sub(1))
            .ok_or(InternalError::AccountNotFound)?
            .post_nonce;
        let code_hash = code_update
            .as_ref()
            .map(|(h, _)| *h)
            .unwrap_or(*EMPTY_KECCAK_HASH);
        let acc = db
            .current_accounts_state
            .entry(addr)
            .or_insert_with(|| LevmAccount {
                info: AccountInfo::default(),
                storage: Default::default(),
                has_storage: false,
                status: AccountStatus::Modified,
                exists: true,
            });
        acc.info.balance = balance;
        acc.info.nonce = nonce;
        acc.info.code_hash = code_hash;
        acc.mark_modified();
        db.dirty_accounts.push(addr);
    } else {
        db.get_account(addr)
            .map_err(|e| InternalError::Custom(format!("seed_db_from_bal load: {e}")))?;
        let acc = db
            .get_account_mut(addr)
            .map_err(|e| InternalError::Custom(format!("seed bal: {e}")))?;

        if balance_pos > 0
            && let Some(entry) = acct_changes
                .balance_changes
                .get(balance_pos.saturating_sub(1))
        {
            acc.info.balance = entry.post_balance;
        }
        if nonce_pos > 0
            && let Some(entry) = acct_changes.nonce_changes.get(nonce_pos.saturating_sub(1))
        {
            acc.info.nonce = entry.post_nonce;
        }
        if let Some((hash, _)) = &code_update {
            acc.info.code_hash = *hash;
        }
    }

    // Insert code object after acc borrow is released. The entry may already be there
    // because a frame still running deployed the same bytes; record the hash either way, so
    // that frame's revert keeps it. `code_from_bal` yields no code object only for empty
    // code, which the store always serves.
    if let Some((hash, Some(code_obj))) = code_update {
        db.codes.entry(hash).or_insert(code_obj);
        db.bal_seeded_code_hashes.insert(hash);
    }

    Ok(true)
}

/// Select the post-value of a single `SlotChange` up to `max_idx`.
///
/// Pure read; returns `Some(value)` if any `slot_changes` entry has
/// `block_access_index <= max_idx`, `None` otherwise.
#[cfg(feature = "rayon")]
pub fn post_value_at_or_before(sc: &SlotChange, max_idx: u32) -> Option<U256> {
    let pos = sc
        .slot_changes
        .partition_point(|c| c.block_access_index <= max_idx);
    sc.slot_changes
        .get(pos.saturating_sub(1))
        .filter(|_| pos > 0)
        .map(|c| c.post_value)
}

/// Read the post-value of a single storage slot from the BAL up to `max_idx`.
///
/// O(1) slot resolution via the precomputed `slot_idx_by_account` map in
/// `BalAddressIndex`. Pure read; does not touch `db`.
#[cfg(feature = "rayon")]
pub fn seed_one_storage_slot_from_bal(
    bal: &BlockAccessList,
    index: &BalAddressIndex,
    acct_idx: usize,
    key: H256,
    max_idx: u32,
) -> Option<U256> {
    let acct_changes = bal.accounts().get(acct_idx)?;
    let slot_map = index.slot_idx_by_account.get(acct_idx)?;
    let sc_idx = *slot_map.get(&key)?;
    let sc = acct_changes.storage_changes.get(sc_idx)?;
    post_value_at_or_before(sc, max_idx)
}

/// Compute code hash and optional `Code` object from raw bytecode in a BAL entry.
#[cfg(feature = "rayon")]
pub fn code_from_bal(new_code: &bytes::Bytes) -> (H256, Option<Code>) {
    use ethrex_common::constants::EMPTY_KECCAK_HASH;
    if new_code.is_empty() {
        (*EMPTY_KECCAK_HASH, None)
    } else {
        let code_obj = Code::from_bytecode(new_code.clone(), &ethrex_crypto::NativeCrypto);
        let hash = code_obj.hash;
        (hash, Some(code_obj))
    }
}

/// Block-header environment opcodes observed during transaction execution, used to prove
/// soundness when reusing a transaction warmed before the block header was finalized.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct BlockEnvReads {
    pub used_coinbase: bool,
    pub used_timestamp: bool,
    pub used_prevrandao: bool,
    pub used_gaslimit: bool,
}

/// The state a transaction read: each account and storage slot as the transaction first found
/// it, before it changed anything. Running the transaction again on a state that holds these
/// same values gives the same result.
#[derive(Clone, Debug, Default)]
pub struct TxReads {
    pub accounts: SeededHashMap<Address, AccountSnapshot>,
    pub slots: SeededHashMap<(Address, H256), U256>,
    /// Accounts whose exact balance the transaction used (e.g. `BALANCE`, `SELFBALANCE`,
    /// `SELFDESTRUCT`, or a failed affordability check), rather than only a lower bound or
    /// whether it is zero.
    pub balances: SeededHashSet<Address>,
    /// Lower bound on each account's initial balance required for every affordability check
    /// (upfront gas+value validation, `CALL`/`CREATE` value transfers, and balance deductions)
    /// that succeeded during execution.
    pub min_balances: SeededHashMap<Address, U256>,
    /// Maximum positive balance increase above the account's initial balance reached at any
    /// point during execution, so replay can verify no intermediate credit overflows `U256::MAX`.
    pub max_balance_increases: SeededHashMap<Address, U256>,
    /// Accounts whose exact nonce the transaction used (e.g. sender, CREATE/CREATE2 deployer,
    /// EIP-7702 authority, or any account whose nonce it incremented), rather than only whether
    /// it is zero (emptiness).
    pub nonces: SeededHashSet<Address>,
    /// Addresses that triggered an OutOfGas on a cold-access gas check before `get_account`
    /// ran (EIP-3651 soundness guard for pre-slot warming when `header.coinbase != env.coinbase`).
    pub cold_checked_addresses: SeededHashSet<Address>,
    /// Block-header environment fields read via `COINBASE`, `TIMESTAMP`, `PREVRANDAO`, or `GASLIMIT`.
    pub env: BlockEnvReads,
}

/// Accounts and storage slots mutated during a transaction, recorded as flat append-only
/// lists so the block pipeline can publish committed writes to the warmer overlay in O(writes).
#[derive(Clone, Debug, Default)]
pub struct TxTouched {
    pub accounts: Vec<Address>,
    pub slots: Vec<(Address, H256)>,
}

/// An account as a transaction can observe it, without its storage.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AccountSnapshot {
    pub info: AccountInfo,
    pub status: AccountStatus,
    pub has_storage: bool,
    pub exists: bool,
}

impl AccountSnapshot {
    pub fn of(account: &LevmAccount) -> Self {
        Self {
            info: account.info.clone(),
            status: account.status.clone(),
            has_storage: account.has_storage,
            exists: account.exists,
        }
    }
}

/// Bounded per-tx / per-block cache deduplicating identical deployed runtime bytecodes
/// (`bytes -> Code`) so repeated factory, proxy, or clone deployments and EIP-7702 delegations
/// skip redundant `keccak256`, `compute_jumpdests`, and padded buffer allocations.
///
/// Uses a compact move-to-front list (`<= 16` entries, `<= 256 KiB` logical code bytes) keyed by
/// a fast 64-bit tag verified with exact byte-slice equality. Allocates nothing when empty.
#[derive(Clone, Default)]
pub(crate) struct DeployedCodeCache {
    entries: Vec<(u64, Code)>,
    total_bytes: usize,
}

impl DeployedCodeCache {
    const MAX_ENTRIES: usize = 16;
    const MAX_TOTAL_BYTES: usize = 256 * 1024;
    const MAX_ENTRY_BYTES: usize = 64 * 1024;

    #[inline]
    fn fast_tag(bytes: &[u8]) -> u64 {
        use std::hash::Hasher;
        let mut h = rustc_hash::FxHasher::default();
        h.write_usize(bytes.len());
        h.write(bytes);
        h.finish()
    }

    pub(crate) fn clear(&mut self) {
        self.entries.clear();
        self.total_bytes = 0;
    }

    pub(crate) fn get_or_build(
        &mut self,
        code: &ethrex_common::Bytes,
        crypto: &dyn ethrex_crypto::Crypto,
    ) -> Code {
        if !crypto.is_native_crypto() {
            return Code::from_bytecode(code.clone(), crypto);
        }
        let raw = code.as_ref();
        if raw.is_empty() {
            return Code::default();
        }
        let tag = Self::fast_tag(raw);
        if let Some(pos) = self
            .entries
            .iter()
            .position(|(t, cached)| *t == tag && cached.code() == raw)
        {
            if pos > 0 {
                let entry = self.entries.remove(pos);
                let cloned = entry.1.clone();
                self.entries.insert(0, entry);
                return cloned;
            }
            if let Some((_, cached)) = self.entries.first() {
                return cached.clone();
            }
        }
        let built = Code::from_bytecode(code.clone(), crypto);
        let len = raw.len();
        if len <= Self::MAX_ENTRY_BYTES {
            while self.entries.len() >= Self::MAX_ENTRIES
                || self.total_bytes.saturating_add(len) > Self::MAX_TOTAL_BYTES
            {
                let Some((_, evicted)) = self.entries.pop() else {
                    break;
                };
                self.total_bytes = self.total_bytes.saturating_sub(evicted.code().len());
            }
            self.entries.insert(0, (tag, built.clone()));
            self.total_bytes = self.total_bytes.saturating_add(len);
        }
        built
    }
}

/// What the streaming pass of `get_state_transitions_tx` found in an account's written slots.
#[derive(Clone)]
enum StagedAccountSlots {
    /// The written slots whose current value differs from the baseline.
    Slots(SeededHashMap<H256, U256>),
    /// A written slot is missing from the baseline storage; the flush fails if `dirty_accounts`
    /// lists the account.
    MissingInitialSlot,
}

/// Per-`GeneralizedDatabase` free-list of cleared, bounded-capacity `LevmAccount.storage` maps
/// harvested off-critical-path on the drop thread. Cloning a `GeneralizedDatabase` starts with an
/// empty pool so sibling clones never duplicate idle buffers.
#[derive(Default)]
struct StorageMapPool(Vec<SeededHashMap<H256, U256>>);

impl Clone for StorageMapPool {
    fn clone(&self) -> Self {
        Self(Vec::new())
    }
}

#[inline]
fn ensure_storage_map(storage: &mut SeededHashMap<H256, U256>, pool: &mut StorageMapPool) {
    if storage.capacity() == 0
        && let Some(recycled) = pool.0.pop()
    {
        debug_assert!(recycled.is_empty());
        *storage = recycled;
    }
}

#[derive(Clone)]
pub struct GeneralizedDatabase {
    pub store: Arc<dyn Database>,
    pub current_accounts_state: CacheDB,
    pub initial_accounts_state: CacheDB,
    /// Addresses that transitioned out of `AccountStatus::Unmodified` since the last
    /// `get_state_transitions_tx` flush, keeping per-flush scans O(dirty) while read-only
    /// and previously flushed accounts stay warm in `current_accounts_state`.
    pub(crate) dirty_accounts: Vec<Address>,
    /// `(address, slot)` pairs written since the last `get_state_transitions_tx` flush so
    /// streaming diffs inspect only mutated slots and keep read-only slots warm across flushes.
    /// Auto-compacted and hard-capped at `MAX_DIRTY_STORAGE_LOG` entries so repeated hot-slot
    /// writes or massive bursts never grow unboundedly.
    pub(crate) dirty_storage: Vec<(Address, H256)>,
    /// Set if a single flush window exceeds `MAX_DIRTY_STORAGE_LOG` distinct mutated slots,
    /// falling back to scanning `new_state_account.storage` for that flush.
    pub(crate) dirty_storage_overflowed: bool,
    /// Enables `dirty_storage` logging for callers that use streaming `get_state_transitions_tx`
    /// flushes. Non-streaming paths (e.g. payload building, speculative warming, parallel BAL)
    /// leave this disabled so hot-slot writes do not accumulate an unread write log.
    pub(crate) track_dirty_storage: bool,
    /// Scratch map of `get_state_transitions_tx`: the changed slots of each account (or a
    /// missing baseline slot), gathered from `dirty_storage` before the per-account pass. Empty between flushes; kept only so
    /// its table is reused.
    staged_slot_changes: SeededHashMap<Address, StagedAccountSlots>,
    /// Shared read-only base state (pre-block snapshot of system-touched addresses for
    /// parallel groups, captured from `initial_accounts_state` after `prepare_block`).
    /// Checked on `load_account` AFTER the `lazy_bal` hook so the BAL overlay (which
    /// includes system-call effects at idx 0) takes precedence for any address the BAL
    /// covers. Accounts are cloned into `initial_accounts_state` on first access.
    pub shared_base: Option<Arc<CacheDB>>,
    /// Seeded: deployed code is called by hash, and its deployer can grind the hash.
    pub codes: SeededHashMap<H256, Code>,
    /// Bounded per-tx/per-block deduplication cache for freshly deployed runtime bytecodes.
    pub(crate) deployed_code_cache: DeployedCodeCache,
    /// Hashes of the codes the block access list provided to `codes`. A frame revert keeps
    /// these entries even when the frame inserted them (see [`Self::evict_reverted_code`]).
    pub(crate) bal_seeded_code_hashes: SeededHashSet<H256>,
    pub code_metadata: SeededHashMap<H256, CodeMetadata>,
    pub tx_backup: Option<CallFrameBackup>,
    /// Optional BAL recorder for EIP-7928 Block Access List recording.
    pub bal_recorder: Option<BlockAccessListRecorder>,
    /// When true, skip cloning accounts into `initial_accounts_state` on load.
    /// Used for parallel per-tx DBs where `get_state_transitions_tx` is never called
    /// (state transitions come from BAL instead).
    skip_initial_tracking: bool,
    /// Optional tracker for BAL validation: records addresses accessed via load_account.
    /// Enabled only during parallel execution to detect extraneous BAL pure-access entries.
    pub accessed_accounts: Option<SeededHashSet<Address>>,
    /// When set, records every account and slot the current transaction reads, as it first
    /// finds it. See [`TxReads`].
    pub tx_reads: Option<TxReads>,
    /// Stops `tx_reads` from recording, for reads that are not the transaction's own.
    pub reads_paused: bool,
    /// When set, appends every account and storage slot mutated during the current transaction
    /// so the block pipeline can publish committed writes to the shared warmer overlay in O(writes).
    pub tx_touched: Option<TxTouched>,
    /// Optional BAL cursor for lazy per-read prefix materialization.
    /// When set, account loads and storage reads consult the BAL before hitting the store.
    pub lazy_bal: Option<LazyBalCursor>,
    /// Parent-state `(storage_root, hashed_address)` hints returned by
    /// [`Database::get_account_state_with_root_hint`], kept locally so cold storage faults can
    /// still pass the storage root and address hash down even if an intermediate flat cache
    /// evicts the account between the account load and the first cold slot read.
    ///
    /// Bound to `parent_storage_meta_store` (`Weak::upgrade` + `Arc::ptr_eq`, ABA-free) so
    /// replacing `self.store` with a different snapshot can never reuse stale hints.
    parent_storage_meta: SeededHashMap<Address, super::StorageRootHint>,
    parent_storage_meta_store: Option<Weak<dyn Database>>,
    /// Simulation-only precompile relocations (`movePrecompileToAddress`).
    /// `None` on every consensus path, where dispatch is unchanged.
    pub precompile_moves: Option<Arc<PrecompileMoves>>,
    /// High-water marks of capacities recorded before `.remove()` calls on tables that delete
    /// entries, so hashbrown tombstones never understate allocated bucket tables on drop.
    current_accounts_peak_cap: usize,
    codes_peak_cap: usize,
    parent_storage_meta_peak_cap: usize,
    /// Pre-cleared, capacity-capped `LevmAccount.storage` maps harvested from a prior block on
    /// the drop thread so contracts avoid cold `0 -> 3 -> 7 -> 14` hash-table growth on first read.
    storage_map_pool: StorageMapPool,
}

/// Owned pure-memory caches extracted from a [`GeneralizedDatabase`] for deferred deallocation.
///
/// Holds no [`Database`] (`Arc<dyn Database>` or `Weak<dyn Database>`) handles, and retains only
/// the collections whose heap allocations are accounted for in [`Self::estimated_bytes`], so
/// callers can safely offload its drop to a bounded background drop queue without keeping RocksDB
/// snapshots alive or bypassing byte-budget accounting.
#[must_use]
pub struct DeferredDatabaseCaches {
    current_accounts_state: CacheDB,
    initial_accounts_state: CacheDB,
    dirty_accounts: Vec<Address>,
    dirty_storage: Vec<(Address, H256)>,
    shared_base: Option<Arc<CacheDB>>,
    codes: SeededHashMap<H256, Code>,
    bal_seeded_code_hashes: SeededHashSet<H256>,
    code_metadata: SeededHashMap<H256, CodeMetadata>,
    accessed_accounts: Option<SeededHashSet<Address>>,
    parent_storage_meta: SeededHashMap<Address, super::StorageRootHint>,
    current_accounts_peak_cap: usize,
    codes_peak_cap: usize,
    parent_storage_meta_peak_cap: usize,
    storage_map_pool: Vec<SeededHashMap<H256, U256>>,
}

impl DeferredDatabaseCaches {
    /// O(1) lower bound covering all outer backing arrays and hash tables before walking
    /// per-account storage maps or cached bytecodes.
    pub fn fixed_table_bytes(&self) -> Option<usize> {
        const ARC_HEADER_BYTES: usize = 2 * core::mem::size_of::<usize>();
        let mut total = super::alloc_size_bound(
            self.dirty_accounts
                .capacity()
                .saturating_mul(core::mem::size_of::<Address>()),
        )
        .checked_add(super::alloc_size_bound(
            self.dirty_storage
                .capacity()
                .saturating_mul(core::mem::size_of::<(Address, H256)>()),
        ))?
        .checked_add(super::hash_map_table_bytes::<H256, Code>(
            self.codes_peak_cap.max(self.codes.capacity()),
        ))?
        .checked_add(super::hash_map_table_bytes::<H256, ()>(
            self.bal_seeded_code_hashes.capacity(),
        ))?
        .checked_add(super::hash_map_table_bytes::<H256, CodeMetadata>(
            self.code_metadata.capacity(),
        ))?
        .checked_add(self.accessed_accounts.as_ref().map_or(0, |s| {
            super::hash_map_table_bytes::<Address, ()>(s.capacity())
        }))?
        .checked_add(
            super::hash_map_table_bytes::<Address, super::StorageRootHint>(
                self.parent_storage_meta_peak_cap
                    .max(self.parent_storage_meta.capacity()),
            ),
        )?
        .checked_add(super::hash_map_table_bytes::<Address, LevmAccount>(
            self.current_accounts_peak_cap
                .max(self.current_accounts_state.capacity()),
        ))?
        .checked_add(super::hash_map_table_bytes::<Address, LevmAccount>(
            self.initial_accounts_state.capacity(),
        ))?
        .checked_add(super::alloc_size_bound(
            self.storage_map_pool
                .capacity()
                .saturating_mul(core::mem::size_of::<SeededHashMap<H256, U256>>()),
        ))?;
        if let Some(base) = self.shared_base.as_deref() {
            total = total
                .checked_add(super::alloc_size_bound(
                    ARC_HEADER_BYTES.saturating_add(core::mem::size_of::<CacheDB>()),
                ))?
                .checked_add(super::hash_map_table_bytes::<Address, LevmAccount>(
                    base.capacity(),
                ))?;
        }
        Some(total)
    }

    /// Estimates per-entry heap bytes (per-account storage maps and cached bytecodes), excluding
    /// [`Self::fixed_table_bytes`], stopping early and returning `None` once `budget` is exceeded.
    pub fn estimated_entries_bytes_bounded(&self, budget: usize) -> Option<usize> {
        let mut total = cache_db_entries_bytes_bounded(&self.current_accounts_state, budget)?;
        let init_bytes = cache_db_entries_bytes_bounded(
            &self.initial_accounts_state,
            budget.checked_sub(total)?,
        )?;
        total = total.checked_add(init_bytes)?;
        if let Some(base) = self.shared_base.as_deref() {
            let base_bytes = cache_db_entries_bytes_bounded(base, budget.checked_sub(total)?)?;
            total = total.checked_add(base_bytes)?;
        }
        for code in self.codes.values() {
            total = total.checked_add(super::code_heap_bytes(code))?;
            if total > budget {
                return None;
            }
        }
        for map in &self.storage_map_pool {
            total = total.checked_add(super::hash_map_table_bytes::<H256, U256>(map.capacity()))?;
            if total > budget {
                return None;
            }
        }
        Some(total)
    }

    /// Estimates heap bytes retained by these extracted VM caches (excluding `size_of::<Self>()`,
    /// which the enclosing drop queue charges once), stopping early and returning `None` as soon
    /// as the running total exceeds `budget`.
    pub fn estimated_bytes_bounded(&self, budget: usize) -> Option<usize> {
        let fixed = self.fixed_table_bytes()?;
        if fixed > budget {
            return None;
        }
        let entries = self.estimated_entries_bytes_bounded(budget.checked_sub(fixed)?)?;
        fixed.checked_add(entries)
    }

    /// Estimates heap bytes retained by these extracted VM caches (excluding `size_of::<Self>()`,
    /// which the enclosing drop queue charges once), computed on demand so inline fallbacks pay
    /// zero sizing overhead.
    pub fn estimated_bytes(&self) -> usize {
        self.estimated_bytes_bounded(usize::MAX)
            .unwrap_or(usize::MAX)
    }

    /// Clears all entries off the critical path, harvests bounded `LevmAccount.storage` maps,
    /// drops any oversized buffers, and parks the clean shell into the bounded global recycler
    /// for reuse by the next block's [`GeneralizedDatabase`].
    ///
    /// If the recycler is already full (or its lock is poisoned), `self` is simply dropped.
    pub fn recycle_or_drop(self) {
        let recycler = gen_db_recycler();
        let is_full = match recycler.lock() {
            Ok(guard) => guard.len() >= MAX_RECYCLED_DB_CACHES,
            Err(_) => true,
        };
        if is_full {
            drop(self);
            return;
        }
        let Self {
            mut current_accounts_state,
            mut initial_accounts_state,
            mut dirty_accounts,
            mut dirty_storage,
            shared_base,
            mut codes,
            mut bal_seeded_code_hashes,
            mut code_metadata,
            accessed_accounts,
            mut parent_storage_meta,
            current_accounts_peak_cap,
            codes_peak_cap,
            parent_storage_meta_peak_cap,
            storage_map_pool: existing_pool,
        } = self;

        // Release non-recycled handles immediately.
        drop(shared_base);
        drop(accessed_accounts);

        // Harvest bounded empty `LevmAccount.storage` maps from unused pool entries and drained
        // account states, strictly bounded by both map count and total estimated table bytes.
        let mut harvested = Vec::with_capacity(
            existing_pool
                .len()
                .saturating_add(current_accounts_state.len())
                .min(MAX_POOLED_STORAGE_MAPS),
        );
        let mut harvested_bytes = 0usize;
        let mut try_harvest = |mut storage: SeededHashMap<H256, U256>| {
            // Normalize (`drain()` clears entries and resets hashbrown growth_left) BEFORE
            // inspecting `capacity()` so tombstones never understate the retained allocation.
            let _ = storage.drain();
            let cap = storage.capacity();
            if !(MIN_POOLED_STORAGE_MAP_CAP..=MAX_POOLED_STORAGE_MAP_CAP).contains(&cap)
                || harvested.len() >= MAX_POOLED_STORAGE_MAPS
            {
                drop(storage);
                return;
            }
            let table_bytes = super::hash_map_table_bytes::<H256, U256>(cap);
            let Some(next_bytes) = harvested_bytes.checked_add(table_bytes) else {
                drop(storage);
                return;
            };
            if next_bytes > MAX_POOLED_STORAGE_BYTES {
                drop(storage);
                return;
            }
            harvested_bytes = next_bytes;
            harvested.push(storage);
        };

        for map in existing_pool {
            try_harvest(map);
        }
        for (_, account) in current_accounts_state.drain() {
            try_harvest(account.storage);
        }
        for (_, account) in initial_accounts_state.drain() {
            try_harvest(account.storage);
        }

        // Normalize deletion-capable tables (`drain()`) before applying retention caps. If a
        // table was deleted-to-empty before drop, hashbrown may leave tombstones so
        // `capacity() < peak_cap`; drop any such table (or any table exceeding `MAX_CAP`) so
        // recycled tables never hide tombstones or undercharge a later `DROP_QUEUE` admission.
        let current_accounts_state = if current_accounts_peak_cap > MAX_RECYCLED_ACCOUNTS_CAP
            || current_accounts_state.capacity() > MAX_RECYCLED_ACCOUNTS_CAP
            || current_accounts_state.capacity() < current_accounts_peak_cap
        {
            drop(current_accounts_state);
            CacheDB::default()
        } else {
            current_accounts_state
        };
        let initial_accounts_state =
            if initial_accounts_state.capacity() > MAX_RECYCLED_ACCOUNTS_CAP {
                drop(initial_accounts_state);
                CacheDB::default()
            } else {
                initial_accounts_state
            };
        let _ = parent_storage_meta.drain();
        let parent_storage_meta = if parent_storage_meta_peak_cap > MAX_RECYCLED_ACCOUNTS_CAP
            || parent_storage_meta.capacity() > MAX_RECYCLED_ACCOUNTS_CAP
            || parent_storage_meta.capacity() < parent_storage_meta_peak_cap
        {
            drop(parent_storage_meta);
            SeededHashMap::default()
        } else {
            parent_storage_meta
        };
        let _ = codes.drain();
        let codes = if codes_peak_cap > MAX_RECYCLED_CODES_CAP
            || codes.capacity() > MAX_RECYCLED_CODES_CAP
            || codes.capacity() < codes_peak_cap
        {
            drop(codes);
            SeededHashMap::default()
        } else {
            codes
        };
        code_metadata.clear();
        let code_metadata = if code_metadata.capacity() > MAX_RECYCLED_CODES_CAP {
            drop(code_metadata);
            SeededHashMap::default()
        } else {
            code_metadata
        };
        bal_seeded_code_hashes.clear();
        let bal_seeded_code_hashes = if bal_seeded_code_hashes.capacity() > MAX_RECYCLED_CODES_CAP {
            drop(bal_seeded_code_hashes);
            SeededHashSet::default()
        } else {
            bal_seeded_code_hashes
        };
        let dirty_accounts = if dirty_accounts.capacity() > MAX_RECYCLED_DIRTY_ACCOUNTS_CAP {
            drop(dirty_accounts);
            Vec::new()
        } else {
            dirty_accounts.clear();
            dirty_accounts
        };
        let dirty_storage = if dirty_storage.capacity() > MAX_RECYCLED_DIRTY_STORAGE_CAP {
            drop(dirty_storage);
            Vec::new()
        } else {
            dirty_storage.clear();
            dirty_storage
        };

        let recycled = RecycledDatabaseCaches {
            current_accounts_state,
            initial_accounts_state,
            dirty_accounts,
            dirty_storage,
            codes,
            bal_seeded_code_hashes,
            code_metadata,
            parent_storage_meta,
            storage_map_pool: harvested,
        };
        debug_assert!(recycled.is_empty());

        if let Ok(mut guard) = recycler.lock()
            && guard.len() < MAX_RECYCLED_DB_CACHES
        {
            guard.push(recycled);
        }
    }
}

/// Maximum cleared [`GeneralizedDatabase`] table shells retained in the global recycler.
const MAX_RECYCLED_DB_CACHES: usize = 2;
/// Hard capacity ceiling for recycled account / parent-storage-meta maps.
const MAX_RECYCLED_ACCOUNTS_CAP: usize = 4_096;
/// Hard capacity ceiling for recycled `codes`, `code_metadata`, and `bal_seeded_code_hashes`.
const MAX_RECYCLED_CODES_CAP: usize = 2_048;
/// Hard capacity ceiling for recycled `dirty_accounts` vector.
const MAX_RECYCLED_DIRTY_ACCOUNTS_CAP: usize = 1_024;
/// Hard capacity ceiling for recycled `dirty_storage` vector.
const MAX_RECYCLED_DIRTY_STORAGE_CAP: usize = 8_192;
/// Minimum capacity for a `LevmAccount.storage` map to be worth recycling.
const MIN_POOLED_STORAGE_MAP_CAP: usize = 4;
/// Maximum capacity for a single recycled `LevmAccount.storage` map (outliers drop normally).
const MAX_POOLED_STORAGE_MAP_CAP: usize = 128;
/// Maximum number of recycled `LevmAccount.storage` maps held in one shell.
const MAX_POOLED_STORAGE_MAPS: usize = 768;
/// Hard total table-byte ceiling for all recycled `LevmAccount.storage` maps in one shell (1 MiB).
const MAX_POOLED_STORAGE_BYTES: usize = 1024 * 1024;

struct RecycledDatabaseCaches {
    current_accounts_state: CacheDB,
    initial_accounts_state: CacheDB,
    dirty_accounts: Vec<Address>,
    dirty_storage: Vec<(Address, H256)>,
    codes: SeededHashMap<H256, Code>,
    bal_seeded_code_hashes: SeededHashSet<H256>,
    code_metadata: SeededHashMap<H256, CodeMetadata>,
    parent_storage_meta: SeededHashMap<Address, super::StorageRootHint>,
    storage_map_pool: Vec<SeededHashMap<H256, U256>>,
}

impl RecycledDatabaseCaches {
    fn is_empty(&self) -> bool {
        self.current_accounts_state.is_empty()
            && self.initial_accounts_state.is_empty()
            && self.dirty_accounts.is_empty()
            && self.dirty_storage.is_empty()
            && self.codes.is_empty()
            && self.bal_seeded_code_hashes.is_empty()
            && self.code_metadata.is_empty()
            && self.parent_storage_meta.is_empty()
            && self.storage_map_pool.iter().all(SeededHashMap::is_empty)
    }
}

fn gen_db_recycler() -> &'static Mutex<Vec<RecycledDatabaseCaches>> {
    static RECYCLER: Mutex<Vec<RecycledDatabaseCaches>> = Mutex::new(Vec::new());
    &RECYCLER
}

const _: fn() = || {
    fn assert_send_static<T: Send + 'static>() {}
    assert_send_static::<DeferredDatabaseCaches>();
    assert_send_static::<RecycledDatabaseCaches>();
};

fn cache_db_entries_bytes_bounded(db: &CacheDB, budget: usize) -> Option<usize> {
    let mut total = 0usize;
    for account in db.values() {
        total = total.checked_add(super::hash_map_table_bytes::<H256, U256>(
            account.storage.capacity(),
        ))?;
        if total > budget {
            return None;
        }
    }
    Some(total)
}

impl GeneralizedDatabase {
    /// Drops the backing [`Database`] handles (`store` and `parent_storage_meta_store`) and
    /// transient per-tx/recorder fields synchronously on the caller's thread, returning only
    /// the owned in-memory caches for bounded deferred deallocation.
    pub fn into_caches_for_drop(self) -> DeferredDatabaseCaches {
        let Self {
            store,
            current_accounts_state,
            initial_accounts_state,
            dirty_accounts,
            dirty_storage,
            dirty_storage_overflowed: _,
            track_dirty_storage: _,
            staged_slot_changes,
            shared_base,
            codes,
            bal_seeded_code_hashes,
            code_metadata,
            tx_backup,
            bal_recorder,
            skip_initial_tracking: _,
            accessed_accounts,
            tx_reads,
            reads_paused: _,
            tx_touched,
            lazy_bal,
            parent_storage_meta,
            parent_storage_meta_store,
            precompile_moves,
            current_accounts_peak_cap,
            codes_peak_cap,
            parent_storage_meta_peak_cap,
            deployed_code_cache,
            storage_map_pool,
        } = self;
        // Release all database / snapshot references and transient fields synchronously on this
        // thread (normally `None` at block end; dropping inline on error paths ensures zero
        // uncharged heap allocations enter the background drop queue).
        drop(store);
        drop(parent_storage_meta_store);
        drop(tx_backup);
        drop(bal_recorder);
        drop(tx_reads);
        drop(tx_touched);
        drop(lazy_bal);
        drop(precompile_moves);
        drop(deployed_code_cache);
        drop(staged_slot_changes);

        DeferredDatabaseCaches {
            current_accounts_state,
            initial_accounts_state,
            dirty_accounts,
            dirty_storage,
            shared_base,
            codes,
            bal_seeded_code_hashes,
            code_metadata,
            accessed_accounts,
            parent_storage_meta,
            current_accounts_peak_cap,
            codes_peak_cap,
            parent_storage_meta_peak_cap,
            storage_map_pool: storage_map_pool.0,
        }
    }

    pub fn new(store: Arc<dyn Database>) -> Self {
        Self {
            store,
            current_accounts_state: Default::default(),
            initial_accounts_state: Default::default(),
            dirty_accounts: Vec::new(),
            dirty_storage: Vec::new(),
            dirty_storage_overflowed: false,
            track_dirty_storage: false,
            staged_slot_changes: Default::default(),
            shared_base: None,
            tx_backup: None,
            codes: Default::default(),
            deployed_code_cache: DeployedCodeCache::default(),
            bal_seeded_code_hashes: Default::default(),
            code_metadata: Default::default(),
            bal_recorder: None,
            skip_initial_tracking: false,
            accessed_accounts: None,
            tx_reads: None,
            reads_paused: false,
            tx_touched: None,
            lazy_bal: None,
            parent_storage_meta: Default::default(),
            parent_storage_meta_store: None,
            precompile_moves: None,
            current_accounts_peak_cap: 0,
            codes_peak_cap: 0,
            parent_storage_meta_peak_cap: 0,
            storage_map_pool: StorageMapPool::default(),
        }
    }

    /// Creates a [`GeneralizedDatabase`] reusing pre-cleared, capacity-capped backing tables and
    /// harvested `LevmAccount.storage` maps from the bounded recycler when available, falling back
    /// to [`Self::new`] when empty.
    ///
    /// Every map and vector is empty and every scalar/handle field is freshly initialized, so
    /// zero state or metadata can leak across blocks.
    pub fn new_pooled(store: Arc<dyn Database>) -> Self {
        let recycled = gen_db_recycler().try_lock().ok().and_then(|mut g| g.pop());
        let Some(recycled) = recycled else {
            return Self::new(store);
        };
        debug_assert!(recycled.is_empty());
        let RecycledDatabaseCaches {
            current_accounts_state,
            initial_accounts_state,
            dirty_accounts,
            dirty_storage,
            codes,
            bal_seeded_code_hashes,
            code_metadata,
            parent_storage_meta,
            storage_map_pool,
        } = recycled;
        let current_accounts_peak_cap = current_accounts_state.capacity();
        let codes_peak_cap = codes.capacity();
        let parent_storage_meta_peak_cap = parent_storage_meta.capacity();
        Self {
            store,
            current_accounts_state,
            initial_accounts_state,
            dirty_accounts,
            dirty_storage,
            dirty_storage_overflowed: false,
            track_dirty_storage: false,
            staged_slot_changes: Default::default(),
            shared_base: None,
            tx_backup: None,
            codes,
            deployed_code_cache: DeployedCodeCache::default(),
            bal_seeded_code_hashes,
            code_metadata,
            bal_recorder: None,
            skip_initial_tracking: false,
            accessed_accounts: None,
            tx_reads: None,
            reads_paused: false,
            tx_touched: None,
            lazy_bal: None,
            parent_storage_meta,
            parent_storage_meta_store: None,
            precompile_moves: None,
            current_accounts_peak_cap,
            codes_peak_cap,
            parent_storage_meta_peak_cap,
            storage_map_pool: StorageMapPool(storage_map_pool),
        }
    }

    /// Creates a new GeneralizedDatabase with a shared read-only base state.
    /// Used for parallel execution groups that share post-system-call state.
    /// Skips initial_accounts_state tracking since parallel per-tx DBs never
    /// call get_state_transitions_tx (state comes from BAL instead).
    pub fn new_with_shared_base(store: Arc<dyn Database>, shared_base: Arc<CacheDB>) -> Self {
        Self::new_with_shared_base_and_capacity(store, shared_base, 0)
    }

    /// Like `new_with_shared_base` but pre-allocates account/code maps to
    /// `capacity` entries, avoiding rehashing during BAL seeding.
    pub fn new_with_shared_base_and_capacity(
        store: Arc<dyn Database>,
        shared_base: Arc<CacheDB>,
        capacity: usize,
    ) -> Self {
        Self {
            store,
            current_accounts_state: CacheDB::with_capacity_and_hasher(capacity, Default::default()),
            initial_accounts_state: Default::default(),
            dirty_accounts: Vec::new(),
            dirty_storage: Vec::new(),
            dirty_storage_overflowed: false,
            track_dirty_storage: false,
            staged_slot_changes: Default::default(),
            shared_base: Some(shared_base),
            tx_backup: None,
            codes: SeededHashMap::with_capacity_and_hasher(capacity / 4, Default::default()),
            deployed_code_cache: DeployedCodeCache::default(),
            bal_seeded_code_hashes: Default::default(),
            code_metadata: Default::default(),
            bal_recorder: None,
            skip_initial_tracking: true,
            accessed_accounts: None,
            tx_reads: None,
            reads_paused: false,
            tx_touched: None,
            lazy_bal: None,
            parent_storage_meta: Default::default(),
            parent_storage_meta_store: None,
            precompile_moves: None,
            current_accounts_peak_cap: 0,
            codes_peak_cap: 0,
            parent_storage_meta_peak_cap: 0,
            storage_map_pool: StorageMapPool::default(),
        }
    }

    /// Enables BAL recording for EIP-7928.
    /// After enabling, state changes will be recorded during execution.
    pub fn enable_bal_recording(&mut self) {
        self.bal_recorder = Some(BlockAccessListRecorder::new());
    }

    /// Disables BAL recording.
    pub fn disable_bal_recording(&mut self) {
        self.bal_recorder = None;
    }

    /// Sets the current block access index for BAL recording per EIP-7928 spec (uint32).
    /// Call this before each transaction or phase.
    pub fn set_bal_index(&mut self, index: u32) {
        if let Some(recorder) = &mut self.bal_recorder {
            recorder.set_block_access_index(index);
        }
    }

    /// Takes the BAL recorder and builds the final BlockAccessList.
    /// Returns None if recording was not enabled.
    pub fn take_bal(&mut self) -> Option<BlockAccessList> {
        self.bal_recorder.take().map(|recorder| recorder.build())
    }

    /// Returns a mutable reference to the BAL recorder if enabled.
    pub fn bal_recorder_mut(&mut self) -> Option<&mut BlockAccessListRecorder> {
        self.bal_recorder.as_mut()
    }

    /// Only used within Levm Runner, where the accounts already have all the storage pre-loaded, not used in real case scenarios.
    pub fn new_with_account_state(
        store: Arc<dyn Database>,
        current_accounts_state: FxHashMap<Address, Account>,
    ) -> Self {
        let mut codes: SeededHashMap<H256, Code> = Default::default();
        let levm_accounts: CacheDB = current_accounts_state
            .into_iter()
            .map(|(address, account)| {
                let (levm_account, code) = account_to_levm_account(account);
                codes.insert(levm_account.info.code_hash, code);
                (address, levm_account)
            })
            .collect();
        let dirty_accounts: Vec<Address> = levm_accounts
            .iter()
            .filter_map(|(&addr, acc)| (!acc.is_unmodified()).then_some(addr))
            .collect();
        Self {
            store,
            current_accounts_state: levm_accounts.clone(),
            initial_accounts_state: levm_accounts,
            dirty_accounts,
            dirty_storage: Vec::new(),
            dirty_storage_overflowed: false,
            track_dirty_storage: false,
            staged_slot_changes: Default::default(),
            shared_base: None,
            tx_backup: None,
            codes,
            deployed_code_cache: DeployedCodeCache::default(),
            bal_seeded_code_hashes: Default::default(),
            code_metadata: Default::default(),
            bal_recorder: None,
            skip_initial_tracking: false,
            accessed_accounts: None,
            tx_reads: None,
            reads_paused: false,
            tx_touched: None,
            lazy_bal: None,
            parent_storage_meta: Default::default(),
            parent_storage_meta_store: None,
            precompile_moves: None,
            current_accounts_peak_cap: 0,
            codes_peak_cap: 0,
            parent_storage_meta_peak_cap: 0,
            storage_map_pool: StorageMapPool::default(),
        }
    }

    /// Builds (or reuses from the bounded per-tx/per-block cache) a [`Code`] object for newly
    /// deployed runtime bytecode or EIP-7702 delegation bytes.
    #[inline]
    pub fn build_deployed_code(
        &mut self,
        code: &ethrex_common::Bytes,
        crypto: &dyn ethrex_crypto::Crypto,
    ) -> Code {
        self.deployed_code_cache.get_or_build(code, crypto)
    }

    // ================== Account related functions =====================
    /// Loads account
    /// If it's the first time it's loaded store it in `initial_accounts_state` and also cache it in `current_accounts_state` for making changes to it
    fn load_account(&mut self, address: Address) -> Result<&mut LevmAccount, InternalError> {
        self.load_account_inner(address, false)
    }

    fn load_account_for_mut(
        &mut self,
        address: Address,
    ) -> Result<&mut LevmAccount, InternalError> {
        self.load_account_inner(address, true)
    }

    fn load_account_inner(
        &mut self,
        address: Address,
        mark_dirty: bool,
    ) -> Result<&mut LevmAccount, InternalError> {
        let should_record = !self.reads_paused
            && self
                .tx_reads
                .as_ref()
                .is_some_and(|reads| !reads.accounts.contains_key(&address));
        if should_record {
            let account = self.load_account_unrecorded(address, mark_dirty)?;
            let snapshot = AccountSnapshot::of(account);
            if let Some(reads) = self.tx_reads.as_mut() {
                reads.accounts.insert(address, snapshot);
            }
            return self
                .current_accounts_state
                .get_mut(&address)
                .ok_or(InternalError::AccountNotFound);
        }
        self.load_account_unrecorded(address, mark_dirty)
    }

    fn load_account_unrecorded(
        &mut self,
        address: Address,
        mark_dirty: bool,
    ) -> Result<&mut LevmAccount, InternalError> {
        if let Some(tracker) = &mut self.accessed_accounts {
            tracker.insert(address);
        }

        // One lookup on the hot path (every account access of an executing tx lands here). The
        // borrow checker rejects returning the `get_mut` borrow from one branch while the other
        // branches keep using `self`, so the reference goes through a raw pointer. This is the
        // known limitation on conditionally returned borrows (NLL problem case #3); once the
        // Polonius borrow checker ships, the plain `if let` compiles and the `unsafe` can go.
        if let Some(account) = self.current_accounts_state.get_mut(&address) {
            if mark_dirty && account.is_unmodified() {
                self.dirty_accounts.push(address);
            }
            let account: *mut LevmAccount = account;
            // SAFETY: `account` comes from a live `&mut` into `current_accounts_state`, and
            // nothing touches the map before this returns it with the lifetime of `&mut self`.
            #[expect(unsafe_code, reason = "conditional return of a map borrow, see above")]
            return Ok(unsafe { &mut *account });
        }

        // Initial-state fast path.
        //
        // Clone info/flags only, NOT the storage map. The streaming executor drains
        // `current_accounts_state` into `initial_accounts_state` every few txs, so a hot account
        // (token contracts, etc.) is re-faulted here repeatedly with an ever-growing storage map
        // it barely reads. The touched slots are faulted back in lazily by `get_storage_value`,
        // which resolves a `current` miss against `initial` (the committed baseline) before the
        // store — so this stays correct and the diff invariant holds. See `clone_without_storage`.
        //
        // Exception: destroyed-and-recreated accounts must be full-cloned. `get_storage_value`
        // early-returns 0 for `DestroyedModified` *before* the `initial` fallback (an unwritten
        // slot of a destroyed account must read 0, never the stale value in `initial`). With an
        // info-only clone, a committed slot written after recreation — folded into `initial`
        // wholesale by the per-flush drain-back — would also read 0, since the lazy fallback is
        // never reached. Carrying the storage on the clone keeps those committed slots in
        // `current`, where the `account.storage` hit precedes the early-return.
        if let Some(account) = self.initial_accounts_state.get(&address) {
            let clone = match account.status {
                AccountStatus::Destroyed | AccountStatus::DestroyedModified => account.clone(),
                _ => account.clone_without_storage(),
            };
            if mark_dirty || !clone.is_unmodified() {
                self.dirty_accounts.push(address);
            }
            return Ok(self.current_accounts_state.entry(address).or_insert(clone));
        }

        // Lazy-BAL hook: if the cursor finds this address, materialize info from the BAL
        // before consulting `shared_base` or the store.
        //
        // Ordering matters: `shared_base` holds the pre-block snapshot of system-touched
        // addresses, but the canonical pre-state for tx N is the BAL prefix up to its
        // `bal_index` (= system-call effects at idx 0 plus all prior txs). If `shared_base`
        // were consulted first for an address it covers, the BAL overlay would be skipped
        // and tx N would observe stale balance/nonce/code (consensus bug for system-touched
        // predeploys mutated by a prior tx in the same block).
        //
        // We `.take()` the cursor out of `self.lazy_bal` before calling
        // `seed_one_address_info_from_bal`. For partial-coverage accounts (e.g. balance-only
        // change with no nonce/code) the helper calls `db.get_account(addr)` internally to
        // load the base state before overlaying. If `self.lazy_bal` were still `Some(...)`
        // at that point, `get_account` → `load_account` would re-enter this same block and
        // recurse infinitely. Taking the cursor out breaks the cycle: the inner call sees
        // `lazy_bal = None` and falls through to `shared_base`/store. We restore the cursor
        // unconditionally afterward (even on error) so the outer caller still sees it.
        #[cfg(feature = "rayon")]
        {
            let cursor_opt = self.lazy_bal.take();
            let helper_result = if let Some(cursor) = cursor_opt.as_ref() {
                debug_assert!(
                    cursor.bal_index >= 1,
                    "LazyBalCursor bal_index must be >= 1"
                );
                let max_idx = cursor.bal_index.saturating_sub(1);
                if let Some(&acct_idx) = cursor.index.addr_to_idx.get(&address) {
                    Some(
                        seed_one_address_info_from_bal(self, &cursor.bal, acct_idx, max_idx)
                            .map(|_| true),
                    )
                } else {
                    None
                }
            } else {
                None
            };
            // Restore the cursor before propagating any error or returning.
            self.lazy_bal = cursor_opt;
            if let Some(result) = helper_result {
                result.map_err(|e| InternalError::Custom(format!("lazy_bal seed: {e}")))?;
                if let Some(acc) = self.current_accounts_state.get_mut(&address) {
                    if mark_dirty && acc.is_unmodified() {
                        self.dirty_accounts.push(address);
                    }
                    let acc: *mut LevmAccount = acc;
                    #[expect(unsafe_code, reason = "conditional return of a map borrow")]
                    return Ok(unsafe { &mut *acc });
                }
            }
        }

        // Check shared_base (read-only pre-block snapshot) before hitting store.
        if let Some(ref base) = self.shared_base
            && let Some(account) = base.get(&address)
        {
            let account = account.clone();
            if !self.skip_initial_tracking {
                self.initial_accounts_state.insert(address, account.clone());
            }
            if mark_dirty || !account.is_unmodified() {
                self.dirty_accounts.push(address);
            }
            return Ok(self
                .current_accounts_state
                .entry(address)
                .or_insert(account));
        }

        // Store fallback.
        let (state, root_hint) = self.store.get_account_state_with_root_hint(address)?;
        let same_store = self
            .parent_storage_meta_store
            .as_ref()
            .and_then(Weak::upgrade)
            .is_some_and(|s| Arc::ptr_eq(&s, &self.store));
        if !same_store {
            self.parent_storage_meta.clear();
            self.parent_storage_meta_store = Some(Arc::downgrade(&self.store));
        }
        match root_hint {
            Some(hint) => {
                self.parent_storage_meta.insert(address, hint);
            }
            None => {
                self.parent_storage_meta_peak_cap = self
                    .parent_storage_meta_peak_cap
                    .max(self.parent_storage_meta.capacity());
                self.parent_storage_meta.remove(&address);
            }
        }
        let account = LevmAccount::from(state);
        if !self.skip_initial_tracking {
            self.initial_accounts_state.insert(address, account.clone());
        }
        if mark_dirty {
            self.dirty_accounts.push(address);
        }
        Ok(self
            .current_accounts_state
            .entry(address)
            .or_insert(account))
    }

    /// Maximum `(address, key)` entries buffered in `dirty_storage` before compacting or
    /// falling back to a full per-account storage scan for the current flush (~200 KiB cap).
    const MAX_DIRTY_STORAGE_LOG: usize = 4096;

    /// Largest per-account scratch capacity (`dirty_accounts`, `staged_slot_changes`) kept
    /// across streaming flushes; a burst above it frees its buffer instead.
    const MAX_RETAINED_FLUSH_ACCOUNTS: usize = 1024;

    #[inline]
    pub fn pending_dirty_storage_len(&self) -> usize {
        if self.dirty_storage_overflowed {
            Self::MAX_DIRTY_STORAGE_LOG
        } else {
            self.dirty_storage.len()
        }
    }

    /// Opts this database into write-only dirty-slot tracking for streaming
    /// [`Self::get_state_transitions_tx`] flushes. Seeds any already-present non-unmodified
    /// storage entries so enabling after pre-population remains exact.
    pub fn enable_streaming_dirty_storage(&mut self) {
        if self.track_dirty_storage {
            return;
        }
        self.track_dirty_storage = true;
        self.dirty_storage_overflowed = false;
        for (&addr, acc) in &self.current_accounts_state {
            if !acc.is_unmodified() {
                for &key in acc.storage.keys() {
                    if self.dirty_storage.len() >= Self::MAX_DIRTY_STORAGE_LOG {
                        self.dirty_storage.clear();
                        self.dirty_storage_overflowed = true;
                        return;
                    }
                    self.dirty_storage.push((addr, key));
                }
            }
        }
    }

    /// Records that `(address, key)` was mutated in `current_accounts_state` since the last
    /// streaming flush so `get_state_transitions_tx` diffs only written slots. Active only when
    /// streaming dirty-slot tracking has been enabled via [`Self::enable_streaming_dirty_storage`].
    #[inline(always)]
    pub(crate) fn mark_storage_dirty_parts(
        track_dirty_storage: bool,
        dirty_storage_overflowed: &mut bool,
        dirty_storage: &mut Vec<(Address, H256)>,
        address: Address,
        key: H256,
    ) {
        if !track_dirty_storage || *dirty_storage_overflowed {
            return;
        }
        if dirty_storage.last() == Some(&(address, key)) {
            return;
        }
        if dirty_storage.len() >= Self::MAX_DIRTY_STORAGE_LOG {
            dirty_storage.sort_unstable();
            dirty_storage.dedup();
            // Require reclaiming at least half the log so a flush near capacity cannot repeatedly
            // compact on every write; otherwise fall back to scanning account storage for this flush.
            if dirty_storage.len() > Self::MAX_DIRTY_STORAGE_LOG / 2 {
                dirty_storage.clear();
                *dirty_storage_overflowed = true;
                return;
            }
        }
        dirty_storage.push((address, key));
    }

    #[inline(always)]
    pub fn mark_storage_dirty(&mut self, address: Address, key: H256) {
        Self::mark_storage_dirty_parts(
            self.track_dirty_storage,
            &mut self.dirty_storage_overflowed,
            &mut self.dirty_storage,
            address,
            key,
        );
    }

    /// Bulk counterpart to [`Self::mark_storage_dirty`] for applying a pre-grouped set of slot
    /// writes to one account without repeating tracking/overflow checks on every slot.
    #[inline]
    pub fn mark_storage_dirty_keys<I>(&mut self, address: Address, keys: I)
    where
        I: ExactSizeIterator<Item = H256>,
    {
        if !self.track_dirty_storage || self.dirty_storage_overflowed {
            return;
        }
        let add = keys.len();
        if add == 0 {
            return;
        }
        if self.dirty_storage.len().saturating_add(add) > Self::MAX_DIRTY_STORAGE_LOG {
            self.dirty_storage.sort_unstable();
            self.dirty_storage.dedup();
            if self.dirty_storage.len() > Self::MAX_DIRTY_STORAGE_LOG / 2
                || self.dirty_storage.len().saturating_add(add) > Self::MAX_DIRTY_STORAGE_LOG
            {
                self.dirty_storage.clear();
                self.dirty_storage_overflowed = true;
                return;
            }
        }
        self.dirty_storage.reserve(add);
        for key in keys {
            self.dirty_storage.push((address, key));
        }
    }

    /// Inserts an account directly into `current_accounts_state` while keeping dirty
    /// tracking in sync so [`Self::get_state_transitions_tx`] observes non-unmodified entries.
    pub fn insert_current_account(&mut self, address: Address, account: LevmAccount) {
        if !account.is_unmodified() {
            self.dirty_accounts.push(address);
            if self.track_dirty_storage && !self.dirty_storage_overflowed {
                for &key in account.storage.keys() {
                    self.mark_storage_dirty(address, key);
                    if self.dirty_storage_overflowed {
                        break;
                    }
                }
            }
        }
        self.current_accounts_state.insert(address, account);
    }

    /// Gets reference of an account
    pub fn get_account(&mut self, address: Address) -> Result<&LevmAccount, InternalError> {
        Ok(self.load_account(address)?)
    }

    /// Gets mutable reference of an account
    /// Warning: Use directly only if outside of the EVM, otherwise use `vm.get_account_mut` because it contemplates call frame backups.
    pub fn get_account_mut(&mut self, address: Address) -> Result<&mut LevmAccount, InternalError> {
        if let Some(touched) = self.tx_touched.as_mut()
            && touched.accounts.last() != Some(&address)
        {
            touched.accounts.push(address);
        }
        let acc = self.load_account_for_mut(address)?;
        acc.mark_modified();
        Ok(acc)
    }

    /// Evicts a code a reverted frame inserted into the by-hash cache, so a later read of the
    /// same hash goes to the store and is recorded in an execution witness. A code the block
    /// access list provided is kept: the store may not hold code deployed earlier in the block
    /// yet, so the seeded account's reads rely on the cache entry. If the seed ran first, the
    /// frame never tracked the hash, so keeping the entry makes both orderings leave the same
    /// cache.
    #[inline]
    pub(crate) fn evict_reverted_code(&mut self, code_hash: &H256) {
        if !self.bal_seeded_code_hashes.contains(code_hash) {
            self.codes_peak_cap = self.codes_peak_cap.max(self.codes.capacity());
            self.codes.remove(code_hash);
        }
    }

    /// Gets code immutably given the code hash.
    /// Use this only inside of the VM, when we don't surely know if the code is in the cache or not
    /// But e.g. in `get_state_transitions` just do `db.codes.get(code_hash)` because we know for sure code is there.
    pub fn get_code(&mut self, code_hash: H256) -> Result<&Code, InternalError> {
        match self.codes.entry(code_hash) {
            Entry::Occupied(entry) => Ok(entry.into_mut()),
            Entry::Vacant(entry) => {
                let code = self.store.get_account_code(code_hash)?;
                Ok(entry.insert(code))
            }
        }
    }

    /// Shortcut for getting the code when we only have the address of an account and we don't need anything else.
    pub fn get_account_code(&mut self, address: Address) -> Result<&Code, InternalError> {
        let code_hash = self.get_account(address)?.info.code_hash;
        self.get_code(code_hash)
    }

    /// Gets code metadata immutably given the code hash.
    pub fn get_code_metadata(&mut self, code_hash: H256) -> Result<&CodeMetadata, InternalError> {
        match self.code_metadata.entry(code_hash) {
            Entry::Occupied(entry) => Ok(entry.into_mut()),
            Entry::Vacant(entry) => {
                // Answer from the size-only store lookup rather than the bytecode: a
                // contract's code is up to 24KB and lives out-of-line, so materializing it
                // to return a length is the dominant cost of EXTCODESIZE. Code already
                // loaded for another reason answers for free.
                #[expect(clippy::as_conversions, reason = "same sized types (on 64bit)")]
                let length = match self.codes.get(&code_hash) {
                    Some(code) => code.len() as u64,
                    None => self.store.get_code_metadata(code_hash)?.length,
                };

                // Insert into cache and return reference
                Ok(entry.insert(CodeMetadata { length }))
            }
        }
    }

    /// Convenience method to get code length by address (optimized for EXTCODESIZE).
    pub fn get_code_length(&mut self, address: Address) -> Result<usize, InternalError> {
        use ethrex_common::constants::EMPTY_KECCAK_HASH;

        let code_hash = self.get_account(address)?.info.code_hash;
        if code_hash == *EMPTY_KECCAK_HASH {
            return Ok(0);
        }
        let metadata = self.get_code_metadata(code_hash)?;
        #[expect(clippy::as_conversions, reason = "same sized types (on 64bit)")]
        Ok(metadata.length as usize)
    }

    /// Records in `tx_reads`, if that is on, that the transaction uses `address`'s exact
    /// balance.
    pub fn observe_balance(&mut self, address: Address) {
        if !self.reads_paused
            && let Some(reads) = self.tx_reads.as_mut()
        {
            reads.balances.insert(address);
        }
    }

    /// Records in `tx_reads`, if that is on, that a cold-access gas check for `address` ran out
    /// of gas before loading the account (only invoked on the cold OutOfGas error path).
    #[cold]
    pub fn observe_cold_check(&mut self, address: Address) {
        if !self.reads_paused
            && let Some(reads) = self.tx_reads.as_mut()
        {
            reads.cold_checked_addresses.insert(address);
        }
    }

    /// Records in `tx_reads`, if that is on, that a balance affordability check
    /// `current_balance >= required` succeeded for `address`, constraining its initial balance
    /// to at least `before.balance - (current_balance - required)`.
    pub fn observe_balance_at_least(
        &mut self,
        address: Address,
        current_balance: U256,
        required: U256,
    ) {
        if !self.reads_paused
            && let Some(reads) = self.tx_reads.as_mut()
            && let Some(before) = reads.accounts.get(&address)
        {
            let slack = current_balance.saturating_sub(required);
            let needed = before.info.balance.saturating_sub(slack);
            let entry = reads.min_balances.entry(address).or_insert(U256::zero());
            if needed > *entry {
                *entry = needed;
            }
        }
    }

    /// Records in `tx_reads`, if that is on, the maximum positive delta above `address`'s
    /// initial balance reached during execution so replay can guard against `U256` overflow.
    pub fn observe_balance_increase(&mut self, address: Address, new_balance: U256) {
        if !self.reads_paused
            && let Some(reads) = self.tx_reads.as_mut()
            && let Some(before) = reads.accounts.get(&address)
            && new_balance > before.info.balance
        {
            let delta = new_balance.saturating_sub(before.info.balance);
            let entry = reads
                .max_balance_increases
                .entry(address)
                .or_insert(U256::zero());
            if delta > *entry {
                *entry = delta;
            }
        }
    }

    /// Records in `tx_reads`, if that is on, that the transaction uses `address`'s exact
    /// nonce (not only whether it is zero).
    pub fn observe_nonce(&mut self, address: Address) {
        if !self.reads_paused
            && let Some(reads) = self.tx_reads.as_mut()
        {
            reads.nonces.insert(address);
        }
    }

    /// Gets the storage value of an account loaded before, caching it if not already cached,
    /// and records it in `tx_reads` if that is on.
    #[inline(always)]
    pub fn storage_value(&mut self, address: Address, key: H256) -> Result<U256, InternalError> {
        let value = self.storage_value_unrecorded(address, key)?;
        if !self.reads_paused
            && let Some(reads) = self.tx_reads.as_mut()
        {
            reads.slots.entry((address, key)).or_insert(value);
        }
        Ok(value)
    }

    #[inline(always)]
    fn storage_value_unrecorded(
        &mut self,
        address: Address,
        key: H256,
    ) -> Result<U256, InternalError> {
        // When requesting storage of an account we should've previously requested and cached the account
        let Some(account) = self.current_accounts_state.get_mut(&address) else {
            return Err(InternalError::AccountNotFound);
        };
        if let Some(value) = account.storage.get(&key) {
            return Ok(*value);
        }
        // If the account was destroyed and then created then we cannot rely on the DB to obtain storage values
        if account.status == AccountStatus::DestroyedModified {
            return Ok(U256::zero());
        }

        // The BAL cursor and `initial_accounts_state` are fields other than
        // `current_accounts_state`, so `account` stays borrowed across both lookups below, and a
        // hit fills it in without looking it up again.

        // Lazy-BAL hook.
        #[cfg(feature = "rayon")]
        if let Some(value) = self.lazy_bal.as_ref().and_then(|cursor| {
            debug_assert!(
                cursor.bal_index >= 1,
                "LazyBalCursor bal_index must be >= 1"
            );
            let max_idx = cursor.bal_index.saturating_sub(1);
            let &acct_idx = cursor.index.addr_to_idx.get(&address)?;
            seed_one_storage_slot_from_bal(&cursor.bal, &cursor.index, acct_idx, key, max_idx)
        }) {
            ensure_storage_map(&mut account.storage, &mut self.storage_map_pool);
            account.storage.insert(key, value);
            return Ok(value);
        }

        // Resolve against `initial_accounts_state` before the store. With the info-only clone in
        // `load_account`, `current.storage` starts empty on a re-fault, but `initial` holds this
        // slot's committed in-block value (from the per-flush drain-back) — whereas `self.store`
        // only has the stale pre-block value (in-block writes go to the merkleizer, never back to
        // the store). Reading `initial` first returns the committed value and keeps the slot in
        // `initial` (the diff baseline), so the invariant "every key in `current.storage` is also
        // in `initial.storage`" is preserved.
        if let Some(value) = self
            .initial_accounts_state
            .get(&address)
            .and_then(|initial| initial.storage.get(&key))
            .copied()
        {
            ensure_storage_map(&mut account.storage, &mut self.storage_map_pool);
            account.storage.insert(key, value);
            return Ok(value);
        }

        // The store read borrows the whole database, so the account is looked up again after it.
        let value = self.get_value_from_database(address, key)?;

        // Cache-fill only: this is a read-path miss, not a state mutation.
        let account = self
            .current_accounts_state
            .get_mut(&address)
            .ok_or(InternalError::AccountNotFound)?;
        ensure_storage_map(&mut account.storage, &mut self.storage_map_pool);
        account.storage.insert(key, value);

        Ok(value)
    }

    /// Gets storage slot from Database, storing in initial_accounts_state for efficiency when getting AccountUpdates.
    fn get_value_from_database(
        &mut self,
        address: Address,
        key: H256,
    ) -> Result<U256, InternalError> {
        let same_store = self
            .parent_storage_meta_store
            .as_ref()
            .and_then(Weak::upgrade)
            .is_some_and(|s| Arc::ptr_eq(&s, &self.store));
        if !same_store && !self.parent_storage_meta.is_empty() {
            self.parent_storage_meta.clear();
            self.parent_storage_meta_store = None;
        }
        let value = match same_store
            .then(|| self.parent_storage_meta.get(&address).copied())
            .flatten()
        {
            Some((storage_root, hashed_address)) => self.store.get_storage_value_with_root(
                address,
                key,
                storage_root,
                hashed_address,
            )?,
            None => self.store.get_storage_value(address, key)?,
        };
        if self.skip_initial_tracking {
            return Ok(value);
        }
        // Account must already be in initial_accounts_state
        match self.initial_accounts_state.get_mut(&address) {
            Some(account) => {
                ensure_storage_map(&mut account.storage, &mut self.storage_map_pool);
                account.storage.insert(key, value);
            }
            None => {
                // If we are fetching the storage of an account it means that we previously fetched the account from database before.
                return Err(InternalError::msg(
                    "Account not found in InMemoryDB when fetching storage",
                ));
            }
        }
        Ok(value)
    }

    /// Gets the transaction backup, if it exists.
    /// It only works if the `BackupHook` was enabled during the transaction execution.
    pub fn get_tx_backup(&self) -> Result<CallFrameBackup, InternalError> {
        self.tx_backup.clone().ok_or_else(|| {
            InternalError::Custom(
                "Transaction backup not found. Was BackupHook enabled?".to_string(),
            )
        })
    }

    /// Undoes the last transaction by restoring the cache state to the state before the transaction.
    pub fn undo_last_transaction(&mut self) -> Result<(), VMError> {
        let tx_backup = self.get_tx_backup()?;
        restore_cache_state(self, tx_backup)?;
        Ok(())
    }

    pub fn get_state_transitions(&mut self) -> Result<Vec<AccountUpdate>, VMError> {
        // Upper bound: `current_accounts_state` holds every *read* account, while the loop
        // emits only *modified* ones, so on read-heavy blocks this over-reserves. Still a
        // single non-reallocating alloc (never empty — the sender is always modified), which
        // beats the repeated growth of starting from `vec![]`.
        let mut account_updates: Vec<AccountUpdate> =
            Vec::with_capacity(self.current_accounts_state.len());
        for (address, new_state_account) in self.current_accounts_state.iter() {
            if new_state_account.is_unmodified() {
                // Skip processing account that we know wasn't mutably accessed during execution
                continue;
            }
            // In case the account is not in immutable_cache (rare) we search for it in the actual database.
            let initial_state_account =
                self.initial_accounts_state.get(address).ok_or_else(|| {
                    VMError::from(InternalError::Custom(format!(
                        "Failed to get account {address} from immutable cache",
                    )))
                })?;

            let mut acc_info_updated = false;
            let mut storage_updated = false;

            // 1. Account Info has been updated if balance, nonce or bytecode changed.
            if initial_state_account.info.balance != new_state_account.info.balance {
                acc_info_updated = true;
            }

            if initial_state_account.info.nonce != new_state_account.info.nonce {
                acc_info_updated = true;
            }

            let code = if initial_state_account.info.code_hash != new_state_account.info.code_hash {
                acc_info_updated = true;
                if new_state_account.info.code_hash == *ethrex_common::constants::EMPTY_KECCAK_HASH
                {
                    Some(Code::default())
                } else {
                    // code should be in `codes`
                    Some(
                        self.codes
                            .get(&new_state_account.info.code_hash)
                            .cloned()
                            .ok_or_else(|| {
                                VMError::from(InternalError::Custom(format!(
                                    "Failed to get code for account {address}"
                                )))
                            })?,
                    )
                }
            } else {
                None
            };

            // Account will have only its storage removed if it was Destroyed and then modified
            // Edge cases that can make this true:
            //   1. Account was destroyed and created again afterwards.
            //   2. Account was destroyed but then was sent ETH, so it's not going to be completely removed from the trie.
            // A `Destroyed` account may hold slots too: a reverted re-creation puts back
            // the zeros its writes replaced, and those have no old value either.
            let was_destroyed = matches!(
                new_state_account.status,
                AccountStatus::Destroyed | AccountStatus::DestroyedModified
            );
            // Only emit removed_storage if the account actually had storage in the trie.
            // If it didn't (e.g. account was created within the batch), there's nothing to
            // remove, and emitting removed_storage=true would cause a spurious empty
            // account to be inserted into the state trie.
            let removed_storage = was_destroyed && initial_state_account.has_storage;

            // 2. Storage has been updated if the current value is different from the one before execution.
            let mut added_storage: SeededHashMap<_, _> = Default::default();

            for (key, new_value) in &new_state_account.storage {
                let old_value = if !was_destroyed {
                    initial_state_account.storage.get(key).ok_or_else(|| { VMError::from(InternalError::Custom(format!("Failed to get old value from account's initial storage for address: {address:?}. For key: {key:?}")))})?
                } else {
                    // There's not an "old value" if the contract was destroyed and re-created.
                    &ZERO_U256
                };

                if new_value != old_value {
                    added_storage.insert(*key, *new_value);
                    storage_updated = true;
                }
            }

            let info = if acc_info_updated {
                Some(new_state_account.info.clone())
            } else {
                None
            };

            // "At the end of the transaction, any account touched by the execution of that transaction which is now empty SHALL instead become non-existent (i.e. deleted)."
            // ethrex is a post-Merge client, empty accounts have already been pruned from the trie on Mainnet by the Merge (see EIP-161), so we won't have any empty accounts in the trie.
            let was_empty = initial_state_account.is_empty();
            let removed = new_state_account.is_empty() && !was_empty;

            if !removed && !acc_info_updated && !storage_updated && !removed_storage {
                // Account hasn't been updated
                continue;
            }

            let account_update = AccountUpdate {
                address: *address,
                removed,
                info,
                code,
                added_storage,
                removed_storage,
            };

            account_updates.push(account_update);
        }
        self.initial_accounts_state.clear();
        self.current_accounts_state.clear();
        self.parent_storage_meta.clear();
        self.parent_storage_meta_store = None;
        self.dirty_accounts.clear();
        self.dirty_storage.clear();
        self.dirty_storage_overflowed = false;
        self.codes.clear();
        self.deployed_code_cache.clear();
        self.bal_seeded_code_hashes.clear();
        self.code_metadata.clear();
        Ok(account_updates)
    }

    /// Diffs the accounts mutated since the last flush against their baseline, folds the
    /// changes into the baseline, and returns one update per changed account.
    ///
    /// Updates come in the order accounts were first mutated, not sorted by address: each
    /// address appears at most once per flush, and consumers key updates by address.
    pub fn get_state_transitions_tx(&mut self) -> Result<Vec<AccountUpdate>, VMError> {
        if self.dirty_accounts.is_empty() {
            self.dirty_storage.clear();
            self.dirty_storage_overflowed = false;
            return Ok(Vec::new());
        }
        let mut dirty_addresses = std::mem::take(&mut self.dirty_accounts);
        let mut dirty_storage = std::mem::take(&mut self.dirty_storage);
        let dirty_storage_overflowed = std::mem::replace(&mut self.dirty_storage_overflowed, false);
        let use_dirty_storage = self.track_dirty_storage && !dirty_storage_overflowed;
        // Taken out so an error return cannot leave stale entries for the next flush.
        let mut staged_slot_changes = std::mem::take(&mut self.staged_slot_changes);

        // Phase 1 (streaming): diff the written slots in log order, one run of consecutive
        // entries for the same account at a time, instead of sorting the log. A run looks up
        // its account and baseline once; each slot then costs two slot-map probes. Phase 1 only
        // reads: a differing value is staged, and Phase 2 folds it into the baseline once the
        // account passes every check that can fail, so an error leaves the baselines of the
        // accounts not yet emitted untouched. A slot logged twice stages its current value
        // twice. Destroyed accounts are left to the full-storage scan of Phase 2.
        //
        // Phase 1 cannot fail: the log may hold accounts that `dirty_accounts` does not list,
        // which are not flushed. A missing baseline account is skipped and a missing baseline
        // slot is staged as `MissingInitialSlot`; Phase 2 returns the error for either only
        // when it reaches a listed account.
        if use_dirty_storage {
            for run in dirty_storage.chunk_by(|a, b| a.0 == b.0) {
                let Some(&(address, _)) = run.first() else {
                    continue;
                };
                let Some(new_state_account) = self.current_accounts_state.get(&address) else {
                    continue;
                };
                if new_state_account.is_unmodified()
                    || new_state_account.storage.is_empty()
                    || matches!(
                        new_state_account.status,
                        AccountStatus::Destroyed | AccountStatus::DestroyedModified
                    )
                {
                    continue;
                }
                let Some(initial_state_account) = self.initial_accounts_state.get(&address) else {
                    continue;
                };
                if matches!(
                    initial_state_account.status,
                    AccountStatus::Destroyed | AccountStatus::DestroyedModified
                ) {
                    continue;
                }
                for &(_, key) in run {
                    let Some(&new_value) = new_state_account.storage.get(&key) else {
                        continue;
                    };
                    let Some(&old_value) = initial_state_account.storage.get(&key) else {
                        // Overrides any changes staged by an earlier run of this account, and a
                        // later run cannot replace it.
                        staged_slot_changes.insert(address, StagedAccountSlots::MissingInitialSlot);
                        break;
                    };
                    if new_value != old_value
                        && let StagedAccountSlots::Slots(changes) = staged_slot_changes
                            .entry(address)
                            .or_insert_with(|| StagedAccountSlots::Slots(SeededHashMap::default()))
                    {
                        changes.insert(key, new_value);
                    }
                }
            }
        }
        let peak_staged_accounts = staged_slot_changes.len();

        // Phase 2: diff each dirty account. A duplicate address is skipped by the
        // `is_unmodified` check, since its first visit resets or removes the account.
        // `dirty_accounts` repeats an account each time a reverted call frame restores it and a
        // later frame writes it again, so its length can far exceed the number of updates.
        let mut account_updates: Vec<AccountUpdate> = Vec::with_capacity(
            dirty_addresses
                .len()
                .min(self.current_accounts_state.len())
                .min(128),
        );
        for &address in &dirty_addresses {
            let Some(new_state_account) = self.current_accounts_state.get_mut(&address) else {
                continue;
            };
            if new_state_account.is_unmodified() {
                // Reverted back to unmodified; keep resident in `current_accounts_state`.
                continue;
            }
            // Single mutable lookup into the diff baseline avoids a second hash probe when
            // folding modified info/slots back into `initial_accounts_state` below.
            let initial_state_account =
                self.initial_accounts_state
                    .get_mut(&address)
                    .ok_or_else(|| {
                        VMError::from(InternalError::Custom(format!(
                            "Failed to get account {address} from immutable cache",
                        )))
                    })?;

            let mut acc_info_updated = false;
            let mut storage_updated = false;

            // 1. Account Info has been updated if balance, nonce or bytecode changed.
            if initial_state_account.info.balance != new_state_account.info.balance {
                acc_info_updated = true;
            }

            if initial_state_account.info.nonce != new_state_account.info.nonce {
                acc_info_updated = true;
            }

            let code = if initial_state_account.info.code_hash != new_state_account.info.code_hash {
                acc_info_updated = true;
                if new_state_account.info.code_hash == *ethrex_common::constants::EMPTY_KECCAK_HASH
                {
                    Some(Code::default())
                } else {
                    // code should be in `codes`
                    Some(
                        self.codes
                            .get(&new_state_account.info.code_hash)
                            .cloned()
                            .ok_or_else(|| {
                                VMError::from(InternalError::Custom(format!(
                                    "Failed to get code for account {address}"
                                )))
                            })?,
                    )
                }
            } else {
                None
            };

            let baseline_destroyed = matches!(
                initial_state_account.status,
                AccountStatus::Destroyed | AccountStatus::DestroyedModified
            );
            let currently_destroyed = matches!(
                new_state_account.status,
                AccountStatus::Destroyed | AccountStatus::DestroyedModified
            );
            let destroyed_this_batch = currently_destroyed && !baseline_destroyed;
            let removed_storage = destroyed_this_batch && initial_state_account.has_storage;

            // 2. Storage has been updated if the current value is different from the one before execution.
            let mut added_storage: Option<SeededHashMap<H256, U256>> = None;

            if destroyed_this_batch || baseline_destroyed {
                for (key, new_value) in &new_state_account.storage {
                    let old_value = if destroyed_this_batch {
                        ZERO_U256
                    } else {
                        initial_state_account
                            .storage
                            .get(key)
                            .copied()
                            .unwrap_or(ZERO_U256)
                    };

                    if *new_value != old_value {
                        added_storage
                            .get_or_insert_with(SeededHashMap::default)
                            .insert(*key, *new_value);
                        storage_updated = true;
                    }
                }
            } else if use_dirty_storage {
                // Normal non-destroyed account with streaming dirty-slot tracking enabled:
                // Phase 1 already diffed its written slots; fold the changes into the baseline
                // now that the account's lookups have succeeded, or fail on the baseline slot
                // Phase 1 found missing. Slotless accounts (EOAs) never have staged entries, so
                // they skip the probe.
                if !new_state_account.storage.is_empty()
                    && !staged_slot_changes.is_empty()
                    && let Some(staged) = staged_slot_changes.remove(&address)
                {
                    let StagedAccountSlots::Slots(changes) = staged else {
                        return Err(VMError::from(InternalError::Custom(format!(
                            "Failed to get old value from account's initial storage for address: {address}"
                        ))));
                    };
                    for (&key, &value) in &changes {
                        if let Some(slot) = initial_state_account.storage.get_mut(&key) {
                            *slot = value;
                        }
                    }
                    storage_updated = !changes.is_empty();
                    added_storage = Some(changes);
                }
            } else {
                // Non-streaming fallback when `enable_streaming_dirty_storage()` was not called
                // (or `dirty_storage` overflowed): scan cached slots directly and fold differing
                // values into `initial_state_account.storage` in place.
                for (key, new_value) in &new_state_account.storage {
                    let old_value = initial_state_account.storage.get_mut(key).ok_or_else(|| {
                        VMError::from(InternalError::Custom(format!(
                            "Failed to get old value from account's initial storage for address: {address}"
                        )))
                    })?;
                    if *new_value != *old_value {
                        added_storage
                            .get_or_insert_with(SeededHashMap::default)
                            .insert(*key, *new_value);
                        *old_value = *new_value;
                        storage_updated = true;
                    }
                }
            }

            if baseline_destroyed && currently_destroyed {
                for (key, old_value) in &initial_state_account.storage {
                    if !old_value.is_zero() && !new_state_account.storage.contains_key(key) {
                        added_storage
                            .get_or_insert_with(SeededHashMap::default)
                            .insert(*key, ZERO_U256);
                        storage_updated = true;
                    }
                }
            }

            let info = acc_info_updated.then(|| new_state_account.info.clone());

            let was_empty = initial_state_account.is_empty();
            let removed = new_state_account.is_empty() && !was_empty;

            // Cap per-account slots retained in `current_accounts_state` across streaming flushes
            // so wide-scanning contracts do not duplicate large slot maps alongside
            // `initial_accounts_state` (evicted slots still reload from `initial_accounts_state`
            // without disk I/O).
            const MAX_RETAINED_SLOTS_PER_ACCOUNT: usize = 512;

            if !removed && !acc_info_updated && !storage_updated && !removed_storage {
                if !currently_destroyed
                    && !baseline_destroyed
                    && new_state_account.has_storage == initial_state_account.has_storage
                    && new_state_account.exists == initial_state_account.exists
                {
                    // When streaming dirty-slot tracking is enabled, keep read-only slots
                    // resident across flushes up to `MAX_RETAINED_SLOTS_PER_ACCOUNT`; otherwise
                    // drain them (e.g. L2 fee-token calls clone `vm.db`).
                    if !self.track_dirty_storage {
                        new_state_account.storage.clear();
                    } else if new_state_account.storage.len() > MAX_RETAINED_SLOTS_PER_ACCOUNT {
                        // Drop the oversized buffer so wide-scanning contracts do not pin
                        // duplicate map capacity alongside `initial_accounts_state`.
                        new_state_account.storage = Default::default();
                    }
                    new_state_account.status = AccountStatus::Unmodified;
                } else {
                    self.current_accounts_peak_cap = self
                        .current_accounts_peak_cap
                        .max(self.current_accounts_state.capacity());
                    self.current_accounts_state.remove(&address);
                }
                continue;
            }

            if currently_destroyed || baseline_destroyed || removed {
                self.current_accounts_peak_cap = self
                    .current_accounts_peak_cap
                    .max(self.current_accounts_state.capacity());
                if let Some(removed_account) = self.current_accounts_state.remove(&address) {
                    if !matches!(
                        removed_account.status,
                        AccountStatus::Destroyed | AccountStatus::DestroyedModified
                    ) {
                        initial_state_account.info = removed_account.info;
                        initial_state_account.status = AccountStatus::Unmodified;
                        initial_state_account.has_storage = removed_account.has_storage;
                        initial_state_account.exists = removed_account.exists;
                        initial_state_account
                            .storage
                            .extend(removed_account.storage);
                    } else {
                        *initial_state_account = removed_account;
                    }
                }
            } else {
                // Modified slots were already folded into `initial_state_account.storage` in
                // place above; update the baseline header fields and keep `new_state_account`
                // warm in `current_accounts_state` (capped to `MAX_RETAINED_SLOTS_PER_ACCOUNT`
                // when streaming, or cleared when non-streaming so L2 DB clones stay lean).
                if acc_info_updated {
                    initial_state_account.info = new_state_account.info.clone();
                }
                initial_state_account.status = AccountStatus::Unmodified;
                initial_state_account.has_storage = new_state_account.has_storage;
                initial_state_account.exists = new_state_account.exists;
                if !self.track_dirty_storage {
                    new_state_account.storage.clear();
                } else if new_state_account.storage.len() > MAX_RETAINED_SLOTS_PER_ACCOUNT {
                    new_state_account.storage = Default::default();
                }
                new_state_account.status = AccountStatus::Unmodified;
            }

            account_updates.push(AccountUpdate {
                address,
                removed,
                info,
                code,
                added_storage: added_storage.unwrap_or_default(),
                removed_storage,
            });
        }

        // Reuse scratch buffer capacity across flushes (capped to avoid retaining huge spikes).
        dirty_addresses.clear();
        if dirty_addresses.capacity() <= Self::MAX_RETAINED_FLUSH_ACCOUNTS {
            self.dirty_accounts = dirty_addresses;
        }
        dirty_storage.clear();
        if dirty_storage.capacity() <= Self::MAX_DIRTY_STORAGE_LOG {
            self.dirty_storage = dirty_storage;
        }
        // Normalize via `drain()` (resets hashbrown's `growth_left` and clears tombstones from
        // Phase 2's `remove` calls) before inspecting `capacity()`, so it reflects the true
        // bucket count. Any staged changes or missing baseline slots for accounts `dirty_accounts`
        // does not list are dropped here: like every unlisted account, they are not flushed. The
        // table is kept only if neither its peak occupancy nor its capacity went past the cap.
        let _ = staged_slot_changes.drain();
        if peak_staged_accounts <= Self::MAX_RETAINED_FLUSH_ACCOUNTS
            && staged_slot_changes.capacity() <= Self::MAX_RETAINED_FLUSH_ACCOUNTS
        {
            self.staged_slot_changes = staged_slot_changes;
        }

        Ok(account_updates)
    }
}

impl<'a> VM<'a> {
    // ================== Account related functions =====================

    /*
        Each callframe has a CallFrameBackup, which contains:

        - A list with account infos of every account that was modified so far (balance, nonce, bytecode/code hash)
        - A list with a tuple (address, storage) that contains, for every account whose storage was accessed, a hashmap
        of the storage slots that were modified, with their original value.

        On every call frame, at the end one of two things can happen:

        - The transaction succeeds. In this case:
            - The CallFrameBackup of the current callframe has to be merged with the backup of its parent, in the following way:
            For every account that's present in the parent backup, do nothing (i.e. keep the one that's already there).
            For every account that's NOT present in the parent backup but is on the child backup, add the child backup to it.
            Do the same for every individual storage slot.
        - The transaction reverts. In this case:
            - Insert into the cache the value of every account on the CallFrameBackup.
            - Insert into the cache the value of every storage slot in every account on the CallFrameBackup.

    */
    pub fn get_account_mut(&mut self, address: Address) -> Result<&mut LevmAccount, InternalError> {
        if let Some(touched) = self.db.tx_touched.as_mut()
            && touched.accounts.last() != Some(&address)
        {
            touched.accounts.push(address);
        }
        // Single lookup: load once, take backup before mark_modified flips `exists` to true,
        // then mark modified and return the same mutable reference.
        let account = self.db.load_account_for_mut(address)?;
        self.state_journal.record_account(address, account);
        account.mark_modified();
        Ok(account)
    }

    pub fn increase_account_balance(
        &mut self,
        address: Address,
        increase: U256,
    ) -> Result<(), InternalError> {
        if increase.is_zero() {
            return Ok(());
        }
        let account = self.get_account_mut(address)?;

        // Get initial balance BEFORE modification (avoids duplicate lookup)
        let initial_balance = account.info.balance;

        // Modify balance
        account.info.balance = account
            .info
            .balance
            .checked_add(increase)
            .ok_or(InternalError::Overflow)?;
        let new_balance = account.info.balance;
        self.db.observe_balance_increase(address, new_balance);

        // Record initial and changed balance for BAL
        if let Some(recorder) = self.db.bal_recorder.as_mut() {
            recorder.set_initial_balance(address, initial_balance);
            recorder.record_balance_change(address, new_balance);
        }

        Ok(())
    }

    pub fn decrease_account_balance(
        &mut self,
        address: Address,
        decrease: U256,
    ) -> Result<(), InternalError> {
        if decrease.is_zero() {
            return Ok(());
        }
        let account = self.get_account_mut(address)?;

        // Get initial balance BEFORE modification (avoids duplicate lookup)
        let initial_balance = account.info.balance;

        // Modify balance
        account.info.balance = account
            .info
            .balance
            .checked_sub(decrease)
            .ok_or(InternalError::Underflow)?;
        let new_balance = account.info.balance;
        self.db
            .observe_balance_at_least(address, initial_balance, decrease);

        // Record initial and changed balance for BAL
        if let Some(recorder) = self.db.bal_recorder.as_mut() {
            recorder.set_initial_balance(address, initial_balance);
            recorder.record_balance_change(address, new_balance);
        }

        Ok(())
    }

    pub fn transfer(
        &mut self,
        from: Address,
        to: Address,
        value: U256,
    ) -> Result<(), InternalError> {
        if value != U256::zero() {
            self.decrease_account_balance(from, value)?;
            self.increase_account_balance(to, value)?;
        }

        Ok(())
    }

    /// Updates bytecode of given account.
    pub fn update_account_bytecode(
        &mut self,
        address: Address,
        new_bytecode: Code,
    ) -> Result<(), InternalError> {
        // Record code change for BAL
        if let Some(recorder) = self.db.bal_recorder.as_mut() {
            // Capture initial code BEFORE recording the change.
            // This is needed for:
            // 1. Distinguishing CREATE empty code vs delegation clear
            // 2. Net-zero code change detection (e.g., delegate then reset in same tx)
            let current_code_bytes = self
                .db
                .current_accounts_state
                .get(&address)
                .and_then(|account| self.db.codes.get(&account.info.code_hash))
                .map(|c| c.code_bytes())
                .unwrap_or_default();
            let has_code = !current_code_bytes.is_empty();
            recorder.capture_initial_code_presence(address, has_code);
            recorder.set_initial_code(address, current_code_bytes);
            recorder.record_code_change(address, new_bytecode.code_bytes());
        }

        let acc = self.get_account_mut(address)?;
        let code_hash = new_bytecode.hash;
        acc.info.code_hash = new_bytecode.hash;
        if let Entry::Vacant(entry) = self.db.codes.entry(code_hash) {
            entry.insert(new_bytecode);
            // Track the insertion so a frame revert evicts it: a stale entry
            // would serve a later read of the same hash from the cache,
            // hiding the store read from execution-witness recording.
            self.state_journal.record_inserted_code(code_hash);
        }
        Ok(())
    }

    // =================== Nonce related functions ======================
    /// Increments the nonce of the given account.
    /// Per EIP-7928, nonce changes are recorded for:
    /// - EOA senders
    /// - Contracts performing CREATE/CREATE2
    /// - Deployed contracts
    /// - EIP-7702 authorities
    pub fn increment_account_nonce(&mut self, address: Address) -> Result<u64, InternalError> {
        if address != self.env.origin {
            self.db.observe_nonce(address);
        }
        let account = self.get_account_mut(address)?;
        account.info.nonce = account
            .info
            .nonce
            .checked_add(1)
            .ok_or(InternalError::Overflow)?;
        let new_nonce = account.info.nonce;

        // Record nonce change for BAL
        if let Some(recorder) = self.db.bal_recorder.as_mut() {
            recorder.record_nonce_change(address, new_nonce);
        }

        Ok(new_nonce)
    }

    /// SSTORE-specialized storage access path that returns current and original values together.
    /// This keeps the SSTORE hot path tighter by avoiding extra method-level plumbing.
    #[inline(always)]
    pub fn access_storage_slot_for_sstore(
        &mut self,
        address: Address,
        key: H256,
    ) -> Result<(U256, U256, bool), InternalError> {
        // SSTORE pre-image flows transitively through get_storage_value, which consults lazy_bal.
        let current_value = self.get_storage_value(address, key)?;
        let (original_value, storage_slot_was_cold) =
            self.substate
                .access_slot_for_sstore(address, key, current_value);
        Ok((current_value, original_value, storage_slot_was_cold))
    }

    /// Records a storage slot read to BAL after gas checks have passed.
    /// Per EIP-7928: "If pre-state validation fails, the target is never accessed and must not appear in BAL."
    /// This function should be called AFTER the gas check succeeds.
    pub fn record_storage_slot_to_bal(&mut self, address: Address, key: U256) {
        if let Some(recorder) = self.db.bal_recorder.as_mut() {
            recorder.record_storage_read(address, key);
        }
    }

    /// Gets storage value of an account, caching it if not already cached.
    #[inline(always)]
    pub fn get_storage_value(
        &mut self,
        address: Address,
        key: H256,
    ) -> Result<U256, InternalError> {
        self.db.storage_value(address, key)
    }

    /// Updates storage of an account, caching it if not already cached.
    pub fn update_account_storage(
        &mut self,
        address: Address,
        key: H256,
        slot_key: U256,
        new_value: U256,
        current_value: U256,
    ) -> Result<(), InternalError> {
        self.backup_storage_slot(address, key, current_value)?;

        // Record storage change for BAL (EIP-7928).
        // SSTORE that changes the value (new != current) → storage write.
        // SSTORE with same value (new == current) → storage read (no actual mutation).
        if let Some(recorder) = self.db.bal_recorder.as_mut() {
            if new_value != current_value {
                // Record original value before first write. If final value equals original
                // after all tx operations, the slot becomes a read per EIP-7928 net-zero filtering.
                // This captures the value BEFORE the first write in this transaction
                recorder.capture_pre_storage(address, slot_key, current_value);
                // Actual write
                recorder.record_storage_write(address, slot_key, new_value);
            } else {
                // No-op write (post == pre) - record as read per EIP-7928
                recorder.record_storage_read(address, slot_key);
            }
        }

        if let Some(touched) = self.db.tx_touched.as_mut()
            && touched.slots.last() != Some(&(address, key))
        {
            touched.slots.push((address, key));
        }
        let account = self.get_account_mut(address)?;
        if account.storage.capacity() == 0 {
            if let Some(recycled) = self.db.storage_map_pool.0.pop() {
                debug_assert!(recycled.is_empty());
                let acc = self
                    .db
                    .current_accounts_state
                    .get_mut(&address)
                    .ok_or(InternalError::AccountNotFound)?;
                acc.storage = recycled;
                acc.storage.insert(key, new_value);
            } else {
                let acc = self
                    .db
                    .current_accounts_state
                    .get_mut(&address)
                    .ok_or(InternalError::AccountNotFound)?;
                acc.storage.insert(key, new_value);
            }
        } else {
            account.storage.insert(key, new_value);
        }
        self.db.mark_storage_dirty(address, key);
        Ok(())
    }

    #[inline(always)]
    pub fn backup_storage_slot(
        &mut self,
        address: Address,
        key: H256,
        current_value: U256,
    ) -> Result<(), InternalError> {
        self.state_journal.record_slot(address, key, current_value);
        Ok(())
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tx_reads_tests {
    use super::*;
    use crate::errors::DatabaseError;
    use ethrex_common::types::{AccountState, ChainConfig};

    fn holder() -> Address {
        Address::repeat_byte(1)
    }

    /// One account with balance 10, and every slot holding 5.
    struct OneAccount;

    impl Database for OneAccount {
        fn get_account_state(&self, address: Address) -> Result<AccountState, DatabaseError> {
            Ok(if address == holder() {
                AccountState {
                    nonce: 1,
                    balance: U256::from(10),
                    ..Default::default()
                }
            } else {
                AccountState::default()
            })
        }
        fn get_storage_value(&self, _: Address, _: H256) -> Result<U256, DatabaseError> {
            Ok(U256::from(5))
        }
        fn get_block_hash(&self, _: u64) -> Result<H256, DatabaseError> {
            Ok(H256::zero())
        }
        fn get_chain_config(&self) -> Result<ChainConfig, DatabaseError> {
            Ok(ChainConfig::default())
        }
        fn get_account_code(&self, code_hash: H256) -> Result<Code, DatabaseError> {
            Ok(Code::from_bytecode_unchecked(
                bytes::Bytes::new(),
                code_hash,
            ))
        }
        fn get_code_metadata(&self, _: H256) -> Result<CodeMetadata, DatabaseError> {
            Ok(CodeMetadata { length: 0 })
        }
    }

    /// The reads SHALL keep each account and slot as the transaction first found it, even
    /// after it changed them, and SHALL leave out what was read while paused.
    #[test]
    fn reads_keep_what_the_transaction_first_found() {
        let mut db = GeneralizedDatabase::new(Arc::new(OneAccount));
        db.tx_reads = Some(TxReads::default());
        let key = H256::from_low_u64_be(7);

        db.get_account_mut(holder()).unwrap().info.balance = U256::from(20);
        assert_eq!(db.storage_value(holder(), key).unwrap(), U256::from(5));
        db.get_account_mut(holder())
            .unwrap()
            .storage
            .insert(key, U256::from(9));
        assert_eq!(db.storage_value(holder(), key).unwrap(), U256::from(9));
        db.reads_paused = true;
        db.get_account(Address::repeat_byte(2)).unwrap();
        db.reads_paused = false;

        let reads = db.tx_reads.take().unwrap();
        assert_eq!(reads.accounts[&holder()].info.balance, U256::from(10));
        assert_eq!(reads.slots[&(holder(), key)], U256::from(5));
        assert!(!reads.accounts.contains_key(&Address::repeat_byte(2)));
    }

    #[test]
    fn tx_touched_deduplicates_consecutive_account_mutations() {
        let mut db = GeneralizedDatabase::new(Arc::new(OneAccount));
        db.tx_touched = Some(TxTouched::default());
        let other = Address::repeat_byte(2);

        db.get_account_mut(holder()).unwrap();
        db.get_account_mut(holder()).unwrap();
        db.get_account_mut(other).unwrap();
        db.get_account_mut(other).unwrap();
        db.get_account_mut(holder()).unwrap();

        let touched = db.tx_touched.take().unwrap();
        assert_eq!(touched.accounts, vec![holder(), other, holder()]);
    }

    #[test]
    fn streaming_flush_preserves_read_only_slots_and_diffs_only_dirty_writes() {
        let mut db = GeneralizedDatabase::new(Arc::new(OneAccount));
        db.enable_streaming_dirty_storage();
        let read_key = H256::from_low_u64_be(1);
        let write_key = H256::from_low_u64_be(2);

        // Load account and read both slots (value == 5 from OneAccount).
        db.get_account(holder()).unwrap();
        assert_eq!(db.storage_value(holder(), read_key).unwrap(), U256::from(5));
        assert_eq!(
            db.storage_value(holder(), write_key).unwrap(),
            U256::from(5)
        );

        // Mutate only `write_key` to 42.
        db.get_account_mut(holder())
            .unwrap()
            .storage
            .insert(write_key, U256::from(42));
        db.mark_storage_dirty(holder(), write_key);

        let updates = db.get_state_transitions_tx().unwrap();
        assert_eq!(updates.len(), 1);
        assert_eq!(updates[0].added_storage.len(), 1);
        assert_eq!(
            updates[0].added_storage.get(&write_key),
            Some(&U256::from(42))
        );

        // Read-only slot stays warm in `current_accounts_state.storage` across the flush.
        assert_eq!(
            db.current_accounts_state
                .get(&holder())
                .and_then(|a| a.storage.get(&read_key)),
            Some(&U256::from(5))
        );
        // Subsequent write back to original baseline (5) emits the revert diff (42 -> 5).
        db.get_account_mut(holder())
            .unwrap()
            .storage
            .insert(write_key, U256::from(5));
        db.mark_storage_dirty(holder(), write_key);
        let updates2 = db.get_state_transitions_tx().unwrap();
        assert_eq!(updates2.len(), 1);
        assert_eq!(
            updates2[0].added_storage.get(&write_key),
            Some(&U256::from(5))
        );
    }

    #[test]
    fn streaming_flush_dedups_dirty_accounts_and_folds_multi_account_storage_in_place() {
        let mut db = GeneralizedDatabase::new(Arc::new(OneAccount));
        db.enable_streaming_dirty_storage();

        // Empty flush fast path clears stray dirty_storage and returns empty.
        db.dirty_storage.push((holder(), H256::from_low_u64_be(1)));
        assert!(db.get_state_transitions_tx().unwrap().is_empty());
        assert!(db.dirty_storage.is_empty());

        let eoa = Address::repeat_byte(0x02);
        let contract = holder();
        let slot_a = H256::from_low_u64_be(1);
        let slot_b = H256::from_low_u64_be(2);
        let slot_reverted = H256::from_low_u64_be(3);

        // Load EOA + contract slots (baseline == 5 from OneAccount).
        db.get_account(eoa).unwrap();
        db.get_account(contract).unwrap();
        assert_eq!(db.storage_value(contract, slot_a).unwrap(), U256::from(5));
        assert_eq!(db.storage_value(contract, slot_b).unwrap(), U256::from(5));
        assert_eq!(
            db.storage_value(contract, slot_reverted).unwrap(),
            U256::from(5)
        );

        // Mutate EOA balance + contract storage, including duplicate dirty_accounts pushes
        // and a slot written to a new value then reverted back to baseline (5).
        {
            let eoa_acc = db.get_account_mut(eoa).unwrap();
            eoa_acc.info.balance = U256::from(100);
            eoa_acc.mark_modified();
        }
        db.dirty_accounts.push(eoa);
        {
            let c_acc = db.get_account_mut(contract).unwrap();
            c_acc.storage.insert(slot_a, U256::from(11));
            c_acc.storage.insert(slot_b, U256::from(22));
            c_acc.storage.insert(slot_reverted, U256::from(5));
            c_acc.mark_modified();
        }
        db.dirty_accounts.push(contract);
        db.mark_storage_dirty(contract, slot_b);
        db.mark_storage_dirty(contract, slot_a);
        db.mark_storage_dirty(contract, slot_reverted);
        db.mark_storage_dirty(contract, slot_a);

        let updates = db.get_state_transitions_tx().unwrap();
        assert_eq!(updates.len(), 2);
        let c_upd = updates.iter().find(|u| u.address == contract).unwrap();
        assert_eq!(c_upd.added_storage.len(), 2);
        assert_eq!(c_upd.added_storage.get(&slot_a), Some(&U256::from(11)));
        assert_eq!(c_upd.added_storage.get(&slot_b), Some(&U256::from(22)));
        assert!(!c_upd.added_storage.contains_key(&slot_reverted));
        let e_upd = updates.iter().find(|u| u.address == eoa).unwrap();
        assert_eq!(e_upd.info.as_ref().unwrap().balance, U256::from(100));
        assert!(e_upd.added_storage.is_empty());

        // Subsequent flush modifying only `slot_a` to 11 (same as folded baseline) emits nothing;
        // modifying `slot_b` to 33 emits only `slot_b`.
        {
            let c_acc = db.get_account_mut(contract).unwrap();
            c_acc.storage.insert(slot_a, U256::from(11));
            c_acc.storage.insert(slot_b, U256::from(33));
            c_acc.mark_modified();
        }
        db.mark_storage_dirty(contract, slot_a);
        db.mark_storage_dirty(contract, slot_b);
        let updates2 = db.get_state_transitions_tx().unwrap();
        assert_eq!(updates2.len(), 1);
        assert_eq!(updates2[0].added_storage.len(), 1);
        assert_eq!(
            updates2[0].added_storage.get(&slot_b),
            Some(&U256::from(33))
        );
    }

    #[test]
    fn into_caches_for_drop_releases_store_synchronously() {
        use std::sync::atomic::{AtomicBool, Ordering};

        struct SentinelStore {
            dropped: Arc<AtomicBool>,
        }

        impl Drop for SentinelStore {
            fn drop(&mut self) {
                self.dropped.store(true, Ordering::SeqCst);
            }
        }

        impl Database for SentinelStore {
            fn get_account_state(&self, _address: Address) -> Result<AccountState, DatabaseError> {
                Ok(AccountState::default())
            }
            fn get_storage_value(
                &self,
                _address: Address,
                _key: H256,
            ) -> Result<U256, DatabaseError> {
                Ok(U256::from(7))
            }
            fn get_block_hash(&self, _block_number: u64) -> Result<H256, DatabaseError> {
                Ok(H256::zero())
            }
            fn get_chain_config(&self) -> Result<ChainConfig, DatabaseError> {
                Ok(ChainConfig::default())
            }
            fn get_account_code(&self, _code_hash: H256) -> Result<Code, DatabaseError> {
                Ok(Code::default())
            }
            fn get_code_metadata(&self, _code_hash: H256) -> Result<CodeMetadata, DatabaseError> {
                Ok(CodeMetadata { length: 0 })
            }
            fn get_account_state_with_root_hint(
                &self,
                address: Address,
            ) -> Result<(AccountState, Option<crate::db::StorageRootHint>), DatabaseError>
            {
                Ok((
                    self.get_account_state(address)?,
                    Some((H256::repeat_byte(0x11), Some(H256::repeat_byte(0x22)))),
                ))
            }
        }

        let dropped = Arc::new(AtomicBool::new(false));
        let store: Arc<dyn Database> = Arc::new(SentinelStore {
            dropped: Arc::clone(&dropped),
        });
        let mut db = GeneralizedDatabase::new(Arc::clone(&store));
        // Populate both account/storage maps and `parent_storage_meta_store` Weak handle.
        let _ = db.get_account(holder()).unwrap();
        let _ = db
            .storage_value(holder(), H256::from_low_u64_be(1))
            .unwrap();
        assert_eq!(Arc::strong_count(&store), 2);
        assert_eq!(Arc::weak_count(&store), 1);

        let deferred = db.into_caches_for_drop();
        // Keep `store` alive long enough to observe both strong and weak counts drop to 1 / 0
        // (Arc::weak_count reports 0 once strong_count reaches 0 even if Weak handles remained).
        assert_eq!(Arc::strong_count(&store), 1);
        assert_eq!(Arc::weak_count(&store), 0);
        assert!(!dropped.load(Ordering::SeqCst));

        drop(store);
        assert!(
            dropped.load(Ordering::SeqCst),
            "backing store must drop while DeferredDatabaseCaches is still alive"
        );
        assert!(deferred.estimated_bytes() > 0);
        drop(deferred);
    }

    #[test]
    fn deployed_code_cache_dedups_identical_bytecode_and_respects_bounds_and_custom_crypto() {
        use ethrex_common::Bytes;
        use ethrex_crypto::{Crypto, NativeCrypto};

        let mut db = GeneralizedDatabase::new(Arc::new(OneAccount));
        assert!(db.deployed_code_cache.entries.is_empty());

        // Empty bytecode fast-paths to `Code::default()` without populating the cache.
        let empty = db.build_deployed_code(&Bytes::new(), &NativeCrypto);
        assert_eq!(empty, Code::default());
        assert!(db.deployed_code_cache.entries.is_empty());

        // Identical proxy/clone bytecode hits the cache and shares the exact padded Bytes + hash.
        let proxy = Bytes::from_static(&[0x60, 0x2a, 0x60, 0x00, 0x52, 0x5b, 0x00]);
        let first = db.build_deployed_code(&proxy, &NativeCrypto);
        let second = db.build_deployed_code(&proxy, &NativeCrypto);
        assert_eq!(first, second);
        assert_eq!(first, Code::from_bytecode(proxy.clone(), &NativeCrypto));
        assert_eq!(
            first.dispatch_buf().as_ptr(),
            second.dispatch_buf().as_ptr()
        );
        assert_eq!(db.deployed_code_cache.entries.len(), 1);

        // Distinct bytecodes stay bounded by `MAX_ENTRIES` and `MAX_TOTAL_BYTES`.
        for i in 0u8..24 {
            let bc = Bytes::from(vec![0x60, i, 0x5b, 0x00]);
            let built = db.build_deployed_code(&bc, &NativeCrypto);
            assert_eq!(built, Code::from_bytecode(bc, &NativeCrypto));
            assert!(db.deployed_code_cache.entries.len() <= DeployedCodeCache::MAX_ENTRIES);
            assert!(db.deployed_code_cache.total_bytes <= DeployedCodeCache::MAX_TOTAL_BYTES);
        }

        // Oversized bytecode (> MAX_ENTRY_BYTES) bypasses cache admission without evicting
        // existing cached entries.
        let count_before_oversized = db.deployed_code_cache.entries.len();
        let bytes_before_oversized = db.deployed_code_cache.total_bytes;
        let oversized = Bytes::from(vec![0x5b; DeployedCodeCache::MAX_ENTRY_BYTES + 1]);
        let oversized_built = db.build_deployed_code(&oversized, &NativeCrypto);
        assert_eq!(
            oversized_built,
            Code::from_bytecode(oversized, &NativeCrypto)
        );
        assert_eq!(db.deployed_code_cache.entries.len(), count_before_oversized);
        assert_eq!(db.deployed_code_cache.total_bytes, bytes_before_oversized);

        // Large distinct bytecodes (5 * 60 KiB = 300 KiB > 256 KiB MAX_TOTAL_BYTES) trigger
        // byte-budget eviction well below MAX_ENTRIES (16).
        db.deployed_code_cache.clear();
        let mut large_codes = Vec::new();
        for i in 0u8..5 {
            let mut raw = vec![0x5b; 60 * 1024];
            raw[0] = 0x60;
            raw[1] = i;
            let bc = Bytes::from(raw);
            let built = db.build_deployed_code(&bc, &NativeCrypto);
            assert_eq!(built, Code::from_bytecode(bc.clone(), &NativeCrypto));
            assert!(db.deployed_code_cache.total_bytes <= DeployedCodeCache::MAX_TOTAL_BYTES);
            assert!(db.deployed_code_cache.entries.len() <= 4);
            large_codes.push((bc, built));
        }
        // The oldest 60 KiB entry (index 0) was evicted by the 5th insert, while the most recent
        // entry (index 4) hits the cache and shares the exact padded dispatch buffer.
        let hit_recent = db.build_deployed_code(&large_codes[4].0, &NativeCrypto);
        assert_eq!(
            hit_recent.dispatch_buf().as_ptr(),
            large_codes[4].1.dispatch_buf().as_ptr()
        );
        let miss_evicted = db.build_deployed_code(&large_codes[0].0, &NativeCrypto);
        assert_eq!(miss_evicted.hash, large_codes[0].1.hash);
        assert_ne!(
            miss_evicted.dispatch_buf().as_ptr(),
            large_codes[0].1.dispatch_buf().as_ptr()
        );

        // Custom non-native Crypto provider bypasses the cache completely.
        #[derive(Debug)]
        struct CustomHashCrypto;
        impl Crypto for CustomHashCrypto {
            fn keccak256(&self, _input: &[u8]) -> [u8; 32] {
                [0xAA; 32]
            }
        }
        let custom = db.build_deployed_code(&proxy, &CustomHashCrypto);
        assert_eq!(custom.hash, H256::repeat_byte(0xAA));

        // `get_state_transitions` clears the deployed code cache cleanly.
        let _ = db.get_state_transitions().unwrap();
        assert!(db.deployed_code_cache.entries.is_empty());
        assert_eq!(db.deployed_code_cache.total_bytes, 0);
    }

    /// Every account exists with balance 10, nonce 1 and storage in the trie; every slot
    /// holds 5.
    struct Contracts;

    impl Database for Contracts {
        fn get_account_state(&self, _: Address) -> Result<AccountState, DatabaseError> {
            Ok(AccountState {
                nonce: 1,
                balance: U256::from(10),
                storage_root: H256::repeat_byte(0x55),
                ..Default::default()
            })
        }
        fn get_storage_value(&self, _: Address, _: H256) -> Result<U256, DatabaseError> {
            Ok(U256::from(5))
        }
        fn get_block_hash(&self, _: u64) -> Result<H256, DatabaseError> {
            Ok(H256::zero())
        }
        fn get_chain_config(&self) -> Result<ChainConfig, DatabaseError> {
            Ok(ChainConfig::default())
        }
        fn get_account_code(&self, code_hash: H256) -> Result<Code, DatabaseError> {
            Ok(Code::from_bytecode_unchecked(
                bytes::Bytes::new(),
                code_hash,
            ))
        }
        fn get_code_metadata(&self, _: H256) -> Result<CodeMetadata, DatabaseError> {
            Ok(CodeMetadata { length: 0 })
        }
    }

    /// Writes `value` to `slot` of `address` the way execution does: the slot is read first
    /// (so its baseline is cached), then written through `get_account_mut` and logged.
    fn write_slot(db: &mut GeneralizedDatabase, address: Address, slot: u64, value: u64) {
        let key = H256::from_low_u64_be(slot);
        db.get_account(address).unwrap();
        db.storage_value(address, key).unwrap();
        db.get_account_mut(address)
            .unwrap()
            .storage
            .insert(key, U256::from(value));
        db.mark_storage_dirty(address, key);
    }

    fn sorted_by_address(mut updates: Vec<AccountUpdate>) -> Vec<AccountUpdate> {
        updates.sort_by_key(|update| update.address);
        updates
    }

    fn slots(pairs: &[(u64, u64)]) -> SeededHashMap<H256, U256> {
        pairs
            .iter()
            .map(|&(slot, value)| (H256::from_low_u64_be(slot), U256::from(value)))
            .collect()
    }

    fn update_of(updates: &[AccountUpdate], address: Address) -> &AccountUpdate {
        updates
            .iter()
            .find(|update| update.address == address)
            .unwrap()
    }

    /// The streaming flush SHALL emit exactly what the full-storage scan emits, flush after
    /// flush, with the log holding interleaved runs of several contracts, repeated slots,
    /// writes back to the baseline, and repeated `dirty_accounts` entries.
    #[test]
    fn streaming_flush_matches_full_storage_scan() {
        let mut streaming = GeneralizedDatabase::new(Arc::new(Contracts));
        streaming.enable_streaming_dirty_storage();
        let mut scanning = GeneralizedDatabase::new(Arc::new(Contracts));
        let a = Address::repeat_byte(0xa1);
        let b = Address::repeat_byte(0xb2);
        let c = Address::repeat_byte(0xc3);
        let windows: [&[(Address, u64, u64)]; 3] = [
            // Runs a, b, a, c, b, a, c; slot a/1 logged twice with a new value in between;
            // b/1 logged twice with the same value; a/3 and c/1 written back to 5.
            &[
                (a, 1, 11),
                (a, 2, 12),
                (b, 1, 21),
                (a, 1, 13),
                (c, 1, 5),
                (b, 1, 21),
                (a, 3, 5),
                (c, 2, 9),
            ],
            // Rewrites the folded baseline of a/1 (no change), then reverts a/1 and b/1 to 5.
            &[(a, 1, 13), (b, 2, 22), (a, 1, 5), (b, 1, 5)],
            // c/2 leaves its folded baseline and comes back within the window.
            &[(c, 2, 10), (c, 2, 9)],
        ];
        let mut emitted = Vec::new();
        for window in windows {
            for &(address, slot, value) in window {
                write_slot(&mut streaming, address, slot, value);
                write_slot(&mut scanning, address, slot, value);
            }
            streaming.dirty_accounts.push(a);
            scanning.dirty_accounts.push(a);
            let streamed = sorted_by_address(streaming.get_state_transitions_tx().unwrap());
            let scanned = sorted_by_address(scanning.get_state_transitions_tx().unwrap());
            assert_eq!(streamed, scanned);
            emitted.push(streamed);
        }

        let first = &emitted[0];
        assert_eq!(first.len(), 3);
        assert_eq!(
            update_of(first, a).added_storage,
            slots(&[(1, 13), (2, 12)])
        );
        assert_eq!(update_of(first, b).added_storage, slots(&[(1, 21)]));
        assert_eq!(update_of(first, c).added_storage, slots(&[(2, 9)]));
        assert!(first.iter().all(|update| update.info.is_none()));
        let second = &emitted[1];
        assert_eq!(second.len(), 2);
        assert_eq!(update_of(second, a).added_storage, slots(&[(1, 5)]));
        assert_eq!(
            update_of(second, b).added_storage,
            slots(&[(1, 5), (2, 22)])
        );
        assert!(emitted[2].is_empty());
    }

    /// Destroyed accounts SHALL keep the full-storage diff (old values read as zero, or taken
    /// from a destroyed baseline), even though their written slots are in the log.
    #[test]
    fn streaming_flush_leaves_destroyed_accounts_to_the_full_scan() {
        let mut streaming = GeneralizedDatabase::new(Arc::new(Contracts));
        streaming.enable_streaming_dirty_storage();
        let mut scanning = GeneralizedDatabase::new(Arc::new(Contracts));
        let destroyed = Address::repeat_byte(0xd4);
        let other = Address::repeat_byte(0xe5);

        let mut emitted = Vec::new();
        for db in [&mut streaming, &mut scanning] {
            let mut flushes = Vec::new();
            write_slot(db, destroyed, 1, 11);
            write_slot(db, destroyed, 2, 12);
            flushes.push(sorted_by_address(db.get_state_transitions_tx().unwrap()));

            // Destroyed and recreated in one window, with writes before and after.
            write_slot(db, other, 1, 31);
            {
                let account = db.get_account_mut(destroyed).unwrap();
                account.storage.clear();
                account.has_storage = false;
                account.mark_destroyed();
                account.mark_modified();
            }
            write_slot(db, destroyed, 3, 33);
            write_slot(db, destroyed, 1, 0);
            write_slot(db, other, 2, 32);
            flushes.push(sorted_by_address(db.get_state_transitions_tx().unwrap()));

            // Written again on its destroyed baseline: slot 3 changes, slot 4 is new.
            write_slot(db, destroyed, 3, 34);
            write_slot(db, destroyed, 4, 44);
            flushes.push(sorted_by_address(db.get_state_transitions_tx().unwrap()));

            // A resident account no longer flagged destroyed, over a destroyed baseline that
            // lacks the written slot: still diffed by the full scan, against zero.
            write_slot(db, destroyed, 5, 55);
            db.current_accounts_state
                .get_mut(&destroyed)
                .unwrap()
                .status = AccountStatus::Modified;
            flushes.push(sorted_by_address(db.get_state_transitions_tx().unwrap()));
            emitted.push(flushes);
        }
        assert_eq!(emitted[0], emitted[1]);

        let recreated = update_of(&emitted[0][1], destroyed);
        assert!(recreated.removed_storage);
        assert_eq!(recreated.added_storage, slots(&[(3, 33)]));
        assert_eq!(
            update_of(&emitted[0][1], other).added_storage,
            slots(&[(1, 31), (2, 32)])
        );
        let rewritten = update_of(&emitted[0][2], destroyed);
        assert!(!rewritten.removed_storage);
        assert_eq!(rewritten.added_storage, slots(&[(3, 34), (4, 44)]));
        assert_eq!(
            update_of(&emitted[0][3], destroyed).added_storage,
            slots(&[(5, 55)])
        );
    }

    /// A flush that fails on an account SHALL leave the storage baseline of that account and of
    /// every account after it untouched and nothing staged, so the writes are still diffed when
    /// registered again; an account's interleaved runs SHALL then be emitted in one update.
    #[test]
    fn streaming_flush_error_leaves_unreached_baselines_untouched() {
        let mut db = GeneralizedDatabase::new(Arc::new(Contracts));
        db.enable_streaming_dirty_storage();
        let failing = Address::repeat_byte(0xf6);
        let later = Address::repeat_byte(0x07);
        // Runs failing, later, failing, later.
        let writes = [
            (failing, 1, 11),
            (later, 1, 21),
            (failing, 2, 12),
            (later, 2, 22),
        ];
        for (address, slot, value) in writes {
            write_slot(&mut db, address, slot, value);
        }
        assert_eq!(db.dirty_accounts, vec![failing, later]);

        // A changed code hash whose code is not cached fails the flush on `failing`.
        let code_hash = db.current_accounts_state[&failing].info.code_hash;
        db.current_accounts_state
            .get_mut(&failing)
            .unwrap()
            .info
            .code_hash = H256::repeat_byte(0xcc);
        let err = db.get_state_transitions_tx().unwrap_err();
        assert!(
            matches!(&err, VMError::Internal(internal)
                if matches!(&**internal, InternalError::Custom(msg) if msg.contains("Failed to get code"))),
            "{err:?}"
        );
        for address in [failing, later] {
            assert_eq!(
                db.initial_accounts_state[&address].storage,
                slots(&[(1, 5), (2, 5)])
            );
        }
        assert!(db.staged_slot_changes.is_empty());

        db.current_accounts_state
            .get_mut(&failing)
            .unwrap()
            .info
            .code_hash = code_hash;
        db.dirty_accounts.extend([failing, later]);
        for (address, slot, _) in writes {
            db.mark_storage_dirty(address, H256::from_low_u64_be(slot));
        }
        let updates = db.get_state_transitions_tx().unwrap();
        assert_eq!(updates.len(), 2);
        assert_eq!(
            update_of(&updates, failing).added_storage,
            slots(&[(1, 11), (2, 12)])
        );
        assert_eq!(
            update_of(&updates, later).added_storage,
            slots(&[(1, 21), (2, 22)])
        );
        assert_eq!(
            db.initial_accounts_state[&failing].storage,
            slots(&[(1, 11), (2, 12)])
        );
        assert_eq!(
            db.initial_accounts_state[&later].storage,
            slots(&[(1, 21), (2, 22)])
        );
    }

    /// Writes `value` to `slot` of `address` without reading the slot first, so its baseline
    /// holds no value for it.
    fn write_unread_slot(db: &mut GeneralizedDatabase, address: Address, slot: u64, value: u64) {
        let key = H256::from_low_u64_be(slot);
        db.get_account_mut(address)
            .unwrap()
            .storage
            .insert(key, U256::from(value));
        db.mark_storage_dirty(address, key);
    }

    fn assert_internal_error(result: Result<Vec<AccountUpdate>, VMError>, expected: &str) {
        let err = result.unwrap_err();
        assert!(
            matches!(&err, VMError::Internal(internal)
                if matches!(&**internal, InternalError::Custom(msg) if msg == expected)),
            "{err:?}"
        );
    }

    /// A flush SHALL ignore a logged account that `dirty_accounts` does not list, even one whose
    /// baseline, or a baseline slot of a written slot, is missing, and flush the listed accounts.
    /// A listed account SHALL still fail the flush with the per-account pass's error, also when
    /// another run of its writes staged changes before or after the missing slot.
    #[test]
    fn streaming_flush_fails_only_on_listed_accounts_missing_a_baseline() {
        let listed = Address::repeat_byte(0x1a);
        let no_baseline = Address::repeat_byte(0x2b);
        let no_baseline_slot = Address::repeat_byte(0x3c);

        let mut db = GeneralizedDatabase::new(Arc::new(Contracts));
        db.enable_streaming_dirty_storage();
        write_slot(&mut db, no_baseline, 1, 11);
        db.initial_accounts_state.remove(&no_baseline);
        write_unread_slot(&mut db, no_baseline_slot, 1, 21);
        write_slot(&mut db, listed, 1, 31);
        db.dirty_accounts.retain(|&address| address == listed);
        let updates = db.get_state_transitions_tx().unwrap();
        assert_eq!(updates.len(), 1);
        assert_eq!(update_of(&updates, listed).added_storage, slots(&[(1, 31)]));
        assert!(db.staged_slot_changes.is_empty());
        for unlisted in [no_baseline, no_baseline_slot] {
            assert!(!db.current_accounts_state[&unlisted].is_unmodified());
        }

        // Runs listed, other, listed, other, listed; only the second run of `listed` writes a
        // slot missing from its baseline.
        let other = Address::repeat_byte(0x4d);
        let mut db = GeneralizedDatabase::new(Arc::new(Contracts));
        db.enable_streaming_dirty_storage();
        write_slot(&mut db, listed, 1, 31);
        write_slot(&mut db, other, 1, 41);
        write_unread_slot(&mut db, listed, 2, 32);
        write_slot(&mut db, other, 2, 42);
        write_slot(&mut db, listed, 3, 33);
        assert_internal_error(
            db.get_state_transitions_tx(),
            &format!(
                "Failed to get old value from account's initial storage for address: {listed}"
            ),
        );
        assert!(db.staged_slot_changes.is_empty());

        let mut db = GeneralizedDatabase::new(Arc::new(Contracts));
        db.enable_streaming_dirty_storage();
        write_slot(&mut db, listed, 1, 31);
        db.initial_accounts_state.remove(&listed);
        assert_internal_error(
            db.get_state_transitions_tx(),
            &format!("Failed to get account {listed} from immutable cache"),
        );
    }

    /// An account that reverted call frames restore and later frames write again is listed in
    /// `dirty_accounts` once per write; a flush SHALL not reserve room for an update per entry.
    #[test]
    fn flush_bounds_the_update_reservation() {
        let mut db = GeneralizedDatabase::new(Arc::new(Contracts));
        db.enable_streaming_dirty_storage();
        for resident in (0x3_0000..0x3_0100).map(Address::from_low_u64_be) {
            db.get_account(resident).unwrap();
        }
        let contract = Address::repeat_byte(0x0c);
        write_slot(&mut db, contract, 1, 11);
        db.dirty_accounts
            .extend(std::iter::repeat_n(contract, 10_000));

        let updates = db.get_state_transitions_tx().unwrap();
        assert_eq!(updates.len(), 1);
        assert!(updates.capacity() <= 128, "{}", updates.capacity());
    }

    /// Flushes SHALL reuse the `dirty_accounts`, `dirty_storage` and staging allocations, and
    /// SHALL free a per-account buffer that a burst grew past the retention cap.
    #[test]
    fn streaming_flush_reuses_scratch_buffers_up_to_a_cap() {
        let mut db = GeneralizedDatabase::new(Arc::new(Contracts));
        db.enable_streaming_dirty_storage();
        let contracts: Vec<Address> = (0x1_0001..=0x1_0008)
            .map(Address::from_low_u64_be)
            .collect();

        for (value, &contract) in (100..).zip(&contracts) {
            write_slot(&mut db, contract, 1, value);
        }
        assert_eq!(db.get_state_transitions_tx().unwrap().len(), 8);
        assert!(db.dirty_accounts.is_empty() && db.dirty_accounts.capacity() >= 8);
        assert!(db.dirty_storage.is_empty() && db.dirty_storage.capacity() >= 8);
        assert!(db.staged_slot_changes.is_empty() && db.staged_slot_changes.capacity() >= 8);
        let accounts_buffer = db.dirty_accounts.as_ptr();
        let storage_buffer = db.dirty_storage.as_ptr();
        let staging_capacity = db.staged_slot_changes.capacity();

        for (value, &contract) in (200..).zip(&contracts) {
            write_slot(&mut db, contract, 1, value);
        }
        assert_eq!(db.get_state_transitions_tx().unwrap().len(), 8);
        assert_eq!(db.dirty_accounts.as_ptr(), accounts_buffer);
        assert_eq!(db.dirty_storage.as_ptr(), storage_buffer);
        assert_eq!(db.staged_slot_changes.capacity(), staging_capacity);

        let burst = GeneralizedDatabase::MAX_RETAINED_FLUSH_ACCOUNTS + 1;
        for contract in (0x2_0000..).take(burst).map(Address::from_low_u64_be) {
            write_slot(&mut db, contract, 1, 7);
        }
        assert_eq!(db.get_state_transitions_tx().unwrap().len(), burst);
        assert_eq!(db.dirty_accounts.capacity(), 0);
        assert_eq!(db.staged_slot_changes.capacity(), 0);
        assert!(db.dirty_storage.capacity() <= GeneralizedDatabase::MAX_DIRTY_STORAGE_LOG);
    }

    /// `new_pooled` + `get_state_transitions_tx` + `into_caches_for_drop` + `recycle_or_drop`
    /// SHALL leave `staged_slot_changes` empty and never leak state across recycled instances;
    /// the recycled storage maps SHALL be harvested into `storage_map_pool` and consumed by the
    /// second DB, and a slot written with a value that matches db1's folded baseline SHALL
    /// still appear as a change against db2's own store.
    #[test]
    fn recycled_gen_db_staged_slot_changes_never_leak() {
        let _guard = TEST_GEN_DB_RECYCLER_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Ok(mut pool) = gen_db_recycler().lock() {
            pool.clear();
        }

        struct SlotStore(U256);

        impl Database for SlotStore {
            fn get_account_state(&self, _: Address) -> Result<AccountState, DatabaseError> {
                Ok(AccountState {
                    nonce: 1,
                    balance: U256::from(10),
                    storage_root: H256::repeat_byte(0x55),
                    ..Default::default()
                })
            }
            fn get_storage_value(&self, _: Address, _: H256) -> Result<U256, DatabaseError> {
                Ok(self.0)
            }
            fn get_block_hash(&self, _: u64) -> Result<H256, DatabaseError> {
                Ok(H256::zero())
            }
            fn get_chain_config(&self) -> Result<ChainConfig, DatabaseError> {
                Ok(ChainConfig::default())
            }
            fn get_account_code(&self, code_hash: H256) -> Result<Code, DatabaseError> {
                Ok(Code::from_bytecode_unchecked(
                    bytes::Bytes::new(),
                    code_hash,
                ))
            }
            fn get_code_metadata(&self, _: H256) -> Result<CodeMetadata, DatabaseError> {
                Ok(CodeMetadata { length: 0 })
            }
        }

        let a = Address::repeat_byte(0xaa);
        let mut db = GeneralizedDatabase::new_pooled(Arc::new(SlotStore(U256::from(5))));
        assert!(db.staged_slot_changes.is_empty());
        db.enable_streaming_dirty_storage();
        for slot in 1..=5 {
            write_slot(&mut db, a, slot, 100 + slot);
        }
        let updates = db.get_state_transitions_tx().unwrap();
        assert_eq!(updates.len(), 1);
        assert!(db.staged_slot_changes.is_empty());

        let deferred = db.into_caches_for_drop();
        deferred.recycle_or_drop();

        let mut db2 = GeneralizedDatabase::new_pooled(Arc::new(SlotStore(U256::from(99))));
        assert!(db2.staged_slot_changes.is_empty());
        assert!(
            !db2.storage_map_pool.0.is_empty(),
            "cleared LevmAccount.storage maps must be harvested into storage_map_pool"
        );
        assert!(db2.storage_map_pool.0.iter().all(SeededHashMap::is_empty));

        db2.enable_streaming_dirty_storage();
        let before_pool_len = db2.storage_map_pool.0.len();
        db2.get_account(a).unwrap();
        let val = db2.storage_value(a, H256::from_low_u64_be(1)).unwrap();
        assert_eq!(
            val,
            U256::from(99),
            "db2 must read its own store, not db1's folded baseline"
        );
        assert!(
            db2.storage_map_pool.0.len() < before_pool_len,
            "first storage access must pop recycled maps from storage_map_pool"
        );

        write_slot(&mut db2, a, 1, 101);
        let updates2 = db2.get_state_transitions_tx().unwrap();
        assert_eq!(updates2.len(), 1);
        assert_eq!(
            update_of(&updates2, a).added_storage,
            slots(&[(1, 101)]),
            "db1's folded baseline must not leak: writing 101 over store value 99 must be a change"
        );
        assert!(db2.staged_slot_changes.is_empty());
    }

    #[test]
    fn pending_dirty_storage_len_normal() {
        let mut db = GeneralizedDatabase::new(Arc::new(OneAccount));
        db.track_dirty_storage = true;
        assert_eq!(db.pending_dirty_storage_len(), 0);

        let addr = holder();
        db.dirty_storage.push((addr, H256::from_low_u64_be(1)));
        db.dirty_storage.push((addr, H256::from_low_u64_be(2)));
        assert_eq!(db.pending_dirty_storage_len(), 2);
    }

    #[test]
    fn pending_dirty_storage_len_deduplicated() {
        let mut db = GeneralizedDatabase::new(Arc::new(OneAccount));
        db.track_dirty_storage = true;

        let addr = holder();
        let slot = H256::from_low_u64_be(42);
        db.dirty_storage.push((addr, slot));
        db.dirty_storage.push((addr, slot));
        assert_eq!(db.pending_dirty_storage_len(), 2);
    }

    #[test]
    fn pending_dirty_storage_len_overflowed() {
        let mut db = GeneralizedDatabase::new(Arc::new(OneAccount));
        db.track_dirty_storage = true;
        db.dirty_storage_overflowed = true;
        db.dirty_storage.clear();
        assert_eq!(
            db.pending_dirty_storage_len(),
            GeneralizedDatabase::MAX_DIRTY_STORAGE_LOG
        );
    }

    static TEST_GEN_DB_RECYCLER_LOCK: Mutex<()> = Mutex::new(());

    #[test]
    fn recycled_gen_db_zero_state_leakage_and_storage_map_reuse() {
        let _guard = TEST_GEN_DB_RECYCLER_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        // Drain any leftover shells from unrelated tests.
        if let Ok(mut pool) = gen_db_recycler().lock() {
            pool.clear();
        }

        let store_dropped = Arc::new(std::sync::atomic::AtomicBool::new(false));
        struct DropTrackingStore {
            dropped: Arc<std::sync::atomic::AtomicBool>,
            slot_value: U256,
        }
        impl Drop for DropTrackingStore {
            fn drop(&mut self) {
                self.dropped
                    .store(true, std::sync::atomic::Ordering::SeqCst);
            }
        }
        impl Database for DropTrackingStore {
            fn get_account_state(&self, _addr: Address) -> Result<AccountState, DatabaseError> {
                Ok(AccountState {
                    nonce: 7,
                    balance: U256::from(1234),
                    storage_root: H256::repeat_byte(0x11),
                    code_hash: *ethrex_common::constants::EMPTY_KECCAK_HASH,
                })
            }
            fn get_storage_value(&self, _addr: Address, _key: H256) -> Result<U256, DatabaseError> {
                Ok(self.slot_value)
            }
            fn get_block_hash(&self, _block_number: u64) -> Result<H256, DatabaseError> {
                Ok(H256::zero())
            }
            fn get_chain_config(&self) -> Result<ChainConfig, DatabaseError> {
                Ok(ChainConfig::default())
            }
            fn get_account_code(&self, _code_hash: H256) -> Result<Code, DatabaseError> {
                Ok(Code::default())
            }
            fn get_code_metadata(&self, _code_hash: H256) -> Result<CodeMetadata, DatabaseError> {
                Ok(CodeMetadata { length: 0 })
            }
        }

        let store1 = Arc::new(DropTrackingStore {
            dropped: Arc::clone(&store_dropped),
            slot_value: U256::from(0xDEAD),
        });
        let mut db1 = GeneralizedDatabase::new_pooled(store1);
        let addr1 = Address::from_low_u64_be(0x101);
        let _ = db1.get_account(addr1).unwrap();
        for i in 0..16u64 {
            let slot = H256::from_low_u64_be(i);
            let val = db1.storage_value(addr1, slot).unwrap();
            assert_eq!(val, U256::from(0xDEAD));
        }
        db1.dirty_accounts.push(addr1);
        db1.dirty_storage.push((addr1, H256::from_low_u64_be(1)));
        db1.codes.insert(H256::repeat_byte(0x22), Code::default());
        db1.parent_storage_meta
            .insert(addr1, (H256::repeat_byte(0x33), None));

        let deferred = db1.into_caches_for_drop();
        assert!(
            store_dropped.load(std::sync::atomic::Ordering::SeqCst),
            "backing store must drop synchronously before recycle_or_drop"
        );
        deferred.recycle_or_drop();

        // Pop for a completely different block/store: zero stale entries must leak.
        let store2 = Arc::new(DropTrackingStore {
            dropped: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            slot_value: U256::from(0xBEEF),
        });
        let mut db2 = GeneralizedDatabase::new_pooled(store2);
        assert!(db2.current_accounts_state.is_empty());
        assert!(db2.initial_accounts_state.is_empty());
        assert!(db2.dirty_accounts.is_empty());
        assert!(db2.dirty_storage.is_empty());
        assert!(db2.codes.is_empty());
        assert!(db2.parent_storage_meta.is_empty());
        assert!(db2.parent_storage_meta_store.is_none());
        assert!(db2.current_accounts_state.capacity() > 0);
        assert!(
            !db2.storage_map_pool.0.is_empty(),
            "cleared LevmAccount.storage maps must be harvested into storage_map_pool"
        );
        assert!(db2.storage_map_pool.0.iter().all(SeededHashMap::is_empty));
        // Cloning must not duplicate idle pooled storage maps.
        let cloned = db2.clone();
        assert!(cloned.storage_map_pool.0.is_empty());

        // Reading the same address/slot must observe store2's value, never store1's.
        let before_pool_len = db2.storage_map_pool.0.len();
        let _ = db2.get_account(addr1).unwrap();
        let val2 = db2.storage_value(addr1, H256::from_low_u64_be(0)).unwrap();
        assert_eq!(val2, U256::from(0xBEEF));
        assert!(
            db2.storage_map_pool.0.len() < before_pool_len,
            "first storage access must pop recycled maps from storage_map_pool"
        );
    }

    #[test]
    fn recycled_gen_db_drops_oversized_buffers_and_enforces_slot_cap() {
        let _guard = TEST_GEN_DB_RECYCLER_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Ok(mut pool) = gen_db_recycler().lock() {
            pool.clear();
        }

        // Oversized containers from an outlier block must be dropped, never pinned.
        let mut outlier = GeneralizedDatabase::new(Arc::new(OneAccount));
        outlier
            .current_accounts_state
            .reserve(MAX_RECYCLED_ACCOUNTS_CAP.saturating_add(512));
        outlier
            .dirty_storage
            .reserve(MAX_RECYCLED_DIRTY_STORAGE_CAP.saturating_add(512));
        let mut huge_acc = LevmAccount::default();
        huge_acc
            .storage
            .reserve(MAX_POOLED_STORAGE_MAP_CAP.saturating_add(128));
        outlier
            .current_accounts_state
            .insert(Address::from_low_u64_be(1), huge_acc);
        outlier.codes.reserve(32);

        outlier.into_caches_for_drop().recycle_or_drop();

        let reused = GeneralizedDatabase::new_pooled(Arc::new(OneAccount));
        assert_eq!(
            reused.current_accounts_state.capacity(),
            0,
            "oversized current_accounts_state must be dropped"
        );
        assert_eq!(
            reused.dirty_storage.capacity(),
            0,
            "oversized dirty_storage must be dropped"
        );
        assert!(
            reused.storage_map_pool.0.is_empty(),
            "oversized LevmAccount.storage map must not enter storage_map_pool"
        );
        assert!(
            reused.codes.capacity() >= 32,
            "normal-sized maps in the same shell still recycle"
        );

        // Enforce strict global slot bound (`MAX_RECYCLED_DB_CACHES`).
        for _ in 0..MAX_RECYCLED_DB_CACHES.saturating_add(4) {
            let db = GeneralizedDatabase::new(Arc::new(OneAccount));
            db.into_caches_for_drop().recycle_or_drop();
        }
        let retained = gen_db_recycler()
            .lock()
            .map(|g| g.len())
            .unwrap_or(usize::MAX);
        assert_eq!(retained, MAX_RECYCLED_DB_CACHES);
    }

    #[test]
    fn recycled_gen_db_drops_tombstoned_delete_to_empty_tables_and_preserves_byte_estimate() {
        let _guard = TEST_GEN_DB_RECYCLER_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Ok(mut pool) = gen_db_recycler().lock() {
            pool.clear();
        }

        let mut db = GeneralizedDatabase::new(Arc::new(OneAccount));
        // Case A: In-bounds `codes` deleted to empty so hashbrown tombstones lower `capacity()`
        // below `codes_peak_cap`. Recycling via `drain()` must normalize tombstones back to full
        // capacity so the next `DROP_QUEUE` admission charges the true allocation.
        // Fill close to hashbrown's 7/8 load limit (440/448) before deleting so SIMD groups
        // contain no EMPTY bytes and `remove()` deterministically leaves DELETED tombstones.
        let keys: Vec<H256> = (1..=440u64).map(H256::from_low_u64_be).collect();
        for &k in &keys {
            db.codes.insert(k, Code::default());
        }
        let peak = db.codes.capacity();
        db.codes_peak_cap = peak;
        for &k in &keys {
            db.codes.remove(&k);
        }
        assert!(db.codes.is_empty());
        assert!(
            db.codes.capacity() < peak,
            "delete-to-empty must leave hashbrown tombstones so capacity() < codes_peak_cap"
        );
        db.into_caches_for_drop().recycle_or_drop();

        let reused = GeneralizedDatabase::new_pooled(Arc::new(OneAccount));
        assert_eq!(reused.codes.capacity(), peak);
        assert_eq!(reused.codes_peak_cap, peak);
        let deferred = reused.into_caches_for_drop();
        assert_eq!(deferred.codes_peak_cap, peak);
        assert!(
            deferred.fixed_table_bytes().unwrap()
                >= crate::db::hash_map_table_bytes::<H256, Code>(peak)
        );
        drop(deferred);

        // Case B: Oversized `codes` deleted to empty so tombstones understate `capacity()` must
        // still be dropped rather than pinned across blocks.
        let mut big = GeneralizedDatabase::new(Arc::new(OneAccount));
        let big_count = MAX_RECYCLED_CODES_CAP.saturating_add(256);
        for i in 1..=big_count {
            let key = H256::from_low_u64_be(u64::try_from(i).unwrap());
            big.codes.insert(key, Code::default());
        }
        big.codes_peak_cap = big.codes.capacity();
        for i in 1..=big_count {
            let key = H256::from_low_u64_be(u64::try_from(i).unwrap());
            big.codes.remove(&key);
        }
        assert!(big.codes.is_empty());
        big.initial_accounts_state
            .insert(Address::from_low_u64_be(1), LevmAccount::default());
        big.into_caches_for_drop().recycle_or_drop();

        let after_big = GeneralizedDatabase::new_pooled(Arc::new(OneAccount));
        assert!(after_big.initial_accounts_state.capacity() > 0);
        assert_eq!(after_big.codes.capacity(), 0);
        assert_eq!(after_big.codes_peak_cap, 0);
    }
}
