use std::sync::{Arc, Mutex, Weak};

use ethrex_common::Address;
use ethrex_common::H256;
use ethrex_common::U256;
use ethrex_common::types::Account;
use ethrex_common::types::AccountInfo;
use ethrex_common::types::AccountState;
use ethrex_common::types::Code;
use ethrex_common::types::CodeMetadata;
use ethrex_common::types::Fork;
#[cfg(feature = "rayon")]
use ethrex_common::types::block_access_list::SlotChange;
use ethrex_common::types::block_access_list::{
    BalAddressIndex, BlockAccessList, BlockAccessListRecorder,
};
use ethrex_common::utils::ZERO_U256;

use super::Database;
use crate::account::{
    AccountStatus, LevmAccount, SLOT_FLAG_DIRTY, SLOT_FLAG_HAS_ORIGINAL, SLOT_FLAG_READ_RECORDED,
    SLOT_FLAG_WARM, SlotEntry,
};
use crate::call_frame::CallFrameBackup;
use crate::errors::InternalError;
use crate::errors::VMError;
use crate::precompiles::PrecompileMoves;
use crate::utils::account_to_levm_account;
use crate::utils::restore_cache_state;
use crate::vm::VM;
use ethrex_common::seeded_hash::{SeededHashMap, SeededHashSet};
pub use ethrex_common::types::{AccountUpdate, CompactAccountUpdate, CompactAccountUpdateBatch};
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
            .map_err(|e| e.with_context("seed_db_from_bal load"))?;
        let acc = db
            .get_account_mut(addr)
            .map_err(|e| e.with_context("seed bal"))?;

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

/// Per-`GeneralizedDatabase` free-list of cleared, bounded-capacity `LevmAccount.storage` maps
/// harvested off-critical-path on the drop thread. Cloning a `GeneralizedDatabase` starts with an
/// empty pool so sibling clones never duplicate idle buffers.
#[derive(Default)]
pub(crate) struct StorageMapPool(Vec<SeededHashMap<H256, SlotEntry>>);

impl Clone for StorageMapPool {
    fn clone(&self) -> Self {
        Self(Vec::new())
    }
}

#[inline]
pub(crate) fn ensure_storage_map(
    storage: &mut SeededHashMap<H256, SlotEntry>,
    pool: &mut StorageMapPool,
) {
    if storage.capacity() == 0
        && let Some(recycled) = pool.0.pop()
    {
        debug_assert!(recycled.is_empty());
        *storage = recycled;
    }
}

/// Disjoint mutable borrow of a loaded account together with the database's mutation/observer
/// metadata fields, allowing `DefaultHook::prepare_execution` to read, validate, debit, and
/// increment the sender's nonce in a single `current_accounts_state` lookup.
pub(crate) struct LoadedAccountSplit<'db> {
    pub(crate) account: &'db mut LevmAccount,
    pub(crate) dirty_accounts: &'db mut Vec<Address>,
    pub(crate) tx_touched: &'db mut Option<TxTouched>,
    pub(crate) tx_reads: &'db mut Option<TxReads>,
    pub(crate) reads_paused: bool,
    pub(crate) bal_recorder: &'db mut Option<BlockAccessListRecorder>,
}

impl LoadedAccountSplit<'_> {
    #[inline]
    pub(crate) fn observe_balance_at_least(
        &mut self,
        address: Address,
        current_balance: U256,
        required: U256,
    ) {
        observe_balance_at_least_raw(
            self.reads_paused,
            self.tx_reads,
            address,
            current_balance,
            required,
        );
    }

    /// Marks the account as touched/dirty, snapshots it into `state_journal`, and transitions
    /// its status to modified — matching [`VM::get_account_mut`] without a second HashMap lookup.
    #[inline]
    pub(crate) fn mark_mut_with_journal(
        &mut self,
        address: Address,
        state_journal: &mut crate::call_frame::StateJournal,
    ) {
        if let Some(touched) = self.tx_touched.as_mut()
            && touched.accounts.last() != Some(&address)
        {
            touched.accounts.push(address);
        }
        if self.account.is_unmodified() {
            self.dirty_accounts.push(address);
        }
        state_journal.record_account(address, self.account);
        self.account.mark_modified();
    }
}

#[inline]
fn observe_balance_at_least_raw(
    reads_paused: bool,
    tx_reads: &mut Option<TxReads>,
    address: Address,
    current_balance: U256,
    required: U256,
) {
    if !reads_paused
        && let Some(reads) = tx_reads.as_mut()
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

/// Clones an account out of `initial_accounts_state` using the exact storage-cloning and
/// tx-metadata scrubbing rules shared by [`GeneralizedDatabase::load_account_unrecorded`] and
/// [`GeneralizedDatabase::load_account_split`], returning `(account, already_dirty)`.
#[inline]
fn load_from_initial_state(
    address: Address,
    initial_accounts_state: &CacheDB,
) -> Option<(LevmAccount, bool)> {
    let account = initial_accounts_state.get(&address)?;
    let mut clone = match account.status {
        AccountStatus::Destroyed | AccountStatus::DestroyedModified => account.clone(),
        _ => account.clone_without_storage(),
    };
    // Imported baseline entries must always be tx-neutral (tx_epoch = 0, no tx flags).
    clone.storage.scrub_tx_metadata();
    let already_dirty = !clone.is_unmodified();
    Some((clone, already_dirty))
}

/// ABA-free, zero-atomic store identity check against a pinned `Weak<dyn Database>`.
///
/// While `weak` is alive its `ArcInner` control block cannot be deallocated or reused at the same
/// address (including for ZST concrete stores, because every `ArcInner` reserves its refcount
/// header before the data pointer), and `store` is a live `Arc` (`strong_count >= 1`). Thus
/// `ptr::addr_eq(w.as_ptr(), Arc::as_ptr(store))` holds iff `store` refers to the exact same
/// allocation, avoiding `Weak::upgrade()` atomic refcount traffic on every cold read.
#[inline(always)]
fn same_store_as_weak(weak: &Option<Weak<dyn Database>>, store: &Arc<dyn Database>) -> bool {
    weak.as_ref()
        .is_some_and(|w| core::ptr::addr_eq(w.as_ptr(), Arc::as_ptr(store)))
}

/// Loads an account absent from `current_accounts_state`, `initial_accounts_state`, and
/// `lazy_bal` from `shared_base` or the backing `store`, returning `(account, already_dirty)`.
#[expect(
    clippy::too_many_arguments,
    reason = "disjoint field borrow helper shared by load_account_unrecorded and load_account_split"
)]
fn load_from_shared_base_or_store(
    address: Address,
    initial_accounts_state: &mut CacheDB,
    shared_base: &Option<Arc<CacheDB>>,
    store: &Arc<dyn Database>,
    parent_storage_meta: &mut SeededHashMap<Address, super::StorageRootHint>,
    parent_storage_meta_store: &mut Option<Weak<dyn Database>>,
    parent_storage_meta_peak_cap: &mut usize,
    skip_initial_tracking: bool,
    has_evicted_current_accounts: &mut bool,
    empty_account_rule: EmptyAccountRule,
) -> Result<(LevmAccount, bool), InternalError> {
    // Check shared_base (read-only pre-block snapshot) before hitting store.
    // Clone info-only for live accounts so `lazy_bal` prefix writes always take
    // precedence over `shared_base` storage misses, and scrub tx metadata on any
    // cloned destroyed-account storage so imported entries never alias `tx_epoch`.
    if let Some(base) = shared_base
        && let Some(account) = base.get(&address)
    {
        let mut clone = match account.status {
            AccountStatus::Destroyed | AccountStatus::DestroyedModified => account.clone(),
            _ => account.clone_without_storage(),
        };
        clone.storage.scrub_tx_metadata();
        if !skip_initial_tracking {
            if !clone.storage.is_empty() {
                *has_evicted_current_accounts = true;
            }
            initial_accounts_state.insert(address, clone.clone());
        }
        let already_dirty = !clone.is_unmodified();
        return Ok((clone, already_dirty));
    }

    // Store fallback. Before the Merge an empty account may be in the state, and a default
    // state does not say whether it is: the store tells them apart.
    let (account, root_hint) = if empty_account_rule == EmptyAccountRule::NoneLeft {
        let (state, root_hint) = store.get_account_state_with_root_hint(address)?;
        (LevmAccount::from(state), root_hint)
    } else {
        let state = store.get_account_state_opt(address)?;
        let exists = state.is_some();
        let mut account = LevmAccount::from(state.unwrap_or_default());
        account.exists = exists;
        (account, None)
    };
    let same_store = same_store_as_weak(parent_storage_meta_store, store);
    if !same_store {
        parent_storage_meta.clear();
        *parent_storage_meta_store = Some(Arc::downgrade(store));
    }
    match root_hint {
        Some(hint) => {
            parent_storage_meta.insert(address, hint);
        }
        None => {
            *parent_storage_meta_peak_cap =
                (*parent_storage_meta_peak_cap).max(parent_storage_meta.capacity());
            parent_storage_meta.remove(&address);
        }
    }
    if !skip_initial_tracking {
        initial_accounts_state.insert(address, account.clone());
    }
    Ok((account, false))
}

/// How a fork treats empty accounts: no code, nonce zero and balance zero.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum EmptyAccountRule {
    /// From the Merge on no empty account is left in the state (EIP-7523), so only an
    /// account that becomes empty is deleted.
    #[default]
    NoneLeft,
    /// Spurious Dragon to the Merge (EIP-161): every account a transaction touches that
    /// is empty at its end is deleted, including one that already was, and no account
    /// comes into existence empty.
    DeleteTouched,
    /// Before Spurious Dragon empty accounts are created and kept like any other; only a
    /// self-destruct deletes an account.
    Keep,
}

impl EmptyAccountRule {
    pub fn for_fork(fork: Fork) -> Self {
        if fork >= Fork::Paris {
            Self::NoneLeft
        } else if fork >= Fork::SpuriousDragon {
            Self::DeleteTouched
        } else {
            Self::Keep
        }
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
    /// Exact count of distinct dirty storage slots currently pending across all accounts
    /// since the last `get_state_transitions_tx` / `get_state_transitions` flush.
    pub(crate) pending_dirty_slots: usize,
    /// Monotonic transaction epoch stamped onto [`SlotEntry::tx_epoch`] so resetting all
    /// tx-local warmth/original/read flags between transactions is O(1). Never `0`.
    pub(crate) tx_epoch: u32,
    /// Preserved for compatibility with streaming callers (`enable_streaming_dirty_storage`).
    pub(crate) track_dirty_storage: bool,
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
    /// Whether an L1 transaction leaves its backup in `tx_backup`, as an L2 one always does, so
    /// that [`Self::undo_last_transaction`] can take it back. Only a block builder needs it.
    pub keep_tx_backup: bool,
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
    /// Bound to `parent_storage_meta_store` (`Weak::as_ptr` + `ptr::addr_eq`, ABA-free) so
    /// replacing `self.store` with a different snapshot can never reuse stale hints.
    pub(crate) parent_storage_meta: SeededHashMap<Address, super::StorageRootHint>,
    pub(crate) parent_storage_meta_store: Option<Weak<dyn Database>>,
    /// Simulation-only precompile relocations (`movePrecompileToAddress`).
    /// `None` on every consensus path, where dispatch is unchanged.
    pub precompile_moves: Option<Arc<PrecompileMoves>>,
    /// Simulation-only: lets the block's system calls apply what the canonical system contracts
    /// do without interpreting their code. Off on every consensus path: the interpreter reads
    /// the contracts' code from the store, and an execution witness records those reads.
    pub native_system_contracts: bool,
    /// How the fork being executed treats empty accounts. Set by each `VM` from its fork.
    pub empty_account_rule: EmptyAccountRule,
    /// High-water marks of capacities recorded before `.remove()` calls on tables that delete
    /// entries, so hashbrown tombstones never understate allocated bucket tables on drop.
    current_accounts_peak_cap: usize,
    codes_peak_cap: usize,
    parent_storage_meta_peak_cap: usize,
    /// Set whenever an account is removed from `current_accounts_state` while remaining in
    /// `initial_accounts_state`, or when `initial_accounts_state` may hold non-empty `storage`
    /// (e.g. `new_with_account_state`, destroyed/removed-account eviction in
    /// `get_state_transitions_tx`, or L2 fee-token seeding). When `false`, every key in
    /// `initial_accounts_state` is guaranteed resident in `current_accounts_state` with empty
    /// `initial.storage`, so lookups that miss `current_accounts_state` (or miss
    /// `current.storage`) skip probing `initial_accounts_state` completely.
    has_evicted_current_accounts: bool,
    /// Pre-cleared, capacity-capped `LevmAccount.storage` maps harvested from a prior block on
    /// the drop thread so contracts avoid cold `0 -> 3 -> 7 -> 14` hash-table growth on first read.
    pub(crate) storage_map_pool: StorageMapPool,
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
    shared_base: Option<Arc<CacheDB>>,
    codes: SeededHashMap<H256, Code>,
    bal_seeded_code_hashes: SeededHashSet<H256>,
    code_metadata: SeededHashMap<H256, CodeMetadata>,
    accessed_accounts: Option<SeededHashSet<Address>>,
    parent_storage_meta: SeededHashMap<Address, super::StorageRootHint>,
    current_accounts_peak_cap: usize,
    codes_peak_cap: usize,
    parent_storage_meta_peak_cap: usize,
    storage_map_pool: Vec<SeededHashMap<H256, SlotEntry>>,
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
                .saturating_mul(core::mem::size_of::<SeededHashMap<H256, SlotEntry>>()),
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
            total = total.checked_add(super::hash_map_table_bytes::<H256, SlotEntry>(
                map.capacity(),
            ))?;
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
        let mut try_harvest = |mut storage: SeededHashMap<H256, SlotEntry>| {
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
            let table_bytes = super::hash_map_table_bytes::<H256, SlotEntry>(cap);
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
            try_harvest(account.storage.into_map());
        }
        for (_, account) in initial_accounts_state.drain() {
            try_harvest(account.storage.into_map());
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

        let recycled = RecycledDatabaseCaches {
            current_accounts_state,
            initial_accounts_state,
            dirty_accounts,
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
    codes: SeededHashMap<H256, Code>,
    bal_seeded_code_hashes: SeededHashSet<H256>,
    code_metadata: SeededHashMap<H256, CodeMetadata>,
    parent_storage_meta: SeededHashMap<Address, super::StorageRootHint>,
    storage_map_pool: Vec<SeededHashMap<H256, SlotEntry>>,
}

impl RecycledDatabaseCaches {
    fn is_empty(&self) -> bool {
        self.current_accounts_state.is_empty()
            && self.initial_accounts_state.is_empty()
            && self.dirty_accounts.is_empty()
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
        total = total.checked_add(super::hash_map_table_bytes::<H256, SlotEntry>(
            account.storage.capacity(),
        ))?;
        total = total.checked_add(super::alloc_size_bound(
            account
                .storage
                .dirty_slots
                .capacity()
                .saturating_mul(core::mem::size_of::<(H256, U256)>()),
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
            pending_dirty_slots: _,
            tx_epoch: _,
            track_dirty_storage: _,
            shared_base,
            codes,
            bal_seeded_code_hashes,
            code_metadata,
            tx_backup,
            keep_tx_backup: _,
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
            native_system_contracts: _,
            empty_account_rule: _,
            current_accounts_peak_cap,
            codes_peak_cap,
            parent_storage_meta_peak_cap,
            has_evicted_current_accounts: _,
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

        DeferredDatabaseCaches {
            current_accounts_state,
            initial_accounts_state,
            dirty_accounts,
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
            pending_dirty_slots: 0,
            tx_epoch: 1,
            track_dirty_storage: false,
            shared_base: None,
            tx_backup: None,
            keep_tx_backup: false,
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
            native_system_contracts: false,
            empty_account_rule: EmptyAccountRule::NoneLeft,
            current_accounts_peak_cap: 0,
            codes_peak_cap: 0,
            parent_storage_meta_peak_cap: 0,
            has_evicted_current_accounts: false,
            storage_map_pool: StorageMapPool::default(),
        }
    }

    /// Advances the monotonic transaction epoch so every [`SlotEntry`] in `current_accounts_state`
    /// starts cold, un-originaled, and un-read-recorded in O(1) without clearing any maps.
    #[inline]
    pub(crate) fn begin_tx(&mut self) -> u32 {
        self.tx_epoch = self.tx_epoch.wrapping_add(1);
        if self.tx_epoch == 0 {
            self.tx_epoch = 1;
            for acc in self.current_accounts_state.values_mut() {
                for entry in acc.storage.entries.values_mut() {
                    entry.tx_epoch = 0;
                    entry.journal_epoch = 0;
                    entry.original_idx = 0;
                    entry.flags &= SLOT_FLAG_DIRTY;
                }
            }
            for acc in self.initial_accounts_state.values_mut() {
                acc.storage.scrub_tx_metadata();
            }
        }
        self.tx_epoch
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
            pending_dirty_slots: 0,
            tx_epoch: 1,
            track_dirty_storage: false,
            shared_base: None,
            tx_backup: None,
            keep_tx_backup: false,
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
            native_system_contracts: false,
            empty_account_rule: EmptyAccountRule::NoneLeft,
            current_accounts_peak_cap,
            codes_peak_cap,
            parent_storage_meta_peak_cap,
            has_evicted_current_accounts: false,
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
            pending_dirty_slots: 0,
            tx_epoch: 1,
            track_dirty_storage: false,
            shared_base: Some(shared_base),
            tx_backup: None,
            keep_tx_backup: false,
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
            native_system_contracts: false,
            empty_account_rule: EmptyAccountRule::NoneLeft,
            current_accounts_peak_cap: 0,
            codes_peak_cap: 0,
            parent_storage_meta_peak_cap: 0,
            has_evicted_current_accounts: false,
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
        let has_initial_storage = levm_accounts.values().any(|a| !a.storage.is_empty());
        Self {
            store,
            current_accounts_state: levm_accounts.clone(),
            initial_accounts_state: levm_accounts,
            dirty_accounts,
            pending_dirty_slots: 0,
            tx_epoch: 1,
            track_dirty_storage: false,
            shared_base: None,
            tx_backup: None,
            keep_tx_backup: false,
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
            native_system_contracts: false,
            empty_account_rule: EmptyAccountRule::NoneLeft,
            current_accounts_peak_cap: 0,
            codes_peak_cap: 0,
            parent_storage_meta_peak_cap: 0,
            has_evicted_current_accounts: has_initial_storage,
            storage_map_pool: StorageMapPool::default(),
        }
    }

    /// Returns `true` if any account has been evicted from `current_accounts_state` while
    /// remaining in `initial_accounts_state`, or if `initial_accounts_state` may carry non-empty
    /// storage maps. When `false`, block-pipeline callers (`WarmedTx::holds` /
    /// `get_account_mut_with_parent_snapshot`) that miss `current_accounts_state` (or miss
    /// `current.storage`) can skip probing `initial_accounts_state`.
    #[inline]
    pub fn has_evicted_current_accounts(&self) -> bool {
        self.has_evicted_current_accounts
            || self.initial_accounts_state.len() > self.current_accounts_state.len()
    }

    /// Marks `initial_accounts_state` as potentially diverging from `current_accounts_state`
    /// (for callers outside [`GeneralizedDatabase`] that seed `initial_accounts_state` directly).
    #[inline]
    pub fn mark_current_accounts_evicted(&mut self) {
        self.has_evicted_current_accounts = true;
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

    /// Loads `address` into `current_accounts_state` (recording `accessed_accounts` and `tx_reads`
    /// identically to [`Self::get_account`]) and returns a disjoint [`LoadedAccountSplit`] borrow
    /// in a single `current_accounts_state` lookup on both hit and miss when `tx_reads` and
    /// `lazy_bal` are inactive.
    #[inline]
    pub(crate) fn load_account_split(
        &mut self,
        address: Address,
    ) -> Result<LoadedAccountSplit<'_>, InternalError> {
        let should_record = !self.reads_paused
            && self
                .tx_reads
                .as_ref()
                .is_some_and(|reads| !reads.accounts.contains_key(&address));
        #[cfg(feature = "rayon")]
        let has_lazy_bal = self.lazy_bal.is_some();
        #[cfg(not(feature = "rayon"))]
        let has_lazy_bal = false;

        if should_record || has_lazy_bal {
            let _ = self.load_account_inner(address, false)?;
        } else if let Some(tracker) = &mut self.accessed_accounts {
            tracker.insert(address);
        }

        let account = match self.current_accounts_state.entry(address) {
            Entry::Occupied(entry) => entry.into_mut(),
            Entry::Vacant(vacant) => {
                let (account, already_dirty) = if let Some(loaded) =
                    load_from_initial_state(address, &self.initial_accounts_state)
                {
                    loaded
                } else {
                    load_from_shared_base_or_store(
                        address,
                        &mut self.initial_accounts_state,
                        &self.shared_base,
                        &self.store,
                        &mut self.parent_storage_meta,
                        &mut self.parent_storage_meta_store,
                        &mut self.parent_storage_meta_peak_cap,
                        self.skip_initial_tracking,
                        &mut self.has_evicted_current_accounts,
                        self.empty_account_rule,
                    )?
                };
                if already_dirty {
                    self.dirty_accounts.push(address);
                }
                vacant.insert(account)
            }
        };

        Ok(LoadedAccountSplit {
            account,
            dirty_accounts: &mut self.dirty_accounts,
            tx_touched: &mut self.tx_touched,
            tx_reads: &mut self.tx_reads,
            reads_paused: self.reads_paused,
            bal_recorder: &mut self.bal_recorder,
        })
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
        if let Some((clone, already_dirty)) =
            load_from_initial_state(address, &self.initial_accounts_state)
        {
            if mark_dirty || already_dirty {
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
                result.map_err(|e| e.with_context("lazy_bal seed"))?;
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

        let (account, already_dirty) = load_from_shared_base_or_store(
            address,
            &mut self.initial_accounts_state,
            &self.shared_base,
            &self.store,
            &mut self.parent_storage_meta,
            &mut self.parent_storage_meta_store,
            &mut self.parent_storage_meta_peak_cap,
            self.skip_initial_tracking,
            &mut self.has_evicted_current_accounts,
            self.empty_account_rule,
        )?;
        if mark_dirty || already_dirty {
            self.dirty_accounts.push(address);
        }
        Ok(self
            .current_accounts_state
            .entry(address)
            .or_insert(account))
    }

    #[inline]
    pub fn pending_dirty_storage_len(&self) -> usize {
        self.pending_dirty_slots
    }

    /// Opts this database into streaming dirty-slot tracking for
    /// [`Self::get_state_transitions_tx`] flushes.
    pub fn enable_streaming_dirty_storage(&mut self) {
        self.track_dirty_storage = true;
    }

    /// Writes `new_value` to `(address, key)` in `current_accounts_state`, recording the
    /// pre-flush baseline into `account.storage.dirty_slots` on the first mutation since
    /// the last flush and updating `pending_dirty_slots`.
    #[inline]
    pub fn write_storage_slot(
        &mut self,
        address: Address,
        key: H256,
        new_value: U256,
        baseline: U256,
    ) -> Result<(), InternalError> {
        let account = self.get_account_mut(address)?;
        let prev_len = account.storage.dirty_slots.len();
        account.storage.write_slot(key, new_value, baseline);
        if account.storage.dirty_slots.len() > prev_len {
            self.pending_dirty_slots = self.pending_dirty_slots.saturating_add(1);
        }
        Ok(())
    }

    /// Bulk-applies a pre-grouped set of `(key, before, after)` slot writes to one account
    /// (used by speculative `WarmedTx::apply`), reusing pooled storage maps and maintaining
    /// per-account deduplicated dirty baselines without touching `initial_accounts_state`.
    #[inline]
    pub fn apply_warmed_slots<I>(&mut self, address: Address, slots: I) -> Result<(), InternalError>
    where
        I: ExactSizeIterator<Item = (H256, U256, U256)>,
    {
        let count = slots.len();
        if count == 0 {
            return Ok(());
        }
        // Fast path: 100% of production `WarmedTx::apply` calls already loaded `address` into
        // `current_accounts_state` during the preceding `self.accounts` loop. Borrowing
        // `current_accounts_state` and `storage_map_pool` as disjoint fields eliminates both the
        // redundant 2nd HashMap lookup and any speculative pool pop/push on warm contracts.
        if self.tx_reads.is_none()
            && let Some(account) = self.current_accounts_state.get_mut(&address)
        {
            if let Some(touched) = self.tx_touched.as_mut()
                && touched.accounts.last() != Some(&address)
            {
                touched.accounts.push(address);
            }
            if let Some(tracker) = &mut self.accessed_accounts {
                tracker.insert(address);
            }
            if account.is_unmodified() {
                self.dirty_accounts.push(address);
            }
            account.mark_modified();
            if account.storage.entries.capacity() == 0
                && let Some(recycled) = self.storage_map_pool.0.pop()
            {
                debug_assert!(recycled.is_empty());
                account.storage.entries = recycled;
            }
            if count > 1 {
                account.storage.reserve(count);
            }
            let prev_len = account.storage.dirty_slots.len();
            for (key, before, after) in slots {
                account.storage.write_slot(key, after, before);
            }
            let newly_dirty = account.storage.dirty_slots.len().saturating_sub(prev_len);
            if newly_dirty > 0 {
                self.pending_dirty_slots = self.pending_dirty_slots.saturating_add(newly_dirty);
            }
            return Ok(());
        }

        // Cold fallback: account not yet resident in `current_accounts_state` (e.g. synthetic
        // unit tests or `tx_reads` recording).
        let mut recycled = self.storage_map_pool.0.pop();
        let account = match self.get_account_mut(address) {
            Ok(acc) => acc,
            Err(err) => {
                if let Some(unused) = recycled {
                    self.storage_map_pool.0.push(unused);
                }
                return Err(err);
            }
        };
        if account.storage.entries.capacity() == 0
            && let Some(map) = recycled.take()
        {
            debug_assert!(map.is_empty());
            account.storage.entries = map;
        }
        if count > 1 {
            account.storage.reserve(count);
        }
        let prev_len = account.storage.dirty_slots.len();
        for (key, before, after) in slots {
            account.storage.write_slot(key, after, before);
        }
        let newly_dirty = account.storage.dirty_slots.len().saturating_sub(prev_len);
        if let Some(unused) = recycled {
            self.storage_map_pool.0.push(unused);
        }
        if newly_dirty > 0 {
            self.pending_dirty_slots = self.pending_dirty_slots.saturating_add(newly_dirty);
        }
        Ok(())
    }

    /// Applies one warmed account write (`before -> after`) to `address` and returns the
    /// resulting [`AccountSnapshot`] for optional overlay publishing.
    ///
    /// On a `current_accounts_state` hit, applies the balance delta and nonce update in place
    /// with a single lookup and zero `Entry` insertion codegen. On a miss when `skip_store` is
    /// true (and neither `tx_reads`, `shared_base`, nor `lazy_bal` is active), seeds both
    /// `initial_accounts_state` and `current_accounts_state` directly from `before` with zero
    /// store probes.
    #[inline]
    pub fn apply_warmed_account_write(
        &mut self,
        address: Address,
        before: &AccountSnapshot,
        after: &AccountSnapshot,
        skip_store: bool,
    ) -> Result<AccountSnapshot, InternalError> {
        let apply_delta = |account: &mut LevmAccount| -> Result<AccountSnapshot, InternalError> {
            let balance = if let Some(inc) = after.info.balance.checked_sub(before.info.balance) {
                account.info.balance.checked_add(inc)
            } else if let Some(dec) = before.info.balance.checked_sub(after.info.balance) {
                account.info.balance.checked_sub(dec)
            } else {
                None
            }
            .ok_or_else(|| {
                InternalError::Custom("warmed balance change out of range".to_string())
            })?;
            let nonce = if after.info.nonce != before.info.nonce {
                after.info.nonce
            } else {
                account.info.nonce
            };
            account.info = AccountInfo {
                balance,
                nonce,
                ..after.info
            };
            account.has_storage = after.has_storage;
            account.exists = after.exists;
            Ok(AccountSnapshot::of(account))
        };

        if self.tx_reads.is_none()
            && let Some(account) = self.current_accounts_state.get_mut(&address)
        {
            if let Some(touched) = self.tx_touched.as_mut()
                && touched.accounts.last() != Some(&address)
            {
                touched.accounts.push(address);
            }
            if let Some(tracker) = &mut self.accessed_accounts {
                tracker.insert(address);
            }
            if account.is_unmodified() {
                self.dirty_accounts.push(address);
            }
            account.mark_modified();
            return apply_delta(account);
        }

        let account = if skip_store {
            self.get_account_mut_with_parent_snapshot(address, before)?
        } else {
            self.get_account_mut(address)?
        };
        apply_delta(account)
    }

    /// Like [`Self::get_account_mut`], but when `address` is absent from both
    /// `current_accounts_state` and `initial_accounts_state` (and neither `lazy_bal`,
    /// `shared_base`, nor `tx_reads` is active), seeds both maps directly from the caller's
    /// verified parent-store `parent_snapshot` with zero store probes and zero shard locks.
    ///
    /// Caller MUST guarantee that `parent_snapshot` equals
    /// `AccountSnapshot::of(&LevmAccount::from(self.store.get_account_state(address)))`
    /// whenever `address` is absent from `current_accounts_state` and `initial_accounts_state`
    /// (i.e. `same_parent_store && base_is_parent_store` after `WarmedTx::holds`).
    #[inline]
    pub fn get_account_mut_with_parent_snapshot(
        &mut self,
        address: Address,
        parent_snapshot: &AccountSnapshot,
    ) -> Result<&mut LevmAccount, InternalError> {
        if self.tx_reads.is_some()
            || self.shared_base.is_some()
            || self.lazy_bal.is_some()
            || self.empty_account_rule != EmptyAccountRule::NoneLeft
        {
            return self.get_account_mut(address);
        }
        if let Some(touched) = self.tx_touched.as_mut()
            && touched.accounts.last() != Some(&address)
        {
            touched.accounts.push(address);
        }
        if let Some(tracker) = &mut self.accessed_accounts {
            tracker.insert(address);
        }
        match self.current_accounts_state.entry(address) {
            std::collections::hash_map::Entry::Occupied(entry) => {
                let acc = entry.into_mut();
                if acc.is_unmodified() {
                    self.dirty_accounts.push(address);
                }
                acc.mark_modified();
                Ok(acc)
            }
            std::collections::hash_map::Entry::Vacant(vacant) => {
                if let Some(account) = self.initial_accounts_state.get(&address) {
                    let mut clone = match account.status {
                        AccountStatus::Destroyed | AccountStatus::DestroyedModified => {
                            account.clone()
                        }
                        _ => account.clone_without_storage(),
                    };
                    clone.storage.scrub_tx_metadata();
                    self.dirty_accounts.push(address);
                    clone.mark_modified();
                    return Ok(vacant.insert(clone));
                }
                let mut account = LevmAccount {
                    info: parent_snapshot.info.clone(),
                    storage: Default::default(),
                    status: AccountStatus::Unmodified,
                    has_storage: parent_snapshot.has_storage,
                    exists: parent_snapshot.exists,
                };
                if !self.skip_initial_tracking {
                    self.initial_accounts_state.insert(address, account.clone());
                }
                self.dirty_accounts.push(address);
                account.mark_modified();
                Ok(vacant.insert(account))
            }
        }
    }

    /// Inserts an account directly into `current_accounts_state` while keeping dirty
    /// tracking in sync so [`Self::get_state_transitions_tx`] observes non-unmodified entries.
    pub fn insert_current_account(&mut self, address: Address, mut account: LevmAccount) {
        account.storage.scrub_tx_flags_preserving_dirty();
        if let Some(old) = self.current_accounts_state.get(&address)
            && (!old.storage.is_empty() || !old.storage.dirty_slots.is_empty())
        {
            for (&key, entry) in account.storage.entries.iter_mut() {
                if (entry.flags & SLOT_FLAG_DIRTY) == 0
                    && let Some(baseline) = old.storage.pre_flush_value(&key)
                    && baseline != entry.current
                {
                    entry.flags |= SLOT_FLAG_DIRTY;
                    account.storage.dirty_slots.push((key, baseline));
                }
            }
        }
        let new_dirty = account.storage.dirty_slots.len();
        if !account.is_unmodified() {
            self.dirty_accounts.push(address);
        }
        let old_dirty = self
            .current_accounts_state
            .insert(address, account)
            .map_or(0, |old| old.storage.dirty_slots.len());
        self.pending_dirty_slots = self
            .pending_dirty_slots
            .saturating_sub(old_dirty)
            .saturating_add(new_dirty);
    }

    /// Drops what is cached of `address`, which is loaded from the store again when next used.
    ///
    /// For a database that outlives a block whose changes were flushed with
    /// [`Self::get_state_transitions_tx`] and are in the store: an account the block destroyed,
    /// or whose storage it cleared, may have left flags and slots of its old self here, and a
    /// database opened on the store would have none.
    pub fn forget_account(&mut self, address: Address) {
        self.current_accounts_peak_cap = self
            .current_accounts_peak_cap
            .max(self.current_accounts_state.capacity());
        self.parent_storage_meta_peak_cap = self
            .parent_storage_meta_peak_cap
            .max(self.parent_storage_meta.capacity());
        self.current_accounts_state.remove(&address);
        self.initial_accounts_state.remove(&address);
        self.parent_storage_meta.remove(&address);
    }

    /// Makes what is cached of `address`, if anything, what loading it from the store gives now
    /// that it holds `state` there and `slots` among its storage, keeping its other slots.
    ///
    /// For a database that outlives a block, as [`Self::forget_account`]: whether an account
    /// exists and has storage is only found out when it is loaded, and a block may change both.
    /// The changes made here must have been flushed.
    pub fn sync_account(
        &mut self,
        address: Address,
        state: AccountState,
        slots: impl Iterator<Item = (H256, U256)> + Clone,
    ) {
        debug_assert!(!self.dirty_accounts.contains(&address));
        let LevmAccount {
            info,
            storage: _,
            has_storage,
            status,
            exists,
        } = LevmAccount::from(state);
        for cache in [
            &mut self.current_accounts_state,
            &mut self.initial_accounts_state,
        ] {
            let Some(account) = cache.get_mut(&address) else {
                continue;
            };
            account.info = info.clone();
            account.has_storage = has_storage;
            account.status = status.clone();
            account.exists = exists;
            for (key, value) in slots.clone() {
                if let Some(entry) = account.storage.entries.get_mut(&key) {
                    *entry = SlotEntry::new(value);
                }
            }
        }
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
        Self::get_code_split(&mut self.codes, self.store.as_ref(), code_hash)
    }

    /// Field-splitting variant of [`Self::get_code`] that borrows only `codes` and `store`,
    /// allowing callers (e.g. CALL-family handlers) to keep the `&Code` borrow live across
    /// disjoint `GeneralizedDatabase` / `VM` field accesses and defer `Code::clone()` past
    /// gas, capacity, depth, and precompile checks with zero extra hash probes.
    #[inline]
    pub(crate) fn get_code_split<'a>(
        codes: &'a mut SeededHashMap<H256, Code>,
        store: &dyn Database,
        code_hash: H256,
    ) -> Result<&'a Code, InternalError> {
        match codes.entry(code_hash) {
            Entry::Occupied(entry) => Ok(entry.into_mut()),
            Entry::Vacant(entry) => {
                let code = store.get_account_code(code_hash)?;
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
        observe_balance_at_least_raw(
            self.reads_paused,
            &mut self.tx_reads,
            address,
            current_balance,
            required,
        );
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
        // If the account was destroyed (whether or not recreated) we cannot rely on the DB to
        // obtain pre-destruction storage values.
        if matches!(
            account.status,
            AccountStatus::Destroyed | AccountStatus::DestroyedModified
        ) {
            return Ok(U256::zero());
        }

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
            ensure_storage_map(&mut account.storage.entries, &mut self.storage_map_pool);
            account.storage.entries.insert(key, SlotEntry::new(value));
            return Ok(value);
        }

        // Resolve against `initial_accounts_state`, then value-only `shared_base`, before the store.
        let value = if let Some(value) = self
            .initial_accounts_state
            .get(&address)
            .and_then(|initial| initial.storage.get(&key))
            .copied()
            .or_else(|| {
                self.shared_base
                    .as_ref()
                    .and_then(|base| base.get(&address))
                    .and_then(|acct| acct.storage.get(&key))
                    .copied()
            }) {
            value
        } else {
            Self::get_value_from_database_parts(
                &self.store,
                &mut self.parent_storage_meta,
                &mut self.parent_storage_meta_store,
                address,
                key,
                None,
            )?
        };

        // Cache-fill only into `current_accounts_state`: `SlotEntry` + `dirty_slots` tracks
        // pre-flush baselines in place without duplicating every read slot into
        // `initial_accounts_state.storage`.
        ensure_storage_map(&mut account.storage.entries, &mut self.storage_map_pool);
        account.storage.entries.insert(key, SlotEntry::new(value));

        Ok(value)
    }

    /// Resolves the value of a storage slot absent from `account.storage.entries` against
    /// disjoint [`GeneralizedDatabase`] fields without touching `entries`.
    #[cold]
    #[inline(never)]
    #[expect(
        clippy::too_many_arguments,
        reason = "disjoint field borrow helper shared by OpSLoadHandler, OpSStoreHandler, and fetch_and_insert_warm_slot"
    )]
    pub(crate) fn resolve_cold_slot_value(
        status: &AccountStatus,
        address: Address,
        key: H256,
        site: Option<(H256, usize)>,
        store: &Arc<dyn Database>,
        parent_storage_meta: &mut SeededHashMap<Address, super::StorageRootHint>,
        parent_storage_meta_store: &mut Option<Weak<dyn Database>>,
        initial_accounts_state: &CacheDB,
        shared_base: &Option<Arc<CacheDB>>,
        #[cfg(feature = "rayon")] lazy_bal: &Option<LazyBalCursor>,
    ) -> Result<U256, InternalError> {
        if matches!(
            status,
            AccountStatus::Destroyed | AccountStatus::DestroyedModified
        ) {
            return Ok(U256::zero());
        }

        // Resolve from lazy_bal -> initial_accounts_state -> shared_base -> store.
        #[cfg(feature = "rayon")]
        if let Some(v) = lazy_bal.as_ref().and_then(|cursor| {
            debug_assert!(
                cursor.bal_index >= 1,
                "LazyBalCursor bal_index must be >= 1"
            );
            let max_idx = cursor.bal_index.saturating_sub(1);
            let &acct_idx = cursor.index.addr_to_idx.get(&address)?;
            seed_one_storage_slot_from_bal(&cursor.bal, &cursor.index, acct_idx, key, max_idx)
        }) {
            return Ok(v);
        }

        if let Some(v) = initial_accounts_state
            .get(&address)
            .and_then(|initial| initial.storage.get(&key))
            .copied()
            .or_else(|| {
                shared_base
                    .as_ref()
                    .and_then(|base| base.get(&address))
                    .and_then(|acct| acct.storage.get(&key))
                    .copied()
            })
        {
            return Ok(v);
        }

        Self::get_value_from_database_parts(
            store,
            parent_storage_meta,
            parent_storage_meta_store,
            address,
            key,
            site,
        )
    }

    /// Resolves a storage slot missing from `account.storage.entries` against disjoint
    /// [`GeneralizedDatabase`] fields and inserts the warm [`SlotEntry`] directly into
    /// `entries`, returning `(value, &mut SlotEntry)` with zero redundant account lookups.
    #[cold]
    #[inline(never)]
    #[expect(
        clippy::too_many_arguments,
        reason = "disjoint field borrow helper shared by OpSLoadHandler and fetch_and_insert_warm_slot"
    )]
    pub(crate) fn fetch_and_insert_cold_slot_into_entries<'a>(
        status: &AccountStatus,
        entries: &'a mut SeededHashMap<H256, SlotEntry>,
        address: Address,
        key: H256,
        tx_epoch: u32,
        tx_originals: Option<&mut Vec<U256>>,
        site: Option<(H256, usize)>,
        store: &Arc<dyn Database>,
        parent_storage_meta: &mut SeededHashMap<Address, super::StorageRootHint>,
        parent_storage_meta_store: &mut Option<Weak<dyn Database>>,
        initial_accounts_state: &CacheDB,
        shared_base: &Option<Arc<CacheDB>>,
        #[cfg(feature = "rayon")] lazy_bal: &Option<LazyBalCursor>,
        storage_map_pool: &mut StorageMapPool,
        tx_reads: &mut Option<TxReads>,
        reads_paused: bool,
    ) -> Result<(U256, &'a mut SlotEntry), InternalError> {
        let value = Self::resolve_cold_slot_value(
            status,
            address,
            key,
            site,
            store,
            parent_storage_meta,
            parent_storage_meta_store,
            initial_accounts_state,
            shared_base,
            #[cfg(feature = "rayon")]
            lazy_bal,
        )?;

        let mut read_recorded = false;
        if !reads_paused && let Some(reads) = tx_reads.as_mut() {
            reads.slots.entry((address, key)).or_insert(value);
            read_recorded = true;
        }

        let mut entry = SlotEntry::new_warm(value, tx_epoch, read_recorded);
        if let Some(originals) = tx_originals {
            let idx = u32::try_from(originals.len()).map_err(|_| InternalError::Overflow)?;
            originals.push(value);
            entry.original_idx = idx;
            entry.flags |= SLOT_FLAG_HAS_ORIGINAL;
        }
        ensure_storage_map(entries, storage_map_pool);
        let inserted = match entries.entry(key) {
            std::collections::hash_map::Entry::Occupied(mut occ) => {
                occ.insert(entry);
                occ.into_mut()
            }
            std::collections::hash_map::Entry::Vacant(vac) => vac.insert(entry),
        };
        Ok((value, inserted))
    }

    /// Loads a storage slot that missed `account.storage.entries` on `SLOAD`/`SSTORE`,
    /// populating `account.storage.entries` with a warm [`SlotEntry`] in a single map insert.
    /// Returns the resolved slot value.
    pub(crate) fn fetch_and_insert_warm_slot(
        &mut self,
        address: Address,
        key: H256,
        tx_epoch: u32,
        tx_originals: Option<&mut Vec<U256>>,
        site: Option<(H256, usize)>,
    ) -> Result<U256, InternalError> {
        let Some(account) = self.current_accounts_state.get_mut(&address) else {
            return Err(InternalError::AccountNotFound);
        };
        let (value, _) = Self::fetch_and_insert_cold_slot_into_entries(
            &account.status,
            &mut account.storage.entries,
            address,
            key,
            tx_epoch,
            tx_originals,
            site,
            &self.store,
            &mut self.parent_storage_meta,
            &mut self.parent_storage_meta_store,
            &self.initial_accounts_state,
            &self.shared_base,
            #[cfg(feature = "rayon")]
            &self.lazy_bal,
            &mut self.storage_map_pool,
            &mut self.tx_reads,
            self.reads_paused,
        )?;
        Ok(value)
    }

    /// Reads storage slot value directly from the backing [`Database`], using cached
    /// parent `(storage_root, hashed_address)` hints when bound to the current store.
    fn get_value_from_database_parts(
        store: &Arc<dyn Database>,
        parent_storage_meta: &mut SeededHashMap<Address, super::StorageRootHint>,
        parent_storage_meta_store: &mut Option<Weak<dyn Database>>,
        address: Address,
        key: H256,
        site: Option<(H256, usize)>,
    ) -> Result<U256, InternalError> {
        let same_store = same_store_as_weak(parent_storage_meta_store, store);
        if !same_store && !parent_storage_meta.is_empty() {
            parent_storage_meta.clear();
            *parent_storage_meta_store = None;
        }
        let value = match same_store
            .then(|| parent_storage_meta.get(&address).copied())
            .flatten()
        {
            Some((storage_root, hashed_address)) => {
                store.get_storage_value_with_root(address, key, storage_root, hashed_address)?
            }
            None => match site {
                Some((code_hash, pc)) => {
                    store.get_storage_value_at_site(address, key, code_hash, pc)?
                }
                None => store.get_storage_value(address, key)?,
            },
        };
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

    /// Builds the [`AccountUpdate`] slice for accounts and slots recorded in `touched` since the
    /// start of a pre-Byzantium transaction, used to compute intermediate post-tx state roots.
    pub fn touched_account_updates(
        &self,
        touched: &TxTouched,
    ) -> Result<Vec<AccountUpdate>, VMError> {
        let mut slots_by_address: SeededHashMap<Address, Vec<H256>> = Default::default();
        let mut addresses: Vec<Address> = Vec::new();
        let mut seen: SeededHashSet<Address> = Default::default();
        for &address in &touched.accounts {
            if seen.insert(address) {
                addresses.push(address);
            }
        }
        for &(address, key) in &touched.slots {
            if seen.insert(address) {
                addresses.push(address);
            }
            slots_by_address.entry(address).or_default().push(key);
        }

        let mut updates = Vec::with_capacity(addresses.len());
        for address in addresses {
            let Some(account) = self.current_accounts_state.get(&address) else {
                continue;
            };
            // A write a failed frame undid, on an account nothing else changed.
            if account.is_unmodified() {
                continue;
            }
            let absent = match self.empty_account_rule {
                EmptyAccountRule::Keep => !account.exists,
                EmptyAccountRule::DeleteTouched | EmptyAccountRule::NoneLeft => account.is_empty(),
            };
            if absent {
                updates.push(AccountUpdate::removed(address));
                continue;
            }
            let destroyed = matches!(
                account.status,
                AccountStatus::Destroyed | AccountStatus::DestroyedModified
            );
            let mut added_storage: SeededHashMap<H256, U256> = Default::default();
            if destroyed {
                added_storage.extend(account.storage.iter().map(|(key, value)| (*key, *value)));
            } else if let Some(keys) = slots_by_address.get(&address) {
                for key in keys {
                    let value = account.storage.get(key).copied().ok_or_else(|| {
                        VMError::from(InternalError::Custom(format!(
                            "written slot {key:#x} of {address:#x} is not cached"
                        )))
                    })?;
                    added_storage.insert(*key, value);
                }
            }
            updates.push(AccountUpdate {
                address,
                removed: false,
                info: Some(account.info.clone()),
                code: None,
                added_storage,
                removed_storage: destroyed,
            });
        }
        Ok(updates)
    }

    pub fn get_state_transitions(&mut self) -> Result<Vec<AccountUpdate>, VMError> {
        self.get_state_transitions_compact()
            .map(CompactAccountUpdateBatch::into_account_updates)
    }

    pub fn get_state_transitions_compact(&mut self) -> Result<CompactAccountUpdateBatch, VMError> {
        // Upper bound: `current_accounts_state` holds every *read* account, while the loop
        // emits only *modified* ones, so on read-heavy blocks this over-reserves. Still a
        // single non-reallocating alloc (never empty — the sender is always modified), which
        // beats the repeated growth of starting from `vec![]`.
        let mut accounts: Vec<CompactAccountUpdate> =
            Vec::with_capacity(self.current_accounts_state.len());
        let pending_slots = self.pending_dirty_slots;
        let mut storage_slots: Vec<(H256, U256)> = Vec::new();
        for (address, new_state_account) in self.current_accounts_state.iter_mut() {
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
            let storage_start = storage_slots.len();

            if was_destroyed {
                for (key, new_value) in &new_state_account.storage {
                    if *new_value != ZERO_U256 {
                        if storage_slots.capacity() == 0 {
                            storage_slots.reserve(pending_slots.clamp(4, 4_096));
                        }
                        storage_slots.push((*key, *new_value));
                    }
                }
            } else if !new_state_account.storage.dirty_slots.is_empty()
                || initial_state_account.storage.is_empty()
            {
                // Non-destructive read: `current_accounts_state` is cleared at the end of
                // `get_state_transitions` once all fallible checks succeed, so an error on a
                // later account can never lose earlier accounts' baselines on retry.
                for &(key, baseline) in &new_state_account.storage.dirty_slots {
                    if let Some(entry) = new_state_account.storage.entries.get(&key)
                        && entry.current != baseline
                    {
                        if storage_slots.capacity() == 0 {
                            storage_slots.reserve(pending_slots.clamp(4, 4_096));
                        }
                        storage_slots.push((key, entry.current));
                    }
                }
            } else {
                // Fallback for pre-populated `initial_accounts_state` (e.g. direct test mutations).
                // Clean store-loaded slots absent from a partial seed are unchanged reads; skip them.
                for (key, new_value) in &new_state_account.storage {
                    if let Some(old_value) = initial_state_account.storage.get(key)
                        && new_value != old_value
                    {
                        if storage_slots.capacity() == 0 {
                            storage_slots.reserve(pending_slots.clamp(4, 4_096));
                        }
                        storage_slots.push((*key, *new_value));
                    }
                }
            }

            let storage_len = storage_slots.len().saturating_sub(storage_start);
            let storage_updated = storage_len > 0;

            let info = if acc_info_updated {
                Some(new_state_account.info.clone())
            } else {
                None
            };

            let (removed, info) = match self.empty_account_rule {
                // "At the end of the transaction, any account touched by the execution of
                // that transaction which is now empty SHALL instead become non-existent
                // (i.e. deleted)." No empty account is left after the Merge (EIP-7523), so
                // only one that just became empty can be deleted.
                EmptyAccountRule::NoneLeft => (
                    new_state_account.is_empty() && !initial_state_account.is_empty(),
                    info,
                ),
                // Before the Merge an empty account touched here may have been in the
                // state since before EIP-161, and goes now.
                EmptyAccountRule::DeleteTouched => (
                    new_state_account.is_empty() && initial_state_account.exists,
                    info,
                ),
                // Before EIP-161 an account a transaction brings into existence stays,
                // empty or not, and only a self-destruct removes one.
                EmptyAccountRule::Keep if new_state_account.exists => (
                    false,
                    if initial_state_account.exists {
                        info
                    } else {
                        Some(new_state_account.info.clone())
                    },
                ),
                EmptyAccountRule::Keep => (initial_state_account.exists, info),
            };

            if !removed && info.is_none() && !storage_updated && !removed_storage {
                // Account hasn't been updated
                continue;
            }

            accounts.push(CompactAccountUpdate {
                address: *address,
                removed,
                info,
                code,
                storage_start,
                storage_len,
                removed_storage,
            });
        }
        self.initial_accounts_state.clear();
        self.current_accounts_state.clear();
        self.has_evicted_current_accounts = false;
        self.parent_storage_meta.clear();
        self.parent_storage_meta_store = None;
        self.dirty_accounts.clear();
        self.pending_dirty_slots = 0;
        self.codes.clear();
        self.deployed_code_cache.clear();
        self.bal_seeded_code_hashes.clear();
        self.code_metadata.clear();
        Ok(CompactAccountUpdateBatch {
            accounts,
            storage_slots,
        })
    }

    pub fn get_state_transitions_tx(&mut self) -> Result<Vec<AccountUpdate>, VMError> {
        self.get_state_transitions_tx_compact()
            .map(CompactAccountUpdateBatch::into_account_updates)
    }

    pub fn get_state_transitions_tx_compact(
        &mut self,
    ) -> Result<CompactAccountUpdateBatch, VMError> {
        if self.dirty_accounts.is_empty() {
            self.pending_dirty_slots = 0;
            return Ok(CompactAccountUpdateBatch::default());
        }
        let mut dirty_addresses = std::mem::take(&mut self.dirty_accounts);
        let pending_slots = self.pending_dirty_slots;
        self.pending_dirty_slots = 0;
        if dirty_addresses.len() > 1 {
            dirty_addresses.sort_unstable();
            dirty_addresses.dedup();
        }
        let mut accounts: Vec<CompactAccountUpdate> = Vec::with_capacity(dirty_addresses.len());
        let mut storage_slots: Vec<(H256, U256)> = Vec::new();

        for &address in &dirty_addresses {
            let Some(new_state_account) = self.current_accounts_state.get_mut(&address) else {
                continue;
            };
            if new_state_account.is_unmodified() {
                // Reverted back to unmodified: drain any dirty flags left by rolled-back writes,
                // cap retained dirty_slots capacity, and keep the account warm in current cache.
                new_state_account.storage.drain_dirty_and_cap();
                continue;
            }
            // Single mutable lookup into the diff baseline avoids a second hash probe when
            // updating account header fields below.
            let initial_state_account =
                self.initial_accounts_state
                    .get_mut(&address)
                    .ok_or_else(|| {
                        VMError::from(InternalError::Custom(format!(
                            "Failed to get account {address} from immutable cache",
                        )))
                    })?;

            let mut acc_info_updated = false;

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

            // 2. Storage has been updated if the current value is different from the pre-flush baseline.
            let storage_start = storage_slots.len();

            if destroyed_this_batch || baseline_destroyed {
                for (key, _) in new_state_account.storage.dirty_slots.drain(..) {
                    if let Some(entry) = new_state_account.storage.entries.get_mut(&key) {
                        entry.flags &= !SLOT_FLAG_DIRTY;
                    }
                }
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
                        if storage_slots.capacity() == 0 {
                            storage_slots.reserve(pending_slots.clamp(4, 4_096));
                        }
                        storage_slots.push((*key, *new_value));
                    }
                }
            } else if !new_state_account.storage.dirty_slots.is_empty() {
                // Fast O(dirty) path: drain per-account deduplicated `(key, baseline)` log
                // directly into the flat arena without allocating or hashing a per-account map.
                let has_initial_storage = !initial_state_account.storage.is_empty();
                for (key, baseline) in new_state_account.storage.dirty_slots.drain(..) {
                    if let Some(entry) = new_state_account.storage.entries.get_mut(&key)
                        && entry.is_dirty()
                    {
                        entry.flags &= !SLOT_FLAG_DIRTY;
                        if entry.current != baseline {
                            if storage_slots.capacity() == 0 {
                                storage_slots.reserve(pending_slots.clamp(4, 4_096));
                            }
                            storage_slots.push((key, entry.current));
                            if has_initial_storage {
                                initial_state_account
                                    .storage
                                    .entries
                                    .insert(key, SlotEntry::new(entry.current));
                            }
                        }
                    }
                }
            } else if !initial_state_account.storage.is_empty() {
                // Fallback when `initial_accounts_state.storage` was pre-populated directly
                // (e.g. `new_with_account_state` or direct test mutations bypassing `write_slot`).
                // Clean store-loaded slots absent from a partial seed are unchanged reads; skip them.
                for (key, new_value) in &new_state_account.storage {
                    if let Some(old_entry) = initial_state_account.storage.entries.get_mut(key)
                        && *new_value != old_entry.current
                    {
                        if storage_slots.capacity() == 0 {
                            storage_slots.reserve(pending_slots.clamp(4, 4_096));
                        }
                        storage_slots.push((*key, *new_value));
                        old_entry.current = *new_value;
                    }
                }
            }

            if baseline_destroyed && currently_destroyed {
                for (key, old_value) in &initial_state_account.storage {
                    if !old_value.is_zero() && !new_state_account.storage.contains_key(key) {
                        if storage_slots.capacity() == 0 {
                            storage_slots.reserve(pending_slots.clamp(4, 4_096));
                        }
                        storage_slots.push((*key, ZERO_U256));
                    }
                }
            }

            let storage_len = storage_slots.len().saturating_sub(storage_start);
            let storage_updated = storage_len > 0;

            // Cap retained per-account `dirty_slots` capacity after spikes.
            const MAX_RETAINED_DIRTY_SLOTS_CAP: usize = 512;
            if new_state_account.storage.dirty_slots.capacity() > MAX_RETAINED_DIRTY_SLOTS_CAP {
                new_state_account.storage.dirty_slots = Vec::new();
            }

            let info = acc_info_updated.then(|| new_state_account.info.clone());

            let (removed, info) = match self.empty_account_rule {
                // "At the end of the transaction, any account touched by the execution of
                // that transaction which is now empty SHALL instead become non-existent
                // (i.e. deleted)." No empty account is left after the Merge (EIP-7523), so
                // only one that just became empty can be deleted.
                EmptyAccountRule::NoneLeft => (
                    new_state_account.is_empty() && !initial_state_account.is_empty(),
                    info,
                ),
                // Before the Merge an empty account touched here may have been in the
                // state since before EIP-161, and goes now.
                EmptyAccountRule::DeleteTouched => (
                    new_state_account.is_empty() && initial_state_account.exists,
                    info,
                ),
                // Before EIP-161 an account a transaction brings into existence stays,
                // empty or not, and only a self-destruct removes one.
                EmptyAccountRule::Keep if new_state_account.exists => (
                    false,
                    if initial_state_account.exists {
                        info
                    } else {
                        Some(new_state_account.info.clone())
                    },
                ),
                EmptyAccountRule::Keep => (initial_state_account.exists, info),
            };

            if !removed && info.is_none() && !storage_updated && !removed_storage {
                if !currently_destroyed && !baseline_destroyed {
                    // Never evict a live account from `current_accounts_state`: its `storage`
                    // table is the single source of truth for committed writes from earlier txs
                    // in this block. Simply restore header metadata from `initial_state_account`.
                    new_state_account.has_storage = initial_state_account.has_storage;
                    new_state_account.exists = initial_state_account.exists;
                    new_state_account.status = AccountStatus::Unmodified;
                } else {
                    self.current_accounts_peak_cap = self
                        .current_accounts_peak_cap
                        .max(self.current_accounts_state.capacity());
                    self.current_accounts_state.remove(&address);
                    self.has_evicted_current_accounts = true;
                }
                continue;
            }

            if currently_destroyed || baseline_destroyed || removed {
                self.current_accounts_peak_cap = self
                    .current_accounts_peak_cap
                    .max(self.current_accounts_state.capacity());
                if let Some(mut removed_account) = self.current_accounts_state.remove(&address) {
                    self.has_evicted_current_accounts = true;
                    removed_account.storage.scrub_tx_metadata();
                    if !matches!(
                        removed_account.status,
                        AccountStatus::Destroyed | AccountStatus::DestroyedModified
                    ) {
                        initial_state_account.info = removed_account.info;
                        initial_state_account.status = AccountStatus::Unmodified;
                        if removed {
                            // A deleted account leaves the state with its storage.
                            initial_state_account.exists = false;
                            initial_state_account.has_storage = false;
                        } else {
                            initial_state_account.has_storage = removed_account.has_storage;
                            initial_state_account.exists = removed_account.exists;
                        }
                        if removed_storage || removed {
                            initial_state_account.storage.clear();
                        } else {
                            initial_state_account
                                .storage
                                .extend(removed_account.storage);
                        }
                    } else {
                        if removed {
                            removed_account.exists = false;
                            removed_account.has_storage = false;
                        }
                        *initial_state_account = removed_account;
                    }
                }
            } else {
                // Per-slot baselines were drained above; update baseline header fields and keep
                // `new_state_account` warm in `current_accounts_state` as the single source of truth.
                if info.is_some() {
                    initial_state_account.info = new_state_account.info.clone();
                }
                initial_state_account.status = AccountStatus::Unmodified;
                initial_state_account.has_storage = new_state_account.has_storage;
                initial_state_account.exists = new_state_account.exists;
                new_state_account.status = AccountStatus::Unmodified;
            }

            accounts.push(CompactAccountUpdate {
                address,
                removed,
                info,
                code,
                storage_start,
                storage_len,
                removed_storage,
            });
        }

        // Reuse scratch buffer capacity across flushes (capped to avoid retaining huge spikes).
        dirty_addresses.clear();
        if dirty_addresses.capacity() <= 1024 {
            self.dirty_accounts = dirty_addresses;
        }

        Ok(CompactAccountUpdateBatch {
            accounts,
            storage_slots,
        })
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
        self.increase_account_balance_returning_code_hash(address, increase)
            .map(|_| ())
    }

    /// Like [`Self::increase_account_balance`], returning the account's `code_hash` from the
    /// same lookup (used by `DefaultHook::prepare_execution` to avoid a second `get_account(to)`
    /// probe in `set_bytecode_and_code_address` on nonzero-value transfers/calls).
    ///
    /// Caller must ensure `!increase.is_zero()`.
    #[inline]
    pub(crate) fn increase_account_balance_returning_code_hash(
        &mut self,
        address: Address,
        increase: U256,
    ) -> Result<H256, InternalError> {
        debug_assert!(!increase.is_zero());
        let account = self.get_account_mut(address)?;

        // Get initial balance and code_hash BEFORE modification (avoids duplicate lookup)
        let initial_balance = account.info.balance;
        let code_hash = account.info.code_hash;

        // Modify balance
        account.info.balance = initial_balance
            .checked_add(increase)
            .ok_or(InternalError::Overflow)?;
        let new_balance = account.info.balance;
        self.db.observe_balance_increase(address, new_balance);

        // Record initial and changed balance for BAL
        if let Some(recorder) = self.db.bal_recorder.as_mut() {
            recorder.set_initial_balance(address, initial_balance);
            recorder.record_balance_change(address, new_balance);
        }

        Ok(code_hash)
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
        } else if self.env.config.fork < Fork::Paris {
            self.touch_account(to)?;
        }

        Ok(())
    }

    /// Before the Merge every message call reaches its target whatever value it moves:
    /// it brings the account into existence before Spurious Dragon and touches it for
    /// EIP-161 after. A frame that fails undoes the touch with the rest of its state.
    pub fn touch_account(&mut self, address: Address) -> Result<(), InternalError> {
        self.get_account_mut(address)?;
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

    /// SSTORE-specialized storage access path for non-resident slots (or when `validation_observer`
    /// is active): fetches the slot, marks it warm + captures `original` in [`SlotEntry`] (or
    /// `Substate::accessed_storage_slots` for uncached `DestroyedModified`), and returns
    /// `(current_value, original_value, was_cold)`.
    #[inline(always)]
    pub fn access_storage_slot_for_sstore(
        &mut self,
        address: Address,
        key: H256,
    ) -> Result<(U256, U256, bool), InternalError> {
        let tx_epoch = self.tx_epoch;
        if let Some(account) = self.db.current_accounts_state.get_mut(&address)
            && let Some(entry) = account.storage.entries.get_mut(&key)
        {
            let current_value = entry.current;
            let was_warm_entry = entry.is_warm(tx_epoch);
            let was_cold = if was_warm_entry {
                false
            } else {
                let pre_warmed = self.substate.has_access_list_slots
                    && self
                        .substate
                        .accessed_storage_slots
                        .get(&(address, key))
                        .is_some_and(|s| s.warm);
                entry.sync_epoch(tx_epoch);
                entry.flags |= SLOT_FLAG_WARM;
                if !pre_warmed {
                    if !self.substate.checkpoints.is_empty() {
                        self.substate
                            .journal
                            .push(crate::vm::SubstateJournalEntry::AccessedSlot(address, key));
                    }
                    true
                } else {
                    false
                }
            };
            entry.sync_epoch(tx_epoch);
            let original_value = if (entry.flags & SLOT_FLAG_HAS_ORIGINAL) != 0 {
                self.substate
                    .tx_originals
                    .get(usize::try_from(entry.original_idx).map_err(|_| InternalError::Slicing)?)
                    .copied()
                    .ok_or(InternalError::Slicing)?
            } else {
                entry.original_idx = self.substate.record_tx_original(current_value)?;
                entry.flags |= SLOT_FLAG_HAS_ORIGINAL;
                if !self.substate.checkpoints.is_empty() {
                    self.substate
                        .journal
                        .push(crate::vm::SubstateJournalEntry::SlotOriginal(address, key));
                }
                current_value
            };
            if (entry.flags & SLOT_FLAG_READ_RECORDED) == 0
                && !self.db.reads_paused
                && let Some(reads) = self.db.tx_reads.as_mut()
            {
                reads.slots.entry((address, key)).or_insert(current_value);
                entry.flags |= SLOT_FLAG_READ_RECORDED;
            }
            return Ok((current_value, original_value, was_cold));
        }

        // Slot not yet in `account.storage.entries`: check access list / fallback warmth first.
        let pre_warmed = self.substate.has_access_list_slots
            && self
                .substate
                .accessed_storage_slots
                .get(&(address, key))
                .is_some_and(|s| s.warm);
        let current_value = self.db.fetch_and_insert_warm_slot(
            address,
            key,
            tx_epoch,
            Some(&mut self.substate.tx_originals),
            None,
        )?;
        let was_cold = !pre_warmed;
        if !self.substate.checkpoints.is_empty() {
            if was_cold {
                self.substate
                    .journal
                    .push(crate::vm::SubstateJournalEntry::AccessedSlot(address, key));
            }
            self.substate
                .journal
                .push(crate::vm::SubstateJournalEntry::SlotOriginal(address, key));
        }
        Ok((current_value, current_value, was_cold))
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
        let need_pool = account.storage.entries.capacity() == 0;
        let newly_dirty = if need_pool {
            let recycled = self.db.storage_map_pool.0.pop();
            let acc = self
                .db
                .current_accounts_state
                .get_mut(&address)
                .ok_or(InternalError::AccountNotFound)?;
            if let Some(recycled) = recycled {
                debug_assert!(recycled.is_empty());
                acc.storage.entries = recycled;
            }
            let prev_len = acc.storage.dirty_slots.len();
            acc.storage.write_slot(key, new_value, current_value);
            acc.storage.dirty_slots.len() > prev_len
        } else {
            let prev_len = account.storage.dirty_slots.len();
            account.storage.write_slot(key, new_value, current_value);
            account.storage.dirty_slots.len() > prev_len
        };
        if newly_dirty {
            self.db.pending_dirty_slots = self.db.pending_dirty_slots.saturating_add(1);
        }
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

    /// A database that outlives a flush SHALL answer, after an account is synced with the state
    /// the store now holds, as one opened on it: its header, whether it exists and has storage,
    /// and the slots written, wherever it is cached; and SHALL keep the slots it had read. One
    /// that is cached nowhere stays so.
    #[test]
    fn a_synced_account_is_as_loaded_from_the_store() {
        let mut db = GeneralizedDatabase::new(Arc::new(OneAccount));
        let [read, written, unread] = [1, 2, 3].map(H256::from_low_u64_be);
        db.get_account(holder()).unwrap();
        db.storage_value(holder(), read).unwrap();
        db.storage_value(holder(), written).unwrap();
        assert!(!db.current_accounts_state[&holder()].has_storage);

        let state = AccountState {
            nonce: 7,
            balance: U256::from(70),
            storage_root: H256::repeat_byte(0xab),
            ..Default::default()
        };
        let slots = [(written, U256::from(9)), (unread, U256::from(9))];
        db.sync_account(holder(), state, slots.into_iter());
        for cache in [&db.current_accounts_state, &db.initial_accounts_state] {
            let account = &cache[&holder()];
            let loaded = LevmAccount::from(state);
            assert_eq!(account.info, loaded.info);
            assert!(account.has_storage && account.exists && account.is_unmodified());
        }
        let account = &db.current_accounts_state[&holder()];
        assert_eq!(account.storage.get(&read), Some(&U256::from(5)));
        assert_eq!(account.storage.get(&written), Some(&U256::from(9)));
        assert_eq!(account.storage.get(&unread), None, "left to the store");
        assert!(db.get_state_transitions_tx().unwrap().is_empty());

        db.sync_account(holder(), AccountState::default(), [].into_iter());
        let account = &db.current_accounts_state[&holder()];
        assert!(!account.has_storage && !account.exists);

        let other = Address::repeat_byte(2);
        db.sync_account(other, state, [].into_iter());
        assert!(!db.current_accounts_state.contains_key(&other));
        assert!(!db.initial_accounts_state.contains_key(&other));
    }

    /// An account destroyed and flushed SHALL leave nothing behind once forgotten: the baseline
    /// the flush keeps for it says it is gone, whatever the store holds by now.
    #[test]
    fn a_forgotten_account_is_loaded_from_the_store_again() {
        let mut db = GeneralizedDatabase::new(Arc::new(OneAccount));
        db.get_account(holder()).unwrap();
        db.storage_value(holder(), H256::zero()).unwrap();
        db.get_account_mut(holder()).unwrap().info = AccountInfo::default();
        let updates = db.get_state_transitions_tx().unwrap();
        assert!(updates[0].removed);
        assert!(!db.current_accounts_state.contains_key(&holder()));
        let emptied = db.get_account(holder()).unwrap();
        assert!(emptied.is_empty() && !emptied.exists, "flushed baseline");

        db.forget_account(holder());
        assert!(!db.current_accounts_state.contains_key(&holder()));
        assert!(!db.initial_accounts_state.contains_key(&holder()));
        assert!(!db.parent_storage_meta.contains_key(&holder()));
        let loaded = db.get_account(holder()).unwrap();
        assert_eq!(loaded.info.nonce, 1);
        assert!(loaded.storage.is_empty());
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
        db.write_storage_slot(holder(), write_key, U256::from(42), U256::from(5))
            .unwrap();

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
        db.write_storage_slot(holder(), write_key, U256::from(5), U256::from(42))
            .unwrap();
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

        // Empty flush fast path resets pending_dirty_slots and returns empty.
        db.pending_dirty_slots = 1;
        assert!(db.get_state_transitions_tx().unwrap().is_empty());
        assert_eq!(db.pending_dirty_storage_len(), 0);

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
        db.write_storage_slot(contract, slot_a, U256::from(11), U256::from(5))
            .unwrap();
        db.write_storage_slot(contract, slot_b, U256::from(22), U256::from(5))
            .unwrap();
        db.write_storage_slot(contract, slot_reverted, U256::from(99), U256::from(5))
            .unwrap();
        db.write_storage_slot(contract, slot_reverted, U256::from(5), U256::from(99))
            .unwrap();
        db.dirty_accounts.push(contract);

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
        db.write_storage_slot(contract, slot_a, U256::from(11), U256::from(11))
            .unwrap();
        db.write_storage_slot(contract, slot_b, U256::from(33), U256::from(22))
            .unwrap();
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

    #[test]
    fn pending_dirty_storage_len_normal() {
        let mut db = GeneralizedDatabase::new(Arc::new(OneAccount));
        db.enable_streaming_dirty_storage();
        assert_eq!(db.pending_dirty_storage_len(), 0);

        let addr = holder();
        db.write_storage_slot(
            addr,
            H256::from_low_u64_be(1),
            U256::from(10),
            U256::from(5),
        )
        .unwrap();
        db.write_storage_slot(
            addr,
            H256::from_low_u64_be(2),
            U256::from(20),
            U256::from(5),
        )
        .unwrap();
        assert_eq!(db.pending_dirty_storage_len(), 2);
    }

    #[test]
    fn pending_dirty_storage_len_deduplicated() {
        let mut db = GeneralizedDatabase::new(Arc::new(OneAccount));
        db.enable_streaming_dirty_storage();

        let addr = holder();
        let slot = H256::from_low_u64_be(42);
        db.write_storage_slot(addr, slot, U256::from(10), U256::from(5))
            .unwrap();
        db.write_storage_slot(addr, slot, U256::from(20), U256::from(10))
            .unwrap();
        assert_eq!(db.pending_dirty_storage_len(), 1);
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
        db1.pending_dirty_slots = 1;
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
        assert_eq!(db2.pending_dirty_storage_len(), 0);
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

    #[test]
    fn get_state_transitions_tx_compact_handles_overwrites_clears_and_destroy_recreate() {
        let mut db = GeneralizedDatabase::new(Arc::new(OneAccount));
        let contract = Address::from_low_u64_be(0x10);
        let ephemeral = Address::from_low_u64_be(0x20);
        let empty_eoa = Address::from_low_u64_be(0x30);
        let slot_overwrite = H256::from_low_u64_be(1);
        let slot_clear = H256::from_low_u64_be(2);
        let slot_revert = H256::from_low_u64_be(3);

        // Seed initial state:
        // - contract: non-empty with slot_clear = 55, slot_revert = 77
        // - ephemeral: non-empty with has_storage = true, to be destroyed + recreated
        // - empty_eoa: balance = 10, will be drained to 0 (EIP-161 removal)
        let mut c_acc = LevmAccount {
            info: AccountInfo {
                balance: U256::from(1),
                nonce: 1,
                ..Default::default()
            },
            has_storage: true,
            exists: true,
            ..Default::default()
        };
        c_acc.storage.insert(slot_clear, U256::from(55));
        c_acc.storage.insert(slot_revert, U256::from(77));
        db.initial_accounts_state.insert(contract, c_acc.clone());
        db.current_accounts_state.insert(contract, c_acc);

        let e_acc = LevmAccount {
            info: AccountInfo {
                balance: U256::from(5),
                nonce: 1,
                ..Default::default()
            },
            has_storage: true,
            exists: true,
            ..Default::default()
        };
        db.initial_accounts_state.insert(ephemeral, e_acc.clone());
        db.current_accounts_state.insert(ephemeral, e_acc);

        let eoa_acc = LevmAccount {
            info: AccountInfo {
                balance: U256::from(10),
                nonce: 0,
                ..Default::default()
            },
            has_storage: false,
            exists: true,
            ..Default::default()
        };
        db.initial_accounts_state.insert(empty_eoa, eoa_acc.clone());
        db.current_accounts_state.insert(empty_eoa, eoa_acc);

        // Mutate contract: overwrite slot_overwrite twice, clear slot_clear to 0, revert slot_revert back to 77.
        {
            let acc = db.current_accounts_state.get_mut(&contract).unwrap();
            acc.mark_modified();
            acc.storage
                .write_slot(slot_overwrite, U256::from(100), ZERO_U256);
            acc.storage
                .write_slot(slot_overwrite, U256::from(200), ZERO_U256);
            acc.storage
                .write_slot(slot_clear, ZERO_U256, U256::from(55));
            acc.storage
                .write_slot(slot_revert, U256::from(999), U256::from(77));
            acc.storage
                .write_slot(slot_revert, U256::from(77), U256::from(77));
            db.dirty_accounts.push(contract);
            db.pending_dirty_slots += 3;
        }
        // Destroy and recreate ephemeral with a fresh slot write.
        {
            let acc = db.current_accounts_state.get_mut(&ephemeral).unwrap();
            acc.status = AccountStatus::DestroyedModified;
            acc.storage = crate::account::AccountStorage::default();
            acc.storage
                .write_slot(slot_overwrite, U256::from(42), ZERO_U256);
            acc.info.balance = U256::from(9);
            db.dirty_accounts.push(ephemeral);
            db.pending_dirty_slots += 1;
        }
        // Drain empty_eoa to empty (EIP-161 removal).
        {
            let acc = db.current_accounts_state.get_mut(&empty_eoa).unwrap();
            acc.mark_modified();
            acc.info.balance = ZERO_U256;
            db.dirty_accounts.push(empty_eoa);
        }

        let batch = db.get_state_transitions_tx_compact().unwrap();
        assert_eq!(batch.accounts.len(), 3);

        // Verify contract: slot_overwrite=200 (once!), slot_clear=0, slot_revert omitted.
        let c_upd = batch
            .accounts
            .iter()
            .find(|u| u.address == contract)
            .unwrap();
        assert!(!c_upd.removed);
        assert!(!c_upd.removed_storage);
        let c_slots = batch.storage_slice(c_upd);
        assert_eq!(c_slots.len(), 2);
        assert!(c_slots.contains(&(slot_overwrite, U256::from(200))));
        assert!(c_slots.contains(&(slot_clear, ZERO_U256)));

        // Verify ephemeral: removed_storage = true, not removed, fresh slot_overwrite = 42.
        let e_upd = batch
            .accounts
            .iter()
            .find(|u| u.address == ephemeral)
            .unwrap();
        assert!(!e_upd.removed);
        assert!(e_upd.removed_storage);
        assert_eq!(
            batch.storage_slice(e_upd),
            &[(slot_overwrite, U256::from(42))]
        );

        // Verify empty_eoa: removed = true, empty storage.
        let eoa_upd = batch
            .accounts
            .iter()
            .find(|u| u.address == empty_eoa)
            .unwrap();
        assert!(eoa_upd.removed);
        assert!(batch.storage_slice(eoa_upd).is_empty());

        // Second flush with no further mutations is empty.
        assert!(db.get_state_transitions_tx_compact().unwrap().is_empty());
    }

    #[test]
    fn same_store_as_weak_is_aba_free_even_for_zst_and_invalidates_hints_on_swap() {
        #[derive(Clone, Copy)]
        struct ZstStore;
        impl Database for ZstStore {
            fn get_account_state(&self, _address: Address) -> Result<AccountState, DatabaseError> {
                Ok(AccountState::default())
            }
            fn get_storage_value(
                &self,
                _address: Address,
                _key: H256,
            ) -> Result<U256, DatabaseError> {
                Ok(U256::zero())
            }
            fn get_block_hash(&self, _block_number: u64) -> Result<H256, DatabaseError> {
                Ok(H256::zero())
            }
            fn get_chain_config(&self) -> Result<ethrex_common::types::ChainConfig, DatabaseError> {
                Ok(ethrex_common::types::ChainConfig::default())
            }
            fn get_account_code(&self, _code_hash: H256) -> Result<Code, DatabaseError> {
                Ok(Code::default())
            }
            fn get_code_metadata(&self, _code_hash: H256) -> Result<CodeMetadata, DatabaseError> {
                Ok(CodeMetadata { length: 0 })
            }
        }

        let a: Arc<dyn Database> = Arc::new(ZstStore);
        let a_clone = Arc::clone(&a);
        let b: Arc<dyn Database> = Arc::new(ZstStore);
        let weak_a = Some(Arc::downgrade(&a));

        assert!(same_store_as_weak(&weak_a, &a));
        assert!(same_store_as_weak(&weak_a, &a_clone));
        assert!(!same_store_as_weak(&weak_a, &b));
        assert!(!same_store_as_weak(&None, &a));

        // Even after dropping every strong reference to `a`, `weak_a` keeps its `ArcInner`
        // control block allocated so a freshly allocated ZST `Arc` cannot reuse its address.
        drop(a);
        drop(a_clone);
        let c: Arc<dyn Database> = Arc::new(ZstStore);
        assert!(!same_store_as_weak(&weak_a, &c));

        // Direct store replacement invalidates `parent_storage_meta` on the next cold read.
        let addr = Address::from_low_u64_be(0xCAFE);
        let slot = H256::from_low_u64_be(7);
        let mut db = GeneralizedDatabase::new(Arc::clone(&b));
        db.parent_storage_meta
            .insert(addr, (H256::repeat_byte(0xAA), None));
        db.parent_storage_meta_store = Some(Arc::downgrade(&b));
        db.store = Arc::clone(&c);
        let val = GeneralizedDatabase::resolve_cold_slot_value(
            &AccountStatus::Unmodified,
            addr,
            slot,
            None,
            &db.store,
            &mut db.parent_storage_meta,
            &mut db.parent_storage_meta_store,
            &db.initial_accounts_state,
            &db.shared_base,
            #[cfg(feature = "rayon")]
            &db.lazy_bal,
        )
        .unwrap();
        assert_eq!(val, U256::zero());
        assert!(db.parent_storage_meta.is_empty());
        assert!(db.parent_storage_meta_store.is_none());
    }

    #[test]
    fn resolve_cold_slot_value_respects_direct_initial_state_seed_and_destroyed_status() {
        let addr = Address::from_low_u64_be(0xBEEF);
        let slot_seeded = H256::from_low_u64_be(1);
        let slot_shared = H256::from_low_u64_be(2);
        let slot_store = H256::from_low_u64_be(3);

        struct ConstStore;
        impl Database for ConstStore {
            fn get_account_state(&self, _address: Address) -> Result<AccountState, DatabaseError> {
                Ok(AccountState::default())
            }
            fn get_storage_value(
                &self,
                _address: Address,
                _key: H256,
            ) -> Result<U256, DatabaseError> {
                Ok(U256::from(333))
            }
            fn get_block_hash(&self, _block_number: u64) -> Result<H256, DatabaseError> {
                Ok(H256::zero())
            }
            fn get_chain_config(&self) -> Result<ethrex_common::types::ChainConfig, DatabaseError> {
                Ok(ethrex_common::types::ChainConfig::default())
            }
            fn get_account_code(&self, _code_hash: H256) -> Result<Code, DatabaseError> {
                Ok(Code::default())
            }
            fn get_code_metadata(&self, _code_hash: H256) -> Result<CodeMetadata, DatabaseError> {
                Ok(CodeMetadata { length: 0 })
            }
        }

        let mut db = GeneralizedDatabase::new(Arc::new(ConstStore));
        // Direct mutation of `pub initial_accounts_state` without eviction flag set.
        let mut init_acc = LevmAccount::default();
        init_acc.storage.insert(slot_seeded, U256::from(111));
        db.initial_accounts_state.insert(addr, init_acc);

        let mut shared = CacheDB::default();
        let mut shared_acc = LevmAccount::default();
        shared_acc.storage.insert(slot_shared, U256::from(222));
        shared.insert(addr, shared_acc);
        db.shared_base = Some(Arc::new(shared));

        // 1. Direct initial_accounts_state seed wins over store.
        let v1 = GeneralizedDatabase::resolve_cold_slot_value(
            &AccountStatus::Unmodified,
            addr,
            slot_seeded,
            None,
            &db.store,
            &mut db.parent_storage_meta,
            &mut db.parent_storage_meta_store,
            &db.initial_accounts_state,
            &db.shared_base,
            #[cfg(feature = "rayon")]
            &db.lazy_bal,
        )
        .unwrap();
        assert_eq!(v1, U256::from(111));

        // 2. shared_base wins over store.
        let v2 = GeneralizedDatabase::resolve_cold_slot_value(
            &AccountStatus::Unmodified,
            addr,
            slot_shared,
            None,
            &db.store,
            &mut db.parent_storage_meta,
            &mut db.parent_storage_meta_store,
            &db.initial_accounts_state,
            &db.shared_base,
            #[cfg(feature = "rayon")]
            &db.lazy_bal,
        )
        .unwrap();
        assert_eq!(v2, U256::from(222));

        // 3. Backing store fallback.
        let v3 = GeneralizedDatabase::resolve_cold_slot_value(
            &AccountStatus::Unmodified,
            addr,
            slot_store,
            None,
            &db.store,
            &mut db.parent_storage_meta,
            &mut db.parent_storage_meta_store,
            &db.initial_accounts_state,
            &db.shared_base,
            #[cfg(feature = "rayon")]
            &db.lazy_bal,
        )
        .unwrap();
        assert_eq!(v3, U256::from(333));

        // 4. Destroyed / DestroyedModified returns zero without consulting initial/shared/store.
        let v4 = GeneralizedDatabase::resolve_cold_slot_value(
            &AccountStatus::DestroyedModified,
            addr,
            slot_seeded,
            None,
            &db.store,
            &mut db.parent_storage_meta,
            &mut db.parent_storage_meta_store,
            &db.initial_accounts_state,
            &db.shared_base,
            #[cfg(feature = "rayon")]
            &db.lazy_bal,
        )
        .unwrap();
        assert_eq!(v4, U256::zero());
    }
}
