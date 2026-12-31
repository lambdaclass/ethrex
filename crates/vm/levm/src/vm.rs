use crate::{
    TransientStorage,
    call_frame::{
        CallFrame, Stack, StateJournal, StateJournalCheckpoint, return_call_frames_to_pool,
        take_pooled_call_frames,
    },
    db::gen_db::GeneralizedDatabase,
    debug::DebugMode,
    environment::Environment,
    errors::{
        ContextResult, ExceptionalHalt, ExecutionReport, InternalError, OpcodeResult, TxResult,
        VMError,
    },
    gas_cost::{
        STATE_BYTES_PER_AUTH_BASE, STATE_BYTES_PER_NEW_ACCOUNT, STATE_BYTES_PER_STORAGE_SET,
        cost_per_state_byte as compute_cost_per_state_byte,
    },
    hooks::{
        default_hook::{DefaultHook, validate_max_fee_per_blob_gas_fields},
        hook::{Hook, VmHooks},
    },
    memory::{CallData, Memory, ReturnData},
    opcode_tracer::{LevmOpcodeTracer, OpcodeTracerCheckpoint},
    opcodes::{OpCodeFn, Opcode},
    precompiles::{
        self, SIZE_PRECOMPILES_CANCUN, SIZE_PRECOMPILES_PRAGUE, SIZE_PRECOMPILES_PRE_CANCUN,
    },
    tracing::{CallTracerCheckpoint, LevmCallTracer},
    utils::word_to_address,
    validation_observer::ValidationObserver,
};
use bytes::Bytes;
use ethrex_common::seeded_hash::{SeededHashMap, SeededHashSet};
use ethrex_common::{
    Address, BigEndianHash, H256, U256,
    tracing::CallType,
    types::{
        AccessListEntry, Code, Fork, Frame, FrameMode, InitcodeBuffer, Log, Transaction, TxType,
        block_access_list::{BlockAccessListCheckpoint, TxCheckpoint},
        fee_config::FeeConfig,
    },
    utils::u256_to_h256,
};
use ethrex_crypto::Crypto;
use rustc_hash::{FxHashMap, FxHashSet};
use std::{
    cell::OnceCell,
    collections::{BTreeMap, BTreeSet},
    mem,
    mem::size_of,
    sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
};

/// Storage mapping from slot key to value.
pub type Storage = FxHashMap<U256, H256>;

/// Per-slot warm flag + transaction-start original value, co-located in a single flat map so
/// `SLOAD` takes 1 probe and `SSTORE` reads/sets warmth + captures original in 1 probe instead of 4.
#[derive(Debug, Clone, Copy, Default)]
pub struct SlotAccess {
    pub warm: bool,
    pub original: Option<U256>,
}

/// Addresses accessed by a transaction (EIP-2929). Seeded: contracts choose which
/// addresses they touch.
pub type AccessedAddresses = SeededHashSet<Address>;
/// Storage slots accessed by a transaction (EIP-2929) co-located with their tx-start original
/// value for SSTORE gas accounting. Seeded: contracts choose the slot keys.
pub type AccessedStorageSlots = SeededHashMap<(Address, H256), SlotAccess>;

/// Specifies whether the VM operates in L1 or L2 mode.
#[derive(Debug, Clone, Copy, Default)]
pub enum VMType {
    /// Standard Ethereum L1 execution.
    #[default]
    L1,
    /// L2 rollup execution with additional fee handling.
    L2(FeeConfig),
}

/// Execution substate that tracks changes during transaction execution.
///
/// The substate maintains all information that may need to be reverted if a
/// call fails, including:
/// - Self-destructed accounts
/// - Accessed addresses and storage slots (for EIP-2929 gas accounting)
/// - Created accounts
/// - Gas refunds
/// - Transient storage (EIP-1153)
/// - Event logs
///
/// # Backup Mechanism
///
/// The substate supports checkpointing via [`push_backup`] and restoration via
/// [`revert_backup`] or commitment via [`commit_backup`]. This is used to handle
/// nested calls where inner calls may fail and need to be reverted.
///
/// Most fields are private by design. The backup mechanism only works correctly
/// if data modifications are append-only.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum SubstateJournalEntry {
    Selfdestruct(Address),
    AccessedAddress(Address),
    AccessedSlot(Address, H256),
    SlotOriginal(Address, H256),
    CreatedAccount(Address),
}

const _: () = assert!(size_of::<SubstateJournalEntry>() <= 64);

/// What an execution accessed, for the access list built from it: every account and storage slot
/// it named, though a revert made it cold again, it was warm from the start and so never entered
/// the accessed set, or the opcode failed before the access. The next run may not revert or fail
/// there.
#[derive(Debug, Default)]
pub(crate) struct KeptAccesses {
    addresses: BTreeSet<Address>,
    slots: BTreeSet<(Address, H256)>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct SubstateCheckpoint {
    journal_len: usize,
    logs_len: usize,
    refunded_gas: u64,
    transient_journal_len: usize,
    tx_originals_len: usize,
}

#[derive(Debug, Default)]
pub struct Substate {
    /// Undo journal for reverting nested call-frame substate mutations on failure.
    /// Committing a sub-call is O(1) (just pops a checkpoint); lookups are O(1) flat map hits.
    pub(crate) journal: Vec<SubstateJournalEntry>,
    /// Stack of active checkpoints pushed by `push_backup`.
    pub(crate) checkpoints: Vec<SubstateCheckpoint>,
    /// Fork of the enclosing transaction. Lets the warmth helpers treat precompile addresses as
    /// always-warm without occupying a hashset slot (EIP-2929). Constant for a tx.
    fork: Fork,
    /// Accounts marked for self-destruction (deleted at end of transaction).
    selfdestruct_set: FxHashSet<Address>,
    /// Addresses warm for the whole transaction from its start: the sender and the recipient
    /// (or the created contract) per EIP-2929, and the coinbase from Shanghai on per EIP-3651,
    /// in that order: `[sender, coinbase, recipient]`. A slot the transaction does not use
    /// repeats the sender, so the check is three compares with no length. They are set before
    /// any checkpoint exists, so no revert can make them cold, and `add_accessed_address`
    /// never journals them. `None` on a `Substate` not built for a transaction.
    warm_tx_addresses: Option<[Address; 3]>,
    /// Addresses accessed during execution (for EIP-2929 warm/cold gas costs).
    /// Precompiles are NOT stored here; they are warm by construction (see `is_warm_precompile`).
    /// Neither are the transaction-entry addresses in `warm_tx_addresses`.
    accessed_addresses: AccessedAddresses,
    /// Storage slots accessed per address (for EIP-2929 warm/cold gas costs).
    /// On the normal execution hot path, warmth and tx-start originals live directly in each
    /// account's unified [`crate::account::SlotEntry`]; this map is populated only for EIP-2930
    /// initial access-list slots (~2% of txs) and standalone `Substate` callers.
    pub(crate) accessed_storage_slots: AccessedStorageSlots,
    /// True iff `accessed_storage_slots` may contain warm/original entries (e.g. from an
    /// EIP-2930 access list or standalone `Substate` API). Allows the hot path to skip probing
    /// `accessed_storage_slots` completely on ~98% of transactions.
    pub(crate) has_access_list_slots: bool,
    /// Flat per-tx table of EIP-2200/3529 transaction-start original storage values, indexed by
    /// `SlotEntry::original_idx` when `SLOT_FLAG_HAS_ORIGINAL` is set. Keeps `SlotEntry` at
    /// 48 bytes while preserving O(1) zero-hash-probe `SSTORE` lookups and exact LIFO
    /// truncation on nested `REVERT`.
    pub(crate) tx_originals: Vec<U256>,
    /// Addresses supplied in the transaction's initial EIP-2930 access list (preserved in
    /// `make_access_list` even when they have no accessed storage keys).
    initial_access_list_addresses: Vec<Address>,
    /// Accounts created during this transaction.
    created_accounts: FxHashSet<Address>,
    /// Accumulated gas refund (e.g., from storage clears).
    pub refunded_gas: u64,
    /// Transient storage (EIP-1153), cleared at end of transaction.
    pub(crate) transient_storage: TransientStorage,
    /// Separate undo journal for transient storage mutations, split out of `SubstateJournalEntry`
    /// so that the main journal entries fit in <= 64 bytes (down from ~96B with inline transient).
    pub(crate) transient_journal: Vec<((Address, U256), Option<U256>)>,
    /// Monotonic epoch bumped on checkpoint push/commit/revert and `clear_transient_storage`.
    /// Entries record the epoch of their first journaled write so repeated overwrites to the
    /// same `(Address, U256)` within one checkpoint interval emit at most one undo entry.
    /// Saturates at `u32::MAX` (disabling elision) so wrap-around can never alias an earlier frame.
    pub(crate) transient_journal_epoch: u32,
    /// Event logs emitted during execution.
    logs: Vec<Log>,
    /// Reusable scratch buffer for large custom-`Crypto` `KECCAK256` (>128B) and precompile
    /// (>256B) snapshots. Lives on `Substate` so `VM::new_pooled_with_substate` /
    /// `reclaim_into_with_substate` reuses its capacity across transactions on bump-allocated
    /// zkVM guests, wrapped in `std::sync::Mutex` so `Substate` preserves `Send + Sync`.
    pub(crate) keccak_scratch: std::sync::Mutex<Vec<u8>>,
    /// Set by `clear_for_pool` once every field is empty and cleared on any subsequent
    /// mutation/reuse so `reset_for_reuse` skips the redundant second clear pass on hot
    /// pooled transactions.
    pub(crate) clean_in_pool: bool,
    /// The accesses kept while an access list is built from the execution (see
    /// [`VM::keep_accesses_for_access_list`]). `None`, and never touched, on every other
    /// execution. Neither the gas nor the block access list reads them.
    kept_accesses: Option<Box<KeptAccesses>>,
}

const _: fn() = || {
    fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<Substate>();
};

impl Substate {
    pub fn from_accesses(
        fork: Fork,
        accessed_addresses: AccessedAddresses,
        accessed_storage_slots: AccessedStorageSlots,
    ) -> Self {
        Self::from_accesses_with_list(fork, accessed_addresses, accessed_storage_slots, Vec::new())
    }

    fn from_accesses_with_list(
        fork: Fork,
        accessed_addresses: AccessedAddresses,
        accessed_storage_slots: AccessedStorageSlots,
        initial_access_list_addresses: Vec<Address>,
    ) -> Self {
        let has_access_list_slots = !accessed_storage_slots.is_empty();
        Self {
            journal: Vec::new(),
            checkpoints: Vec::new(),
            fork,
            selfdestruct_set: FxHashSet::default(),
            warm_tx_addresses: None,
            accessed_addresses,
            accessed_storage_slots,
            has_access_list_slots,
            tx_originals: Vec::new(),
            initial_access_list_addresses,
            created_accounts: FxHashSet::default(),
            refunded_gas: 0,
            transient_storage: TransientStorage::default(),
            transient_journal: Vec::new(),
            transient_journal_epoch: 0,
            logs: Vec::new(),
            keccak_scratch: std::sync::Mutex::new(Vec::new()),
            clean_in_pool: false,
            kept_accesses: None,
        }
    }

    /// Whether `address` is a precompile that the EVM treats as warm from the start of the tx
    /// (EIP-2929), exactly matching the addresses `Substate::initialize` used to pre-seed.
    #[inline]
    fn is_warm_precompile(&self, address: &Address) -> bool {
        if address.0[..18] != [0u8; 18] {
            return false;
        }
        let n = u16::from_be_bytes([address.0[18], address.0[19]]);
        let max_contiguous: u64 = match self.fork {
            f if f >= Fork::Prague => SIZE_PRECOMPILES_PRAGUE,
            f if f >= Fork::Cancun => SIZE_PRECOMPILES_CANCUN,
            _ => SIZE_PRECOMPILES_PRE_CANCUN,
        };
        (n >= 1 && u64::from(n) <= max_contiguous) || (n == 0x100 && self.fork >= Fork::Osaka)
    }

    /// Whether `address` is one of the transaction-entry addresses in `warm_tx_addresses`.
    #[inline]
    fn is_inline_warm_address(&self, address: &Address) -> bool {
        match &self.warm_tx_addresses {
            // Non-short-circuit `|`: three compares and no branch between them.
            Some([sender, coinbase, recipient]) => {
                (sender == address) | (coinbase == address) | (recipient == address)
            }
            None => false,
        }
    }

    /// Whether `address` is the transaction's sender, or its recipient or the contract it
    /// creates.
    fn is_tx_sender_or_recipient(&self, address: &Address) -> bool {
        matches!(
            &self.warm_tx_addresses,
            Some([sender, _, recipient]) if sender == address || recipient == address
        )
    }

    /// Sets the sender and, from Shanghai on, the coinbase (EIP-3651) as warm for the whole
    /// transaction. The recipient slot repeats the sender until [`Self::warm_tx_recipient`]
    /// sets it.
    fn warm_tx_sender_and_coinbase(&mut self, origin: Address, coinbase: Address) {
        self.clean_in_pool = false;
        let coinbase = if self.fork >= Fork::Shanghai {
            coinbase
        } else {
            origin
        };
        self.warm_tx_addresses = Some([origin, coinbase, origin]);
    }

    /// Marks the transaction's recipient, or the contract a creation transaction deploys, as
    /// warm for the whole transaction (EIP-2929). Runs at transaction entry, before any
    /// checkpoint. On a `Substate` not built for a transaction, or once a checkpoint is open
    /// (where a revert must be able to undo the access), it uses the accessed set instead.
    pub(crate) fn warm_tx_recipient(&mut self, address: Address) {
        self.clean_in_pool = false;
        if self.checkpoints.is_empty()
            && let Some([_, _, recipient]) = &mut self.warm_tx_addresses
        {
            *recipient = address;
        } else {
            self.add_accessed_address(address);
        }
    }

    /// Number of active substate backup checkpoints.
    #[inline]
    pub(crate) fn backup_depth(&self) -> usize {
        self.checkpoints.len()
    }

    #[inline(always)]
    pub(crate) fn record_tx_original(&mut self, value: U256) -> Result<u32, InternalError> {
        self.clean_in_pool = false;
        let idx = u32::try_from(self.tx_originals.len()).map_err(|_| InternalError::Overflow)?;
        self.tx_originals.push(value);
        Ok(idx)
    }

    #[inline(always)]
    fn bump_transient_epoch(&mut self) {
        self.transient_journal_epoch = self.transient_journal_epoch.saturating_add(1);
    }

    /// Push a checkpoint that can be either reverted or committed. All data up to this point is
    /// still accessible.
    #[inline]
    pub fn push_backup(&mut self) {
        self.clean_in_pool = false;
        self.bump_transient_epoch();
        self.checkpoints.push(SubstateCheckpoint {
            journal_len: self.journal.len(),
            logs_len: self.logs.len(),
            refunded_gas: self.refunded_gas,
            transient_journal_len: self.transient_journal.len(),
            tx_originals_len: self.tx_originals.len(),
        });
    }

    /// Pop and merge with the last backup.
    ///
    /// Does nothing if the substate has no backup.
    #[inline]
    pub fn commit_backup(&mut self) {
        if self.checkpoints.pop().is_some() {
            self.bump_transient_epoch();
            if self.checkpoints.is_empty() {
                self.journal.clear();
                self.transient_journal.clear();
            }
        }
    }

    /// Discard current changes and revert to last backup (standalone `Substate` API).
    ///
    /// Callers with an attached [`VM`] / [`GeneralizedDatabase`] MUST call
    /// [`VM::revert_substate_backup`] so tx-local warmth and original-value flags on unified
    /// [`crate::account::SlotEntry`] records are rolled back alongside `Substate`.
    ///
    /// Does nothing if the substate has no backup.
    #[inline]
    pub fn revert_backup(&mut self) {
        let Some(cp) = self.checkpoints.pop() else {
            return;
        };
        self.refunded_gas = cp.refunded_gas;
        if self.logs.len() > cp.logs_len {
            self.truncate_logs_cold(cp.logs_len);
        }
        if self.transient_journal.len() <= cp.transient_journal_len
            && self.journal.len() <= cp.journal_len
        {
            self.bump_transient_epoch();
            return;
        }
        self.revert_backup_slow(cp, None, 0);
    }

    /// Discard current changes and revert to last backup, clearing tx-local warmth/original
    /// flags on unified [`crate::account::SlotEntry`] records in `db` as well as any fallback
    /// entries in `accessed_storage_slots`.
    #[inline(always)]
    pub(crate) fn revert_backup_with_db(&mut self, db: &mut GeneralizedDatabase, tx_epoch: u32) {
        let Some(cp) = self.checkpoints.pop() else {
            return;
        };
        self.refunded_gas = cp.refunded_gas;
        if self.logs.len() > cp.logs_len {
            self.truncate_logs_cold(cp.logs_len);
        }
        if self.tx_originals.len() > cp.tx_originals_len {
            // Only truncate `tx_originals` when we can also clear `SLOT_FLAG_HAS_ORIGINAL`
            // on the attached database's `SlotEntry` records; standalone `Substate::revert_backup`
            // without a DB never drops live original indices out from under `SlotEntry`.
            self.tx_originals.truncate(cp.tx_originals_len);
        }
        if self.transient_journal.len() <= cp.transient_journal_len
            && self.journal.len() <= cp.journal_len
        {
            self.bump_transient_epoch();
            return;
        }
        self.revert_backup_slow(cp, Some(db), tx_epoch);
    }

    #[cold]
    #[inline(never)]
    fn truncate_logs_cold(&mut self, len: usize) {
        self.logs.truncate(len);
    }

    #[inline(never)]
    fn revert_backup_slow(
        &mut self,
        cp: SubstateCheckpoint,
        mut db: Option<&mut GeneralizedDatabase>,
        tx_epoch: u32,
    ) {
        while self.transient_journal.len() > cp.transient_journal_len {
            if let Some((key, prev)) = self.transient_journal.pop() {
                self.transient_storage.restore_entry(key, prev);
            }
        }
        self.bump_transient_epoch();
        while self.journal.len() > cp.journal_len {
            if let Some(entry) = self.journal.pop() {
                match entry {
                    SubstateJournalEntry::Selfdestruct(addr) => {
                        self.selfdestruct_set.remove(&addr);
                    }
                    SubstateJournalEntry::AccessedAddress(addr) => {
                        self.accessed_addresses.remove(&addr);
                    }
                    SubstateJournalEntry::AccessedSlot(addr, key) => {
                        if let Some(db_ref) = db.as_deref_mut()
                            && let Some(acc) = db_ref.current_accounts_state.get_mut(&addr)
                            && let Some(slot) = acc.storage.get_entry_mut(&key)
                        {
                            slot.clear_warm(tx_epoch);
                        }
                        if self.has_access_list_slots
                            && let Some(slot) = self.accessed_storage_slots.get_mut(&(addr, key))
                        {
                            slot.warm = false;
                        }
                    }
                    SubstateJournalEntry::SlotOriginal(addr, key) => {
                        if let Some(db_ref) = db.as_deref_mut()
                            && let Some(acc) = db_ref.current_accounts_state.get_mut(&addr)
                            && let Some(slot) = acc.storage.get_entry_mut(&key)
                        {
                            slot.clear_original(tx_epoch);
                        }
                        if self.has_access_list_slots
                            && let Some(slot) = self.accessed_storage_slots.get_mut(&(addr, key))
                        {
                            slot.original = None;
                        }
                    }
                    SubstateJournalEntry::CreatedAccount(addr) => {
                        self.created_accounts.remove(&addr);
                    }
                }
            }
        }
    }

    /// Returns whether any address has been marked for self-destruction in this transaction.
    #[inline(always)]
    pub fn has_selfdestruct(&self) -> bool {
        !self.selfdestruct_set.is_empty()
    }

    /// Return an iterator over all selfdestruct addresses.
    #[inline]
    pub fn iter_selfdestruct(&self) -> impl Iterator<Item = &Address> {
        self.selfdestruct_set.iter()
    }

    /// Mark an address as selfdestructed and return whether is was already marked.
    #[inline]
    pub fn add_selfdestruct(&mut self, address: Address) -> bool {
        self.clean_in_pool = false;
        let inserted = self.selfdestruct_set.insert(address);
        if inserted && !self.checkpoints.is_empty() {
            self.journal
                .push(SubstateJournalEntry::Selfdestruct(address));
        }
        !inserted
    }

    /// Clears all marked selfdestruct addresses (used on top-level revert in [`VM::execute_fresh`]
    /// when root-frame substate journaling is elided).
    #[inline]
    pub(crate) fn clear_selfdestruct_set(&mut self) {
        if !self.selfdestruct_set.is_empty() {
            self.selfdestruct_set.clear();
        }
    }

    /// Return whether an address is already marked as selfdestructed.
    #[inline]
    pub fn is_selfdestruct(&self, address: &Address) -> bool {
        self.selfdestruct_set.contains(address)
    }

    /// Build an access list from every address and storage slot accessed in this substate.
    /// The precompiles it leaves out are those of the fork's range: a `Substate` knows
    /// neither the VM type nor a state override (see [`VM::make_access_list`]).
    pub fn make_access_list(&self) -> Vec<AccessListEntry> {
        self.access_list_with(BTreeMap::new(), |address| self.is_warm_precompile(address))
    }

    /// The access list of `entries`, storage slots warmed outside this substate, with every
    /// address and slot it accessed: the initial access list, the accessed addresses, the
    /// warm slots and, when kept, everything the execution named. The sender, the recipient or
    /// created contract and the addresses `is_precompile` holds are left out unless they have
    /// a storage key, and no other address is, though listing the coinbase, warm since
    /// EIP-3651, saves no gas (execution-apis, `eth_createAccessList`). Sorted by address,
    /// then key.
    fn access_list_with(
        &self,
        mut entries: BTreeMap<Address, BTreeSet<H256>>,
        is_precompile: impl Fn(&Address) -> bool,
    ) -> Vec<AccessListEntry> {
        for &address in self
            .initial_access_list_addresses
            .iter()
            .chain(&self.accessed_addresses)
        {
            entries.entry(address).or_default();
        }
        for (&(address, key), slot) in &self.accessed_storage_slots {
            if slot.warm {
                entries.entry(address).or_default().insert(key);
            }
        }
        if let Some(kept) = self.kept_accesses.as_deref() {
            for &address in &kept.addresses {
                entries.entry(address).or_default();
            }
            for &(address, key) in &kept.slots {
                entries.entry(address).or_default().insert(key);
            }
        }
        entries
            .into_iter()
            .filter(|(address, storage_keys)| {
                !storage_keys.is_empty()
                    || !(is_precompile(address) || self.is_tx_sender_or_recipient(address))
            })
            .map(|(address, storage_keys)| AccessListEntry {
                address,
                storage_keys: storage_keys.into_iter().collect(),
            })
            .collect()
    }

    /// Mark a storage slot as accessed and return whether the slot was cold.
    #[inline]
    pub fn add_accessed_slot(&mut self, address: Address, key: H256) -> bool {
        self.clean_in_pool = false;
        self.has_access_list_slots = true;
        let entry = self
            .accessed_storage_slots
            .entry((address, key))
            .or_default();
        let was_cold = !entry.warm;
        if was_cold {
            entry.warm = true;
            if !self.checkpoints.is_empty() {
                self.journal
                    .push(SubstateJournalEntry::AccessedSlot(address, key));
            }
        }
        was_cold
    }

    /// Single-lookup SSTORE helper: marks `(address, key)` warm (recording undo if inside a
    /// sub-call) and returns `(original_value, was_cold)`, capturing `current_value` as the
    /// transaction-start original if not yet recorded.
    #[inline]
    pub fn access_slot_for_sstore(
        &mut self,
        address: Address,
        key: H256,
        current_value: U256,
    ) -> (U256, bool) {
        self.clean_in_pool = false;
        self.has_access_list_slots = true;
        let entry = self
            .accessed_storage_slots
            .entry((address, key))
            .or_default();
        let was_cold = !entry.warm;
        if was_cold {
            entry.warm = true;
            if !self.checkpoints.is_empty() {
                self.journal
                    .push(SubstateJournalEntry::AccessedSlot(address, key));
            }
        }
        let original = match entry.original {
            Some(orig) => orig,
            None => {
                entry.original = Some(current_value);
                if !self.checkpoints.is_empty() {
                    self.journal
                        .push(SubstateJournalEntry::SlotOriginal(address, key));
                }
                current_value
            }
        };
        (original, was_cold)
    }

    /// Return whether a storage slot has already been accessed.
    #[inline]
    pub fn is_slot_accessed(&self, address: &Address, key: &H256) -> bool {
        self.accessed_storage_slots
            .get(&(*address, *key))
            .is_some_and(|slot| slot.warm)
    }

    /// Returns all accessed storage slots for a given address.
    /// Used by SELFDESTRUCT to record storage reads in BAL per EIP-7928:
    /// "SELFDESTRUCT: Include modified/read storage keys as storage_read"
    pub fn get_accessed_storage_slots(&self, address: &Address) -> BTreeSet<H256> {
        let mut slots = BTreeSet::new();
        for (&(addr, key), slot) in &self.accessed_storage_slots {
            if addr == *address && slot.warm {
                slots.insert(key);
            }
        }
        slots
    }

    /// Mark an address as accessed and return whether the address was cold.
    #[inline]
    pub fn add_accessed_address(&mut self, address: Address) -> bool {
        if let Some(kept) = self.kept_accesses.as_deref_mut() {
            kept.addresses.insert(address);
        }
        if self.is_warm_precompile(&address) || self.is_inline_warm_address(&address) {
            return false;
        }
        self.clean_in_pool = false;
        let inserted = self.accessed_addresses.insert(address);
        if inserted && !self.checkpoints.is_empty() {
            self.journal
                .push(SubstateJournalEntry::AccessedAddress(address));
        }
        inserted
    }

    /// Return whether an address has already been accessed.
    #[inline]
    pub fn is_address_accessed(&self, address: &Address) -> bool {
        self.is_warm_precompile(address)
            || self.is_inline_warm_address(address)
            || self.accessed_addresses.contains(address)
    }

    /// Mark an address as a new account and return whether is was already marked.
    #[inline]
    pub fn add_created_account(&mut self, address: Address) -> bool {
        self.clean_in_pool = false;
        let inserted = self.created_accounts.insert(address);
        if inserted && !self.checkpoints.is_empty() {
            self.journal
                .push(SubstateJournalEntry::CreatedAccount(address));
        }
        !inserted
    }

    /// Return whether an address has already been marked as a new account.
    #[inline]
    pub fn is_account_created(&self, address: &Address) -> bool {
        self.created_accounts.contains(address)
    }

    /// Return the data associated with a transient storage entry, or zero if not present.
    #[inline(always)]
    pub fn get_transient(&self, to: &Address, key: &U256) -> U256 {
        self.transient_storage.get_value(to, key)
    }

    /// Inline fast path for `TSTORE`: handles inline-array hits/inserts (including no-op writes
    /// and `journal_epoch` deduplication) without spilling registers into a slow helper.
    /// Returns `true` if handled inline, `false` if the overflow path must run.
    #[inline(always)]
    pub(crate) fn try_set_transient_inline(&mut self, to: Address, key: U256, value: U256) -> bool {
        let record_journal = !self.checkpoints.is_empty();
        let epoch = self.transient_journal_epoch;
        if let Some(undo) =
            self.transient_storage
                .try_set_inline(to, key, value, record_journal, epoch)
        {
            self.clean_in_pool = false;
            if let Some(prev) = undo {
                self.transient_journal.push(((to, key), prev));
            }
            true
        } else {
            false
        }
    }

    /// Overflow slow path for [`Self::try_set_transient_inline`] when transient storage has >8
    /// distinct keys.
    #[cold]
    #[inline(never)]
    pub(crate) fn set_transient_slow(&mut self, to: Address, key: U256, value: U256) {
        self.clean_in_pool = false;
        let record_journal = !self.checkpoints.is_empty();
        let epoch = self.transient_journal_epoch;
        if let Some(prev) = self
            .transient_storage
            .set_slow(to, key, value, record_journal, epoch)
        {
            self.transient_journal.push(((to, key), prev));
        }
    }

    /// Set the data associated with a transient storage entry.
    #[inline]
    pub fn set_transient(&mut self, to: &Address, key: &U256, value: U256) {
        if !self.try_set_transient_inline(*to, *key, value) {
            self.set_transient_slow(*to, *key, value);
        }
    }

    /// Clear all transient storage (used between frames in frame transactions).
    pub fn clear_transient_storage(&mut self) {
        if self.checkpoints.is_empty() {
            self.transient_storage.clear();
        } else {
            self.transient_storage
                .drain_into_journal(&mut self.transient_journal);
            self.bump_transient_epoch();
        }
    }

    /// Extract all logs emitted in the current scope (zero-clone move when no outer backup
    /// checkpoint holds earlier logs, preserving any pre-existing outer-checkpoint logs).
    #[inline]
    pub fn take_logs(&mut self) -> Vec<Log> {
        let start = self.checkpoints.last().map_or(0, |cp| cp.logs_len);
        if start == 0 {
            std::mem::take(&mut self.logs)
        } else {
            self.logs.split_off(start.min(self.logs.len()))
        }
    }

    /// Extract all logs in order.
    #[inline]
    pub fn extract_logs(&self) -> Vec<Log> {
        self.logs.clone()
    }

    /// Return a clone of the current sub-substate's logs only, excluding parent logs.
    /// Used by EIP-8141 frame execution to capture per-frame log deltas for
    /// `frame_receipts[i].logs`. Must be called after `push_backup()` and before
    /// `commit_backup()` to return only the logs emitted during the current scope.
    #[inline]
    pub fn current_logs(&self) -> Vec<Log> {
        let start = self
            .checkpoints
            .last()
            .map_or(0, |cp| cp.logs_len)
            .min(self.logs.len());
        #[expect(
            clippy::indexing_slicing,
            reason = "start is clamped to self.logs.len()"
        )]
        self.logs[start..].to_vec()
    }

    /// Number of logs in the current scope, without cloning them. Used to slice
    /// out a single frame's logs after `run_execution` has already committed the
    /// frame's backup up into this scope.
    #[inline]
    pub fn logs_len(&self) -> usize {
        let start = self.checkpoints.last().map_or(0, |cp| cp.logs_len);
        self.logs.len().saturating_sub(start)
    }

    /// Total number of logs currently recorded across all open scopes.
    #[inline]
    pub(crate) fn total_logs_len(&self) -> usize {
        self.logs.len()
    }

    /// Truncates the log vector back to `len` (used to undo uncommitted logs on early settlement
    /// failure without altering active backup checkpoints).
    #[inline]
    pub(crate) fn truncate_logs(&mut self, len: usize) {
        self.logs.truncate(len);
    }

    /// Push a log record.
    #[inline]
    pub fn add_log(&mut self, log: Log) {
        self.clean_in_pool = false;
        self.logs.push(log);
    }
}

/// The LEVM (Lambda EVM) execution engine.
///
/// The VM executes Ethereum transactions by processing EVM bytecode. It maintains
/// a call stack, memory, and tracks all state changes during execution.
///
/// # Execution Model
///
/// 1. Transaction is validated (nonce, balance, gas limit)
/// 2. Initial call frame is created with transaction data
/// 3. Opcodes are executed sequentially until completion or error
/// 4. State changes are committed or reverted based on success
///
/// # Call Stack
///
/// Nested calls (CALL, DELEGATECALL, etc.) push new frames onto `call_frames`.
/// Each frame has its own memory, stack, and execution context. The `current_call_frame`
/// is always the active frame being executed.
///
/// # Hooks
///
/// The VM supports hooks for extending functionality (e.g., tracing, debugging).
/// Hooks are called at various points during execution and implement pre/post-execution
/// logic. L2-specific behavior (such as fee handling) is implemented via hooks.
///
/// # Example
///
/// ```ignore
/// let mut vm = VM::new(env, db, &tx, tracer, vm_type, &NativeCrypto);
/// let report = vm.execute()?;
/// if report.is_success() {
///     println!("Gas used: {}, Output: {:?}", report.gas_used, report.output);
/// } else {
///     println!("Transaction reverted");
/// }
/// ```
/// EIP-8141 §Behavior: the top-level `frame.value` transfer
/// reverts the frame if the sender's balance is strictly less than the
/// amount being sent. Factored out so the decision can be unit-tested
/// without bringing up a full VM state.
pub fn frame_value_exceeds_balance(sender_balance: U256, frame_value: U256) -> bool {
    sender_balance < frame_value
}

/// Context for frame transaction (EIP-8141) execution.
/// This is set when executing a frame transaction and is used by
/// APPROVE, TXPARAM, FRAMEDATALOAD, and FRAMEDATACOPY opcodes. What APPROVE granted is
/// not here but in the state journal ([`crate::call_frame::StateJournal::frame_approvals`]),
/// since it is rolled back with state.
#[derive(Debug, Clone)]
pub struct FrameTxContext {
    /// Per-frame execution results (status, gas_used, logs).
    /// `status` is a `FRAME_RECEIPT_STATUS_*` code (0 = failure, 1 = success,
    /// 3 = skipped due to failed atomic batch).
    pub frame_results: Vec<(u8, u64, Vec<Log>)>,
    /// Index of the currently executing frame
    pub current_frame_index: usize,
    /// The sig_hash of the frame transaction
    pub sig_hash: H256,
    /// The full frame transaction (for TXPARAM access)
    pub tx: ethrex_common::types::FrameTransaction,
    /// Whether APPROVE was called in the current frame
    pub approve_called_in_current_frame: bool,
    /// Cached `FrameTransaction::max_gas()`. Computing it re-encodes every frame
    /// and signature, so it must not run per-opcode (TXPARAM 0x06,
    /// compute_tx_max_cost). Computed once at tx entry.
    pub max_gas: u64,
    /// The block's EIP-4844 blob base fee, captured at tx entry. `max_cost`
    /// collects the blob fee at this rate, not at `max_fee_per_blob_gas`
    /// (EIP-8141 §Gas accounting), and `load_tx_param` has no `Environment`
    /// handle to read it from.
    pub blob_base_fee: U256,
}

/// Checkpoint into [`StateJournal`] taken by [`VM::enter_prepare_region`] at the start of the
/// atomic prepare region (EIP-8037 auth + prepare-dispatch charges). Because the journal records
/// every mutation chronologically (never eliding writes across a checkpoint), rolling back to this
/// checkpoint reverts every region-added write — including in-region writes to already-touched
/// accounts such as self-sponsored EIP-7702 authorizations — while leaving pre-region nonce/fee
/// writes intact.
pub type PrepareRegionBackupMarker = StateJournalCheckpoint;

/// Result of [`VM::simulate_validation_prefix`] (EIP-8141 mempool simulation).
#[derive(Debug, Clone)]
pub struct PrefixSimResult {
    /// Whether any prefix frame reverted (fatal for validation).
    pub any_revert: bool,
    /// The payer established by the prefix, if any.
    pub payer_address: Option<Address>,
    /// Whether the sender was approved by a verify/pay frame.
    pub sender_approved: bool,
    /// Total simulated gas used across the prefix frames.
    pub total_gas_used: u64,
}

/// Number of taken jumps between periodic progress-heartbeat updates on the atomic cancellation
/// fast path (all stop flags and cutoffs are polled inline on every taken jump).
pub(crate) const ATOMIC_CANCEL_STRIDE: u32 = 64;

/// Generation-tagged microsecond progress heartbeat updated periodically from the atomic
/// cancellation fast path (`(generation << 32) | ts_us_u32`) without invoking arbitrary callbacks
/// or invalidating `Memory::cached_base` / `TcoSlotCache`.
#[derive(Clone, Copy)]
pub struct AtomicProgressHeartbeat<'a> {
    pub slot: &'a AtomicU64,
    pub generation: u32,
    pub epoch: std::time::Instant,
}

impl AtomicProgressHeartbeat<'_> {
    /// Records a monotonic generation-guarded microsecond progress sample via relaxed CAS.
    #[inline]
    pub fn record(&self) {
        let ts_us = self.epoch.elapsed().as_micros();
        let ts_u32 = u32::try_from(ts_us).unwrap_or(u32::MAX).max(1);
        let new_packed = (u64::from(self.generation) << 32) | u64::from(ts_u32);
        let new_ts = new_packed & 0xffff_ffff;
        let expected_gen = u64::from(self.generation);
        let mut cur = self.slot.load(Ordering::Relaxed);
        while (cur >> 32) == expected_gen && (cur & 0xffff_ffff) < new_ts {
            match self.slot.compare_exchange_weak(
                cur,
                new_packed,
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => break,
                Err(actual) => cur = actual,
            }
        }
    }
}

/// Optional pure-atomic position cutoff (`armed == position || executed > position`), used by
/// upfront-discovered heavy warmer runs so they abort as soon as canonical execution reaches
/// `position`.
#[derive(Clone, Copy)]
pub struct AtomicPositionCutoff<'a> {
    pub armed: &'a AtomicUsize,
    pub executed: &'a AtomicUsize,
    pub position: usize,
}

impl AtomicPositionCutoff<'_> {
    #[inline]
    pub fn is_reached(&self) -> bool {
        self.armed.load(Ordering::Acquire) == self.position
            || self.executed.load(Ordering::Acquire) > self.position
    }
}

/// Pure-atomic cooperative cancellation descriptor for speculative warmers.
///
/// Unlike [`VM::cancel_check`] (which accepts an arbitrary `dyn Fn() -> bool` that may inspect
/// VM state, touch retained `Memory` clones, or panic/unwind and therefore disables jump
/// superinstructions so every taken jump polls at the exact `JUMP`/`JUMPI` boundary),
/// `AtomicCancel` only performs pure atomic flag loads and an optional relaxed atomic progress
/// heartbeat. Because it can never mutate `Memory`, rehash `GeneralizedDatabase` maps, or unwind,
/// the TCO interpreter keeps all jump superinstructions active and polls all stop conditions
/// inline on every taken jump without spilling registers, refreshing `Memory::cached_base`, or
/// clearing `TcoSlotCache` unless cancelled. On cancellation inside a fused jump superinstruction
/// (`PUSH1/2+JUMP/JUMPI`, `ISZERO+PUSH1/2+JUMPI`, `EQ+PUSH1/2+JUMPI`), TCO spills a consistent,
/// resumable fusion-entry checkpoint (`pc`, `gas_remaining`, `stack.offset` immediately before
/// the pure fused prefix).
#[derive(Clone, Copy)]
pub struct AtomicCancel<'a> {
    /// Primary flag checked inline on every taken jump (e.g. `overlay.done` or `cancelled`).
    pub primary: &'a AtomicBool,
    /// Optional secondary flags checked inline on every taken jump alongside `primary`.
    pub extra: [Option<&'a AtomicBool>; 3],
    /// Optional position cutoff checked inline on every taken jump for upfront-discovered heavy
    /// warmer runs.
    pub cutoff: Option<AtomicPositionCutoff<'a>>,
    /// Optional generation-tagged progress heartbeat updated every [`ATOMIC_CANCEL_STRIDE`]
    /// taken jumps.
    pub progress: Option<AtomicProgressHeartbeat<'a>>,
}

impl<'a> AtomicCancel<'a> {
    /// Creates a single-flag atomic cancellation check with no extras or progress heartbeat.
    #[inline]
    pub const fn from_flag(primary: &'a AtomicBool) -> Self {
        Self {
            primary,
            extra: [None, None, None],
            cutoff: None,
            progress: None,
        }
    }

    /// Returns `true` if `primary`, any secondary flag, or the optional position cutoff holds.
    #[inline(always)]
    pub fn is_cancelled(&self) -> bool {
        if self.primary.load(Ordering::Relaxed) {
            return true;
        }
        for flag in self.extra {
            if let Some(f) = flag
                && f.load(Ordering::Relaxed)
            {
                return true;
            }
        }
        self.cutoff.is_some_and(|c| c.is_reached())
    }

    /// Returns `true` if an optional progress heartbeat is configured.
    #[inline]
    pub const fn has_progress(&self) -> bool {
        self.progress.is_some()
    }

    /// Records the optional progress heartbeat and reloads `countdown`. Called out-of-line every
    /// [`ATOMIC_CANCEL_STRIDE`] taken jumps when `progress` is installed.
    #[cold]
    #[inline(never)]
    pub(crate) fn record_progress_and_reset(&self, countdown: &mut u32) {
        if let Some(hb) = self.progress {
            *countdown = ATOMIC_CANCEL_STRIDE;
            hb.record();
        } else {
            *countdown = u32::MAX;
        }
    }

    /// Polls all cancellation flags and periodically updates the optional progress heartbeat
    /// (recording on the first call and every [`ATOMIC_CANCEL_STRIDE`] calls thereafter). Used on
    /// non-TCO / slow paths (canonical `OpJumpHandler`/`OpJumpIHandler` and EIP-7702
    /// authorization processing) so active warmers never appear stalled there.
    #[inline]
    pub(crate) fn poll_with_progress(&self) -> bool {
        if self.is_cancelled() {
            return true;
        }
        if let Some(hb) = self.progress {
            thread_local! {
                static SLOW_PROGRESS_CTR: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
            }
            let tick = SLOW_PROGRESS_CTR.with(|c| {
                let cur = c.get();
                c.set(cur.wrapping_add(1));
                cur
            });
            // Always record on a fresh claim (`ts == 0`) so consecutive claims on the same
            // worker never wait up to `ATOMIC_CANCEL_STRIDE - 1` polls for their first sample.
            if (hb.slot.load(Ordering::Relaxed) & 0xffff_ffff) == 0
                || (tick & (ATOMIC_CANCEL_STRIDE - 1)) == 0
            {
                hb.record();
            }
        }
        false
    }
}

/// Capacity of the associative per-TCO-chain storage-slot value cache.
#[cfg(all(
    feature = "nightly-tco",
    not(feature = "perf_opcode_timings"),
    not(target_os = "zkvm"),
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
pub(crate) const TCO_SLOT_CACHE_SIZE: usize = 4;

/// Pure-value cached storage slot `(key, current)` stored inside [`TcoSlotCache`].
///
/// Storing pure values (rather than multiple simultaneous `*mut SlotEntry` pointers) lets `SLOAD`
/// hit across 4 hot slots (e.g. ERC-20 `bal[from]`/`bal[to]` or Uniswap `slot0`/`liquidity`) with
/// zero hash probes and zero raw-pointer aliasing against `account.storage.entries.get_mut()`,
/// while `last_slot_ptr` preserves zero-probe `SLOAD -> SSTORE` writes for the most recent slot.
#[cfg(all(
    feature = "nightly-tco",
    not(feature = "perf_opcode_timings"),
    not(target_os = "zkvm"),
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
#[derive(Clone, Copy, Default)]
pub(crate) struct TcoCachedSlot {
    pub(crate) slot_u256: U256,
    pub(crate) value: U256,
}

/// Per-TCO-chain hot caches invalidated immediately upon exiting TCO in `run_dispatch_tco`.
///
/// # Safety & Aliasing Invariants
/// 1. **Single-root DB provenance**: While `db_ptr` is non-null (for the duration of an
///    uninterrupted TCO handler chain), no TCO handler may read or reborrow `VM::db` directly.
///    All in-chain database reads/writes must project disjoint fields from `db_ptr` via
///    `addr_of!` / `addr_of_mut!` (flags such as `has_tx_reads` and `has_account_observers` are
///    captured in [`Self::enter_chain`] before `db_ptr` is created).
/// 2. **Address & borrow stability**: Inside an uninterrupted TCO chain, neither
///    `db.current_accounts_state`, `account.storage.entries`, nor `substate.accessed_storage_slots`
///    ever inserts, removes, or rehashes entries, and `current_call_frame.to` never changes.
///    Whenever a handler is about to call `get_mut` on `(*acc_ptr).storage.entries`, it must first
///    clear the cached slot pointer via [`Self::clear_last_slot`] so no stale raw pointer is
///    dereferenced after a map reborrow. Whenever a handler is about to probe
///    `(*db_ptr).current_accounts_state` for another address, it must first call
///    [`Self::clear_account_and_last_slot_ptr`] so `cached_to_account` and `last_slot_ptr` are
///    never aliased by the map lookup.
/// 3. **Coupled slot-cache invariant**: `last_slot_ptr` is non-null if and only if
///    `cached_to_account` and `db_ptr` are non-null and mutually consistent for
///    `(current_call_frame.to, slots[last_slot_idx].slot_u256)` AND `last_slot_idx < slot_cache_len`
///    AND every entry in `slots[..slot_cache_len]` has a distinct key whose [`SlotEntry`] is
///    already warm and recorded for `tx_epoch` with live value `entry.value`. All updates must go
///    through [`Self::enter_chain`], [`Self::insert_slot`], [`Self::update_last_slot_value`],
///    [`Self::clear_last_slot`], [`Self::clear_account_and_last_slot_ptr`],
///    [`Self::clear_slot_pointers`], and [`Self::clear_pointers`].
/// 4. **Jumpdest bitmap stability**: `jumpdests_ptr`/`jumpdests_len` mirror
///    `current_call_frame.bytecode.jumpdests()` for the active TCO chain. Neither `bytecode` nor
///    its immutable `Arc<[u8]>` bitmap changes inside an uninterrupted TCO chain, and
///    [`Self::clear_pointers`] resets both to `(null, 0)` on exit or unwind before any frame
///    transition.
/// 5. **Calldata pointer stability**: When `calldata_ptr` is non-null, it covers `calldata_len`
///    immutable bytes of `current_call_frame.calldata`. When `calldata_in_shared_memory` is true,
///    `calldata_ptr` lies strictly before `memory.current_base` in the shared backing `Vec<u8>`
///    (`calldata_back_offset == memory.current_base - range.start`) with the same provenance as
///    `memory.cached_base`, and MUST be refreshed immediately after every in-chain `Memory` resize
///    or buffer borrow.
#[cfg(all(
    feature = "nightly-tco",
    not(feature = "perf_opcode_timings"),
    not(target_os = "zkvm"),
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
pub(crate) struct TcoSlotCache {
    pub(crate) slots: [TcoCachedSlot; TCO_SLOT_CACHE_SIZE],
    pub(crate) db_ptr: *mut GeneralizedDatabase,
    pub(crate) cached_to_account: *mut crate::account::LevmAccount,
    pub(crate) last_slot_ptr: *mut crate::account::SlotEntry,
    pub(crate) jumpdests_ptr: *const u8,
    pub(crate) jumpdests_len: usize,
    pub(crate) calldata_ptr: *const u8,
    pub(crate) calldata_len: usize,
    pub(crate) calldata_back_offset: usize,
    pub(crate) cold_sload_cost: i64,
    pub(crate) warm_extcodesize_cost: i64,
    pub(crate) tx_epoch: u32,
    pub(crate) progress_countdown: u32,
    pub(crate) slot_cache_len: u8,
    pub(crate) slot_cache_next: u8,
    pub(crate) last_slot_idx: u8,
    pub(crate) is_native_keccak: bool,
    pub(crate) has_tx_reads: bool,
    pub(crate) has_account_observers: bool,
    pub(crate) has_access_list_slots: bool,
    pub(crate) calldata_in_shared_memory: bool,
}

#[cfg(all(
    feature = "nightly-tco",
    not(feature = "perf_opcode_timings"),
    not(target_os = "zkvm"),
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
impl Default for TcoSlotCache {
    fn default() -> Self {
        Self {
            slots: [TcoCachedSlot::default(); TCO_SLOT_CACHE_SIZE],
            db_ptr: core::ptr::null_mut(),
            cached_to_account: core::ptr::null_mut(),
            last_slot_ptr: core::ptr::null_mut(),
            jumpdests_ptr: core::ptr::null(),
            jumpdests_len: 0,
            calldata_ptr: core::ptr::null(),
            calldata_len: 0,
            calldata_back_offset: 0,
            cold_sload_cost: i64::try_from(crate::gas_cost::SLOAD_COLD_DYNAMIC).unwrap_or(i64::MAX),
            warm_extcodesize_cost: i64::try_from(crate::gas_cost::WARM_ADDRESS_ACCESS_COST)
                .unwrap_or(100),
            tx_epoch: 0,
            progress_countdown: 0,
            slot_cache_len: 0,
            slot_cache_next: 0,
            last_slot_idx: 0,
            is_native_keccak: false,
            has_tx_reads: false,
            has_account_observers: false,
            has_access_list_slots: false,
            calldata_in_shared_memory: false,
        }
    }
}

#[cfg(all(
    feature = "nightly-tco",
    not(feature = "perf_opcode_timings"),
    not(target_os = "zkvm"),
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
impl TcoSlotCache {
    /// Initializes per-chain DB and jumpdest bitmap state before entering a TCO handler chain.
    /// Captures `has_tx_reads`, `has_account_observers`, `tx_epoch`, `cold_sload_cost`,
    /// `warm_extcodesize_cost`, and `has_access_list_slots` before deriving `db_ptr` so in-chain
    /// opcodes never touch `VM::db` directly while `db_ptr` is live.
    #[inline(always)]
    pub(crate) fn enter_chain(
        &mut self,
        db: &mut GeneralizedDatabase,
        jumpdests: &[u8],
        tx_epoch: u32,
        cold_sload_cost: i64,
        warm_extcodesize_cost: i64,
        has_access_list_slots: bool,
    ) {
        self.clear_slot_pointers();
        self.jumpdests_ptr = jumpdests.as_ptr();
        self.jumpdests_len = jumpdests.len();
        self.tx_epoch = tx_epoch;
        self.cold_sload_cost = cold_sload_cost;
        self.warm_extcodesize_cost = warm_extcodesize_cost;
        self.has_tx_reads = db.tx_reads.is_some();
        self.has_account_observers =
            db.bal_recorder.is_some() || db.tx_reads.is_some() || db.accessed_accounts.is_some();
        self.has_access_list_slots = has_access_list_slots;
        self.db_ptr = core::ptr::from_mut(db);
    }

    #[inline(always)]
    pub(crate) fn set_calldata(
        &mut self,
        ptr: *const u8,
        len: usize,
        back_offset: usize,
        in_shared_memory: bool,
    ) {
        self.calldata_ptr = ptr;
        self.calldata_len = len;
        self.calldata_back_offset = back_offset;
        self.calldata_in_shared_memory = in_shared_memory;
    }

    #[inline(always)]
    pub(crate) fn clear_calldata(&mut self) {
        self.calldata_ptr = core::ptr::null();
        self.calldata_len = 0;
        self.calldata_back_offset = 0;
        self.calldata_in_shared_memory = false;
    }

    /// Looks up a warm, verified storage slot value in the 4-entry associative value cache.
    #[inline(always)]
    pub(crate) fn lookup_slot_value(&self, slot_u256: U256) -> Option<U256> {
        let len = usize::from(self.slot_cache_len).min(TCO_SLOT_CACHE_SIZE);
        for entry in self.slots.iter().take(len) {
            if entry.slot_u256 == slot_u256 {
                return Some(entry.value);
            }
        }
        None
    }

    /// Returns the live `*mut SlotEntry` if `slot_u256` matches the most recently probed slot.
    #[inline(always)]
    pub(crate) fn match_last_slot(
        &self,
        slot_u256: U256,
    ) -> Option<*mut crate::account::SlotEntry> {
        if self.last_slot_ptr.is_null() {
            return None;
        }
        let idx = usize::from(self.last_slot_idx);
        if idx < usize::from(self.slot_cache_len)
            && self
                .slots
                .get(idx)
                .is_some_and(|entry| entry.slot_u256 == slot_u256)
        {
            Some(self.last_slot_ptr)
        } else {
            None
        }
    }

    /// Installs or updates a verified warm [`SlotEntry`] in the 4-slot value cache and records
    /// `slot_ptr` as the single live mutable slot pointer.
    #[inline(always)]
    pub(crate) fn insert_slot(
        &mut self,
        slot_u256: U256,
        value: U256,
        slot_ptr: *mut crate::account::SlotEntry,
    ) {
        debug_assert!(!self.db_ptr.is_null());
        debug_assert!(!self.cached_to_account.is_null());
        debug_assert!(!slot_ptr.is_null());
        let len = usize::from(self.slot_cache_len).min(TCO_SLOT_CACHE_SIZE);
        for (idx, entry) in self.slots.iter_mut().take(len).enumerate() {
            if entry.slot_u256 == slot_u256 {
                entry.value = value;
                self.last_slot_idx = u8::try_from(idx).unwrap_or(0);
                self.last_slot_ptr = slot_ptr;
                return;
            }
        }
        let idx = if len < TCO_SLOT_CACHE_SIZE {
            self.slot_cache_len = u8::try_from(len.wrapping_add(1)).unwrap_or(0);
            len
        } else {
            let evict = usize::from(self.slot_cache_next) & (TCO_SLOT_CACHE_SIZE - 1);
            self.slot_cache_next =
                u8::try_from(evict.wrapping_add(1) & (TCO_SLOT_CACHE_SIZE - 1)).unwrap_or(0);
            evict
        };
        if let Some(entry) = self.slots.get_mut(idx) {
            *entry = TcoCachedSlot { slot_u256, value };
            self.last_slot_idx = u8::try_from(idx).unwrap_or(0);
            self.last_slot_ptr = slot_ptr;
        }
    }

    /// Updates the cached value of the active `last_slot_ptr` entry after an in-place `SSTORE`.
    #[inline(always)]
    pub(crate) fn update_last_slot_value(&mut self, value: U256) {
        debug_assert!(!self.last_slot_ptr.is_null());
        if let Some(entry) = self.slots.get_mut(usize::from(self.last_slot_idx)) {
            entry.value = value;
        }
    }

    /// Invalidates the live mutable slot pointer before re-borrowing `account.storage.entries`,
    /// preserving the 4-entry pure-value cache for subsequent `SLOAD` hits.
    #[inline(always)]
    pub(crate) fn clear_last_slot(&mut self) {
        self.last_slot_ptr = core::ptr::null_mut();
    }

    /// Invalidates `cached_to_account` and `last_slot_ptr` before a read-only lookup on
    /// `db.current_accounts_state` for another address, preserving the 4-entry pure-value cache.
    #[inline(always)]
    pub(crate) fn clear_account_and_last_slot_ptr(&mut self) {
        self.cached_to_account = core::ptr::null_mut();
        self.last_slot_ptr = core::ptr::null_mut();
    }

    #[inline(always)]
    pub(crate) fn clear_slot_pointers(&mut self) {
        self.cached_to_account = core::ptr::null_mut();
        self.last_slot_ptr = core::ptr::null_mut();
        self.slot_cache_len = 0;
        self.slot_cache_next = 0;
    }

    #[inline(always)]
    pub(crate) fn clear_pointers(&mut self) {
        self.db_ptr = core::ptr::null_mut();
        self.jumpdests_ptr = core::ptr::null();
        self.jumpdests_len = 0;
        self.clear_calldata();
        self.clear_slot_pointers();
    }
}

/// Reusable per-thread / per-block VM scratch pools shared across sequential transactions
/// so block executors reuse stacks, memory, initcode buffers, substate maps, call-frame
/// backing storage, and state-rollback journals directly by `&mut` without per-tx TLS
/// `RefCell` lookups or double-clearing.
pub struct VmScratch {
    pub stack_pool: Vec<Stack>,
    pub memory_pool: Vec<Memory>,
    pub initcode_pool: Vec<InitcodeBuffer>,
    pub substate_pool: Option<Substate>,
    pub call_frames_pool: Vec<CallFrame>,
    pub state_journal_pool: Option<StateJournal>,
}

impl Default for VmScratch {
    fn default() -> Self {
        Self::new()
    }
}

impl VmScratch {
    /// Creates an empty scratch pool with compact initial vector capacities (avoids reserving
    /// 1024-entry `stack_pool` buffers up front; p99 call depth is ~10).
    pub fn new() -> Self {
        Self {
            stack_pool: Vec::with_capacity(16),
            memory_pool: Vec::with_capacity(1),
            initcode_pool: Vec::new(),
            substate_pool: None,
            call_frames_pool: Vec::new(),
            state_journal_pool: None,
        }
    }

    /// Bounds all retained capacities before parking this scratch across blocks so a single
    /// pathological transaction cannot pin multi-MiB allocations in thread-local storage.
    #[cold]
    #[inline(never)]
    pub fn trim_for_block_pool(
        &mut self,
        max_retained_stacks: usize,
        max_retained_memory_bytes: usize,
        max_retained_memories: usize,
        max_retained_initcodes: usize,
        max_retained_initcode_bytes: usize,
        max_retained_keccak_scratch_bytes: usize,
    ) {
        self.stack_pool.truncate(max_retained_stacks);
        if self.stack_pool.capacity() > crate::constants::STACK_LIMIT {
            let mut capped = Vec::with_capacity(max_retained_stacks.max(16));
            capped.append(&mut self.stack_pool);
            self.stack_pool = capped;
        }
        self.memory_pool
            .retain(|mem| mem.buffer_capacity() <= max_retained_memory_bytes);
        self.memory_pool.truncate(max_retained_memories);
        if self.memory_pool.capacity() > 4 {
            let mut capped = Vec::with_capacity(max_retained_memories.max(1));
            capped.append(&mut self.memory_pool);
            self.memory_pool = capped;
        }
        self.initcode_pool
            .retain(|buf| buf.allocated_bytes() <= max_retained_initcode_bytes);
        self.initcode_pool.truncate(max_retained_initcodes);
        if self.initcode_pool.capacity() > 8 {
            let mut capped = Vec::with_capacity(max_retained_initcodes);
            capped.append(&mut self.initcode_pool);
            self.initcode_pool = capped;
        }
        if let Some(substate) = self.substate_pool.as_mut() {
            substate.trim_scratch_for_block_pool(max_retained_keccak_scratch_bytes);
        }
        self.call_frames_pool.clear();
        if self.call_frames_pool.capacity() > crate::call_frame::MAX_POOLED_CALL_FRAMES {
            self.call_frames_pool
                .shrink_to(crate::call_frame::MAX_POOLED_CALL_FRAMES);
        }
        if let Some(journal) = self.state_journal_pool.as_mut() {
            journal.clear_and_cap_for_pool();
        }
    }
}

pub struct VM<'a> {
    /// Stack of parent call frames (for nested calls).
    pub call_frames: Vec<CallFrame>,
    /// The currently executing call frame.
    pub current_call_frame: CallFrame,
    /// Block and transaction environment.
    pub env: Environment,
    /// Whether transaction fees must cover the block base fee.
    pub validate_base_fee: bool,
    /// Execution substate (accessed addresses, logs, refunds, etc.).
    pub substate: Substate,
    /// Flat chronological state-rollback journal shared across all call frames in this VM.
    pub state_journal: StateJournal,
    /// Database for reading/writing account state.
    pub db: &'a mut GeneralizedDatabase,
    /// Monotonic transaction epoch acquired from `db.begin_tx()` at VM creation; stamps
    /// tx-local warmth, original value, and speculative read-recording flags on [`SlotEntry`].
    pub(crate) tx_epoch: u32,
    /// The transaction being executed. Borrowed for the VM's lifetime (the caller owns it for at
    /// least that long), avoiding a per-tx deep clone of the access/authorization lists.
    pub tx: &'a Transaction,
    /// Execution hooks for tracing and debugging (zero-alloc on L1).
    pub hooks: VmHooks,
    /// Cached EIP-7623 / EIP-7976 floor gas from `validate_min_gas_limit`, reused in
    /// `finalize_execution` so calldata isn't re-scanned or cloned.
    pub cached_min_gas_used: Option<u64>,
    /// Call tracer for execution tracing.
    pub tracer: LevmCallTracer,
    /// Opcode (EIP-3155) tracer.  Disabled by default; zero overhead when inactive.
    pub opcode_tracer: LevmOpcodeTracer,
    /// EIP-8141 mempool validation-trace observer. Disabled by default; active
    /// only during `simulate_frame_validation_prefix`. Read only behind
    /// `if self.validation_observer.active`, so an inactive observer adds one
    /// branch to the dispatch loop and nothing more (mirrors `opcode_tracer`).
    pub validation_observer: ValidationObserver,
    /// Debug mode for development diagnostics.
    pub debug_mode: DebugMode,
    /// Pool of reusable stacks to reduce allocations.
    pub stack_pool: Vec<Stack>,
    /// Pool of reusable initcode buffers for CREATE frames. A buffer returns here when its
    /// frame ends, so a contract that issues many CREATEs reuses one allocation instead of
    /// copying its initcode into a fresh one each time. Inside zkVM guests whose bump
    /// allocators never free, those fresh copies are never reclaimed and exhaust the heap.
    pub initcode_pool: Vec<InitcodeBuffer>,
    /// VM type (L1 or L2 with fee config).
    pub vm_type: VMType,
    /// Frame transaction context (EIP-8141). Set when executing a frame tx.
    pub frame_tx_context: Option<FrameTxContext>,
    /// Optional cooperative cancellation callback checked on control-flow jumps (`JUMP`/`JUMPI`).
    /// Always `None` during canonical execution (zero overhead); general callback contract that
    /// supports arbitrary closures (including memory inspection or unwind).
    pub cancel_check: Option<&'a (dyn Fn() -> bool + Sync)>,
    /// Optional pure-atomic cooperative cancellation descriptor for speculative warmers.
    /// Always `None` during canonical execution (zero overhead); keeps TCO jump superinstructions
    /// active and avoids per-jump register spills, memory base refreshes, and slot-cache clears.
    pub cancel_atomic: Option<AtomicCancel<'a>>,
    /// Whether this VM invocation is a speculative warming/prewarming run rather than canonical
    /// demand execution (keeps EIP-7702 authority cache insertions in the bounded probationary
    /// tier so speculative runs cannot evict demand-verified authorities).
    pub speculative: bool,
    /// Pre-refund, pre-EIP-7623-floor gas consumed by the transaction (`intrinsic + execution`),
    /// populated by `DefaultHook::finalize_execution` so speculative discovery yield gates can
    /// separate actual EVM execution work from calldata gas floors without touching the hot loop.
    pub pre_floor_gas_used: Option<u64>,

    /// Whether the top-level call-frame backup must be PRESERVED (deep-cloned) on the
    /// revert / invalid-tx paths because a `BackupHook` will read it in `finalize_execution`
    /// to build the tx-level undo snapshot. Derived from the installed `hooks` (via
    /// [`Hook::reads_top_level_backup`]) rather than from `vm_type`, so it stays correct if
    /// hook wiring changes; `add_hook` keeps it in sync for the `BackupHook` that
    /// `stateless_execute` installs after construction. False for normal L1 block execution
    /// (no `BackupHook`), where the backup is dead once the cache is restored and can be moved
    /// out instead of cloned.
    pub(crate) preserve_top_level_backup: bool,
    /// Set only during [`VM::execute_fresh`]'s root-frame execution when root-frame substate
    /// journaling is elided (`substate.checkpoints` empty): stores the pre-execution
    /// `substate.refunded_gas` (preserving any EIP-7702 authorization refund) to restore on
    /// top-level revert. Always `None` during [`VM::execute`].
    pub(crate) root_revert_refunded_gas: Option<u64>,
    /// EIP-8037: Accumulated state gas for this transaction (Amsterdam+).
    /// Signed: goes negative when inline refunds exceed gross charges in the local frame
    /// (e.g. SSTORE 0→x→0 restoration matching an ancestor's charge).
    pub state_gas_used: i64,
    /// EIP-8037: State gas reservoir pre-funded from excess gas_limit (Amsterdam+).
    pub state_gas_reservoir: u64,
    /// EIP-8037: Initial reservoir at tx start (before any execution). Captured in
    /// add_intrinsic_gas so block-dimensional regular gas can be computed
    /// independently of mid-tx reservoir activity (auth refunds, SSTORE credits).
    pub state_gas_reservoir_initial: u64,
    /// EIP-8037: Cumulative state gas that spilled to regular gas during execution
    /// (when reservoir was insufficient). Subtracted when computing dimensional
    /// regular gas for block accounting — EELS charge_state_gas spills don't
    /// increment regular_gas_used.
    pub state_gas_spill: u64,
    /// EIP-8037: Dynamic cost per state byte (computed from block_gas_limit, Amsterdam+).
    pub cost_per_state_byte: u64,
    /// EIP-8037: State gas for new account creation (STATE_BYTES_PER_NEW_ACCOUNT * cost_per_state_byte).
    pub state_gas_new_account: u64,
    /// EIP-8037: State gas for storage slot creation (STATE_BYTES_PER_STORAGE_SET * cost_per_state_byte).
    pub state_gas_storage_set: u64,
    /// EIP-8037: State gas for the 23-byte EIP-7702 delegation indicator
    /// (STATE_BYTES_PER_AUTH_BASE * cost_per_state_byte). Charged in-region by
    /// `eip7702_set_access_code` (EELS `set_delegation`) once per authority when a
    /// net-new delegation indicator is written, and never credited back.
    pub state_gas_auth_base: u64,
    /// EIP-8037: intrinsic state gas (`tx_env.intrinsic_state_gas` in EELS). Captured at
    /// `add_intrinsic_gas` time. ethrex lumps intrinsic + execution into `state_gas_used`,
    /// so on top-level error this field is what we leave behind when refunding the
    /// execution portion to the reservoir — block accounting then bills the intrinsic
    /// (matches EELS `tx_state_gas = intrinsic_state_gas + tx_output.state_gas_used`).
    pub intrinsic_state_gas: u64,
    /// EIP-8037: set by `prepare_execution` when the in-region value-to-not-alive
    /// `NEW_ACCOUNT` charge fires (a value-bearing call to a not-yet-alive
    /// recipient). Consumed once, at the top of `run_execution`, to decide
    /// whether an Amsterdam precompile-halt must roll the charge back (the
    /// recipient never materializes on halt).
    pub value_new_account_charged: bool,
    /// EIP-8037: `current_call_frame.state_gas_used_at_entry` captured by
    /// `enter_prepare_region` right before the atomic prepare region (EIP-7702
    /// auth + prepare-dispatch charges) begins. `fail_prepare_region` rewinds the
    /// frame's `state_gas_used` back to this pre-region baseline on an internal OOG,
    /// mirroring EELS `restore_tx_state(prep_snapshot)`.
    pub prep_baseline_state_gas: i64,
    /// EIP-8037: `state_gas_reservoir` captured by `enter_prepare_region`. The
    /// `set_delegation` auth lock-in zeroes the frame spill, so `fail_prepare_region`
    /// cannot reconstruct the pre-region reservoir from `refill_frame_state_gas`
    /// arithmetic; it restores this captured value directly (EELS
    /// `message.state_gas_reservoir = prep_reservoir`).
    pub prep_baseline_reservoir: u64,
    /// EIP-8037: cumulative `state_gas_spill` captured by `enter_prepare_region`, so
    /// `fail_prepare_region` restores block-accounting spill to its pre-region value
    /// (the region's spilled state gas is fully rolled back / burned as regular).
    pub prep_baseline_state_gas_spill: u64,
    /// EIP-8037: pre-region key-space snapshot of `call_frame_backup`, recorded by
    /// `enter_prepare_region`. Lets `fail_prepare_region` revert only region-added
    /// writes, leaving the sender nonce-bump / fee-deduction entries intact.
    pub prep_region_backup_marker: PrepareRegionBackupMarker,
    /// EIP-8037: set by `fail_prepare_region` when an internal OOG rolls back the
    /// atomic prepare region. Consumed by `run_execution`, which turns it into a
    /// full-gas revert `ContextResult` (mirrors EELS depth-0
    /// `except ExceptionalHalt: evm.regular_gas_used += evm.gas_left; evm.gas_left = 0`)
    /// instead of a tx-level rejection `Err` that would wrongly invalidate the block.
    pub pending_prep_oog: bool,
    /// The opcode table mapping opcodes to opcode handlers for fast lookup.
    /// A shared `&'static` reference to a per-fork table that is `const`-built once for the
    /// whole process (immutable), so each VM holds only a pointer instead of a 2 KB inline copy.
    pub(crate) opcode_table: &'static [OpCodeFn; 256],
    /// Crypto provider for cryptographic operations.
    pub crypto: &'a dyn Crypto,
    /// Optional stateless validator for the EXECUTE precompile.
    /// `None` on VMs that never dispatch EXECUTE (guest program, witness
    /// generation, the stateless validator itself) — those paths can't supply
    /// one without a dependency cycle or recursion.
    pub stateless_validator: Option<&'a dyn crate::StatelessValidator>,
    /// Per-TCO-chain warm-storage & crypto fast-path cache (invalidated on TCO exit).
    #[cfg(all(
        feature = "nightly-tco",
        not(feature = "perf_opcode_timings"),
        not(target_os = "zkvm"),
        any(target_arch = "x86_64", target_arch = "aarch64")
    ))]
    pub(crate) tco_cache: TcoSlotCache,
}

/// secp256k1 group order `n`.
const SECP256K1_N: [u8; 32] = [
    0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xfe,
    0xba, 0xae, 0xdc, 0xe6, 0xaf, 0x48, 0xa0, 0x3b, 0xbf, 0xd2, 0x5e, 0x8c, 0xd0, 0x36, 0x41, 0x41,
];
/// secp256k1 `n / 2`.
const SECP256K1_N_HALF: [u8; 32] = [
    0x7f, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff,
    0x5d, 0x57, 0x6e, 0x73, 0x57, 0xa4, 0x50, 0x1d, 0xdf, 0xe9, 0x2f, 0x46, 0x68, 0x1b, 0x20, 0xa0,
];
/// P-256 (secp256r1) group order `n`.
const SECP256R1_N: [u8; 32] = [
    0xff, 0xff, 0xff, 0xff, 0x00, 0x00, 0x00, 0x00, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff,
    0xbc, 0xe6, 0xfa, 0xad, 0xa7, 0x17, 0x9e, 0x84, 0xf3, 0xb9, 0xca, 0xc2, 0xfc, 0x63, 0x25, 0x51,
];
/// P-256 (secp256r1) `n / 2`.
const SECP256R1_N_HALF: [u8; 32] = [
    0x7f, 0xff, 0xff, 0xff, 0x80, 0x00, 0x00, 0x00, 0x7f, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff,
    0xde, 0x73, 0x7d, 0x56, 0xd3, 0x8b, 0xcf, 0x42, 0x79, 0xdc, 0xe5, 0x61, 0x7e, 0x31, 0x92, 0xa8,
];

/// True when the big-endian 32-byte scalar is in `(0, upper)`.
fn scalar_below(scalar: &[u8], upper: &[u8; 32]) -> bool {
    scalar.iter().any(|&b| b != 0) && scalar < &upper[..]
}

/// True when the big-endian 32-byte scalar is in `(0, upper]`.
fn scalar_at_most(scalar: &[u8], upper: &[u8; 32]) -> bool {
    scalar.iter().any(|&b| b != 0) && scalar <= &upper[..]
}

/// Validate every EIP-8141 outer signature against the canonical `sig_hash`.
/// Returns false if any signature is malformed or invalid. Verification gas is
/// intrinsic (already in `standard_gas_limit`), so a scratch budget is used for the
/// crypto precompiles and their deduction is ignored.
#[expect(
    clippy::indexing_slicing,
    reason = "signature length is checked before each fixed-offset slice"
)]
pub fn validate_frame_signatures(
    signatures: &[ethrex_common::types::FrameSignature],
    sig_hash: ethrex_common::H256,
    sender: ethrex_common::Address,
    fork: Fork,
    crypto: &dyn Crypto,
) -> bool {
    use ethrex_common::types::{
        FRAME_SIG_SCHEME_ARBITRARY, FRAME_SIG_SCHEME_P256, FRAME_SIG_SCHEME_SECP256K1,
    };
    for sig in signatures {
        // Resolve the signed message.
        let msg: [u8; 32] = match sig.msg.len() {
            0 => sig_hash.0,
            32 => {
                let mut m = [0u8; 32];
                m.copy_from_slice(&sig.msg);
                if m == [0u8; 32] {
                    return false;
                }
                m
            }
            _ => return false,
        };
        let mut scratch_gas = u64::MAX;
        match sig.scheme {
            FRAME_SIG_SCHEME_SECP256K1 => {
                if sig.signature.len() != 65 {
                    return false;
                }
                let v = sig.signature[0];
                let r = &sig.signature[1..33];
                let s = &sig.signature[33..65];
                // EIP-8141 requires a canonical signature: `v` is a bare recovery
                // id (0 or 1), `0 < r < n`, and low-s per EIP-2 (`0 < s <= n/2`),
                // so each signature has exactly one encoding.
                if v > 1 || !scalar_below(r, &SECP256K1_N) || !scalar_at_most(s, &SECP256K1_N_HALF)
                {
                    return false;
                }
                // The ecrecover precompile takes `v` in EVM form (27 or 28).
                let mut calldata = vec![0u8; 128];
                calldata[..32].copy_from_slice(&msg);
                calldata[63] = v.saturating_add(27);
                calldata[64..96].copy_from_slice(r);
                calldata[96..128].copy_from_slice(s);
                let Ok(result) =
                    crate::precompiles::ecrecover(&calldata, &mut scratch_gas, fork, crypto)
                else {
                    return false;
                };
                if result.len() != 32 {
                    return false;
                }
                let recovered = ethrex_common::Address::from_slice(&result[12..]);
                if recovered == ethrex_common::Address::zero() {
                    return false;
                }
                // Per EIP-8141, an absent signer resolves to tx.sender (used for
                // introspection too); the recovered key must equal the resolved signer.
                if recovered != sig.signer.unwrap_or(sender) {
                    return false;
                }
            }
            FRAME_SIG_SCHEME_P256 => {
                if sig.signature.len() != 128 {
                    return false;
                }
                let r = &sig.signature[0..32];
                let s = &sig.signature[32..64];
                let qx = &sig.signature[64..96];
                let qy = &sig.signature[96..128];
                // EIP-8141 requires `0 < r < n` and low-s (`0 < s <= n/2`) so each
                // signature has one encoding. P256VERIFY itself accepts high-s, so
                // signers must normalize `s` to `n - s` before use.
                if !scalar_below(r, &SECP256R1_N) || !scalar_at_most(s, &SECP256R1_N_HALF) {
                    return false;
                }
                // signer = keccak256(qx || qy)[12:]  (NO domain separator)
                let mut pk = Vec::with_capacity(64);
                pk.extend_from_slice(qx);
                pk.extend_from_slice(qy);
                let h = ethrex_crypto::keccak::keccak_hash(&pk);
                // Per EIP-8141, an absent signer resolves to tx.sender (used for
                // introspection too); the derived key must equal the resolved signer.
                if ethrex_common::Address::from_slice(&h[12..]) != sig.signer.unwrap_or(sender) {
                    return false;
                }
                let mut calldata = vec![0u8; 160];
                calldata[..32].copy_from_slice(&msg);
                calldata[32..64].copy_from_slice(r);
                calldata[64..96].copy_from_slice(s);
                calldata[96..128].copy_from_slice(qx);
                calldata[128..160].copy_from_slice(qy);
                let Ok(result) =
                    crate::precompiles::p_256_verify(&calldata, &mut scratch_gas, fork, crypto)
                else {
                    return false;
                };
                if result.len() != 32 || result[31] != 1 {
                    return false;
                }
            }
            FRAME_SIG_SCHEME_ARBITRARY => {
                // ARBITRARY: no protocol crypto; the signer must be empty. A
                // custom verifier reads the raw bytes via SIGPARAM 0x04.
                if sig.signer.is_some() {
                    return false;
                }
            }
            _ => return false,
        }
    }
    true
}

/// Find the end of the atomic batch containing `failed_idx`, per EIP-8141:
/// a batch is a maximal contiguous run of frames whose ATOMIC_BATCH_FLAG is
/// set, terminated by the first frame without the flag. Static validation
/// guarantees no VERIFY frame carries the flag or terminates a batch, so every
/// frame in the returned range is DEFAULT or SENDER. Returns the index of the
/// batch's terminating frame.
///
/// Exposed (hidden) for the `ethrex-test` crate's frame-batch unit tests; not
/// part of the stable public API.
#[doc(hidden)]
pub fn find_batch_end(frames: &[Frame], failed_idx: usize) -> usize {
    frames
        .get(failed_idx..)
        .and_then(|rest| rest.iter().position(|f| !f.is_atomic_batch()))
        .map(|offset| failed_idx.saturating_add(offset))
        .unwrap_or(failed_idx)
}

impl<'a> VM<'a> {
    /// Constructs a VM, allocating a fresh 32 KB root call-frame stack.
    ///
    /// Hot block execution should prefer [`VM::new_pooled`], which draws the root stack from a
    /// reusable pool instead of allocating + zeroing one per transaction.
    pub fn new(
        env: Environment,
        db: &'a mut GeneralizedDatabase,
        tx: &'a Transaction,
        tracer: LevmCallTracer,
        vm_type: VMType,
        crypto: &'a dyn Crypto,
        stateless_validator: Option<&'a dyn crate::StatelessValidator>,
    ) -> Result<Self, VMError> {
        Self::new_with_root_stack(
            env,
            db,
            tx,
            tracer,
            vm_type,
            crypto,
            stateless_validator,
            Stack::default(),
            Memory::default(),
            None,
            take_pooled_call_frames(),
            StateJournal::take_pooled(),
        )
    }

    /// Like [`VM::new`], but draws the root call-frame stack from `stack_pool` (falling back to a
    /// fresh `Stack::default()` only when the pool is empty) and adopts the remaining pooled
    /// stacks for sub-call frames. This avoids the per-tx 32 KB stack alloc+zero on a warm pool —
    /// the dominant allocation for transfer-heavy blocks, where the root frame is the only frame.
    ///
    /// It also adopts `initcode_pool` as the VM's pool of CREATE initcode buffers, so a
    /// transaction reuses the buffers an earlier one left.
    ///
    /// Pair with [`VM::reclaim_into`] after execution to return every stack (root + sub-frame)
    /// to `stack_pool`, the root memory buffer to `memory_pool` and the initcode buffers to
    /// `initcode_pool`, so the next tx reuses them.
    #[allow(clippy::too_many_arguments)]
    pub fn new_pooled(
        env: Environment,
        db: &'a mut GeneralizedDatabase,
        tx: &'a Transaction,
        tracer: LevmCallTracer,
        vm_type: VMType,
        crypto: &'a dyn Crypto,
        stateless_validator: Option<&'a dyn crate::StatelessValidator>,
        stack_pool: &mut Vec<Stack>,
        memory_pool: &mut Vec<Memory>,
        initcode_pool: &mut Vec<InitcodeBuffer>,
    ) -> Result<Self, VMError> {
        Self::new_pooled_with_substate(
            env,
            db,
            tx,
            tracer,
            vm_type,
            crypto,
            stateless_validator,
            stack_pool,
            memory_pool,
            initcode_pool,
            None,
        )
    }

    /// Like [`VM::new_pooled`], additionally reusing a cleared [`Substate`] across transactions
    /// in the same block to avoid per-tx HashMap/HashSet/Vec heap allocation churn.
    #[allow(clippy::too_many_arguments)]
    pub fn new_pooled_with_substate(
        env: Environment,
        db: &'a mut GeneralizedDatabase,
        tx: &'a Transaction,
        tracer: LevmCallTracer,
        vm_type: VMType,
        crypto: &'a dyn Crypto,
        stateless_validator: Option<&'a dyn crate::StatelessValidator>,
        stack_pool: &mut Vec<Stack>,
        memory_pool: &mut Vec<Memory>,
        initcode_pool: &mut Vec<InitcodeBuffer>,
        substate_pool: Option<&mut Option<Substate>>,
    ) -> Result<Self, VMError> {
        // Reuse a pooled stack for the root frame. `clear()` only resets the offset (no zeroing),
        // which is sound because the EVM never reads stack slots it didn't write — the same
        // invariant that already makes sub-frame pooling safe.
        let mut root_stack = stack_pool.pop().unwrap_or_default();
        root_stack.clear();
        // Reuse a pooled root memory buffer (capacity retained from a prior tx, contents dropped).
        // `reclaim_into` truncates it to length 0, so `resize`'s zero-fill invariant holds. Only
        // the root buffer is pooled: sub-frame memories are `Rc` clones of it (`next_memory`).
        let mut root_memory = memory_pool.pop().unwrap_or_default();
        root_memory.reset_for_reuse();
        let pooled_substate = substate_pool.and_then(Option::take);
        let mut vm = Self::new_with_root_stack(
            env,
            db,
            tx,
            tracer,
            vm_type,
            crypto,
            stateless_validator,
            root_stack,
            root_memory,
            pooled_substate,
            take_pooled_call_frames(),
            StateJournal::take_pooled(),
        )?;
        // Adopt the caller's pooled stacks for sub-frames; returned via `reclaim_into`.
        mem::swap(&mut vm.stack_pool, stack_pool);
        // Likewise the initcode buffers. A pool that started empty with every transaction would
        // make each one allocate its buffers afresh and drop them with its VM, which a zkVM
        // guest's bump allocator never reclaims.
        mem::swap(&mut vm.initcode_pool, initcode_pool);
        Ok(vm)
    }

    /// Like [`VM::new_pooled_with_substate`], drawing every reusable per-tx container
    /// (`Stack`, `Memory`, `InitcodeBuffer`, `Substate`, `Vec<CallFrame>`, and `StateJournal`)
    /// directly from `scratch` with zero thread-local `RefCell` lookups.
    ///
    /// Pair with [`VM::reclaim_into_scratch`] on both success and error paths.
    #[allow(clippy::too_many_arguments)]
    pub fn new_with_scratch(
        env: Environment,
        db: &'a mut GeneralizedDatabase,
        tx: &'a Transaction,
        tracer: LevmCallTracer,
        vm_type: VMType,
        crypto: &'a dyn Crypto,
        stateless_validator: Option<&'a dyn crate::StatelessValidator>,
        scratch: &mut VmScratch,
    ) -> Result<Self, VMError> {
        let mut root_stack = scratch.stack_pool.pop().unwrap_or_default();
        root_stack.clear();
        let mut root_memory = scratch.memory_pool.pop().unwrap_or_default();
        root_memory.reset_for_reuse();
        let pooled_substate = scratch.substate_pool.take();
        let mut call_frames = mem::take(&mut scratch.call_frames_pool);
        call_frames.clear();
        let mut state_journal = scratch.state_journal_pool.take().unwrap_or_default();
        state_journal.prepare_for_new_tx();
        let mut vm = Self::new_with_root_stack(
            env,
            db,
            tx,
            tracer,
            vm_type,
            crypto,
            stateless_validator,
            root_stack,
            root_memory,
            pooled_substate,
            call_frames,
            state_journal,
        )?;
        mem::swap(&mut vm.stack_pool, &mut scratch.stack_pool);
        mem::swap(&mut vm.initcode_pool, &mut scratch.initcode_pool);
        Ok(vm)
    }

    /// Returns every reusable per-tx container directly into `scratch` with bounded capacity
    /// caps and zero thread-local `RefCell` lookups. Must run on both success and error paths.
    pub fn reclaim_into_scratch(mut self, scratch: &mut VmScratch) {
        mem::swap(&mut self.stack_pool, &mut scratch.stack_pool);
        mem::swap(&mut self.initcode_pool, &mut scratch.initcode_pool);
        self.substate.clear_for_pool();
        scratch.substate_pool = Some(self.substate);
        self.state_journal.clear_and_cap_for_pool();
        scratch.state_journal_pool = Some(self.state_journal);
        let mut root_stack = self.current_call_frame.stack;
        root_stack.clear();
        scratch.stack_pool.push(root_stack);
        self.call_frames.clear();
        if self.call_frames.capacity() > crate::call_frame::MAX_POOLED_CALL_FRAMES {
            self.call_frames
                .shrink_to(crate::call_frame::MAX_POOLED_CALL_FRAMES);
        }
        self.current_call_frame.calldata = CallData::default();
        let mut root_memory = self.current_call_frame.memory;
        root_memory.reset_for_reuse();
        scratch.memory_pool.push(root_memory);
        scratch.call_frames_pool = self.call_frames;
    }

    /// Returns this VM's reusable buffers to the caller's pools so the next transaction reuses
    /// them instead of allocating: every stack (root call-frame stack plus any sub-frame stacks
    /// still pooled internally) to `stack_pool`, the root memory buffer to `memory_pool`, and the
    /// pooled initcode buffers to `initcode_pool`.
    /// Must run on both the success and error paths of [`VM::execute`].
    pub fn reclaim_into(
        self,
        stack_pool: &mut Vec<Stack>,
        memory_pool: &mut Vec<Memory>,
        initcode_pool: &mut Vec<InitcodeBuffer>,
    ) {
        self.reclaim_into_with_substate(stack_pool, memory_pool, initcode_pool, None);
    }

    /// Like [`VM::reclaim_into`], also returning the VM's [`Substate`] to `substate_pool`
    /// so the next transaction reuses its hash tables and journal buffers.
    pub fn reclaim_into_with_substate(
        mut self,
        stack_pool: &mut Vec<Stack>,
        memory_pool: &mut Vec<Memory>,
        initcode_pool: &mut Vec<InitcodeBuffer>,
        substate_pool: Option<&mut Option<Substate>>,
    ) {
        // Hand the internal sub-frame pool back to the caller first.
        mem::swap(&mut self.stack_pool, stack_pool);
        mem::swap(&mut self.initcode_pool, initcode_pool);
        if let Some(pool) = substate_pool {
            self.substate.clear_for_pool();
            *pool = Some(self.substate);
        }
        self.state_journal.return_to_pool();
        // Then reclaim the root frame's stack. Moving it out by value (VM/CallFrame have no Drop)
        // avoids leaving a fresh 32 KB `Stack::default()` placeholder behind — which a
        // `mem::take`/`mem::replace` against an empty pool would force, defeating the win on
        // exactly the transfer-only blocks (no sub-frames ever seed the pool) we target.
        let mut root_stack = self.current_call_frame.stack;
        root_stack.clear();
        stack_pool.push(root_stack);
        // Reclaim the root memory buffer with its grown capacity. `reset_for_reuse` truncates it
        // to length 0 (capacity kept) so the next tx's `resize` zero-fills correctly.
        //
        // Every call frame shares the same `Rc<RefCell<Vec<u8>>>` buffer, so on the error path the
        // ancestor frames left in `call_frames` (error propagation unwinds out of `execute` without
        // popping them) still hold clones. Drop them first so the buffer is `Rc`-unique on BOTH
        // paths before we clear it — otherwise the clear would propagate to a frame still holding a
        // reference. `CallFrame` has no `Drop` and these frames are never read again, so dropping
        // them early is free. The frame left current on the error path may be a callee whose
        // arguments are a view of the buffer (`CallData`), which holds a clone as well.
        self.call_frames.clear();
        self.current_call_frame.calldata = CallData::default();
        let mut root_memory = self.current_call_frame.memory;
        // When no external caller retained a `Memory`/`CallData` clone, `reset_for_reuse` clears
        // the backing `Vec<u8>` in place and preserves capacity; if a host still holds a clone,
        // `reset_for_reuse` detaches cleanly instead of corrupting the retained view.
        root_memory.reset_for_reuse();
        memory_pool.push(root_memory);
        // The emptied frame buffer goes to the thread's pool, so the next VM's first sub-call
        // does not allocate it again.
        return_call_frames_to_pool(self.call_frames);
    }

    #[allow(clippy::too_many_arguments)]
    fn new_with_root_stack(
        env: Environment,
        db: &'a mut GeneralizedDatabase,
        tx: &'a Transaction,
        tracer: LevmCallTracer,
        vm_type: VMType,
        crypto: &'a dyn Crypto,
        stateless_validator: Option<&'a dyn crate::StatelessValidator>,
        root_stack: Stack,
        root_memory: Memory,
        pooled_substate: Option<Substate>,
        call_frames: Vec<CallFrame>,
        state_journal: StateJournal,
    ) -> Result<Self, VMError> {
        db.tx_backup = None; // If BackupHook is enabled, it will contain backup at the end of tx execution.

        let mut substate = match pooled_substate {
            Some(mut s) => {
                s.reset_for_reuse(&env, tx);
                s
            }
            None => Substate::initialize(&env, tx)?,
        };

        let (callee, is_create) = Self::get_tx_callee(tx, db, &env, &mut substate)?;

        let fork = env.config.fork;

        #[expect(
            clippy::arithmetic_side_effects,
            reason = "byte-count constants are small (<200) and cpsb is bounded by block_gas_limit/year formula"
        )]
        let (cpsb, state_gas_new_account, state_gas_storage_set, state_gas_auth_base) =
            if fork >= Fork::Amsterdam {
                let cpsb = compute_cost_per_state_byte(env.block_gas_limit);
                (
                    cpsb,
                    STATE_BYTES_PER_NEW_ACCOUNT * cpsb,
                    STATE_BYTES_PER_STORAGE_SET * cpsb,
                    STATE_BYTES_PER_AUTH_BASE * cpsb,
                )
            } else {
                (0, 0, 0, 0)
            };

        // Derive whether the top-level backup must be preserved from the installed hooks rather
        // than from `vm_type`. The flag's real meaning is "a hook reads the top-level backup in
        // `finalize_execution`," which today is the `BackupHook` on L2 / stateless. Deriving it
        // keeps the flag correct if hook wiring ever changes (e.g. a future `vm_type` that adds
        // `BackupHook`, or L2 dropping it), and `add_hook` keeps it in sync for the `BackupHook`
        // that `stateless_execute` installs after construction. L1 block execution installs no
        // `BackupHook` (see `l1_hooks`) unless a block builder asked for backups, so the backup
        // is dead once the cache is restored.
        let mut hooks = VmHooks::from_vm_type(&vm_type);
        if db.keep_tx_backup {
            hooks.enable_backup();
        }
        let preserve_top_level_backup = hooks.reads_top_level_backup();

        let tx_epoch = db.begin_tx();
        let mut vm = Self {
            call_frames,
            substate,
            state_journal,
            db,
            tx_epoch,
            tx,
            hooks,
            cached_min_gas_used: None,
            tracer,
            opcode_tracer: LevmOpcodeTracer::disabled(),
            validation_observer: ValidationObserver::disabled(),
            debug_mode: DebugMode::disabled(),
            stack_pool: Vec::new(),
            initcode_pool: Vec::new(),
            vm_type,
            cancel_check: None,
            cancel_atomic: None,
            speculative: false,
            pre_floor_gas_used: None,
            preserve_top_level_backup,
            root_revert_refunded_gas: None,
            state_gas_used: 0,
            state_gas_reservoir: 0,
            state_gas_reservoir_initial: 0,
            state_gas_spill: 0,
            cost_per_state_byte: cpsb,
            state_gas_new_account,
            state_gas_storage_set,
            state_gas_auth_base,
            intrinsic_state_gas: 0,
            value_new_account_charged: false,
            prep_baseline_state_gas: 0,
            prep_baseline_reservoir: 0,
            prep_baseline_state_gas_spill: 0,
            prep_region_backup_marker: PrepareRegionBackupMarker::default(),
            pending_prep_oog: false,
            current_call_frame: CallFrame::new(
                env.origin,
                callee,
                Address::default(), // Will be assigned at the end of prepare_execution
                Code::default(),    // Will be assigned at the end of prepare_execution
                tx.value(),
                CallData::from_bytes_ref(tx.data()),
                false,
                env.gas_limit,
                0,
                true,
                is_create,
                0,
                0,
                root_stack,
                root_memory,
            ),
            env,
            validate_base_fee: true,
            frame_tx_context: None,
            opcode_table: VM::build_opcode_table(fork),
            crypto,
            stateless_validator,
            #[cfg(all(
                feature = "nightly-tco",
                not(feature = "perf_opcode_timings"),
                not(target_os = "zkvm"),
                any(target_arch = "x86_64", target_arch = "aarch64")
            ))]
            tco_cache: TcoSlotCache::default(),
        };

        if vm.tracer.active {
            let call_type = if is_create {
                CallType::CREATE
            } else {
                CallType::CALL
            };
            vm.tracer.enter(
                call_type,
                vm.env.origin,
                callee,
                vm.tx.value(),
                vm.env.gas_limit,
                &vm.current_call_frame.calldata,
            )?;
        }

        #[cfg(feature = "debug")]
        {
            // Enable debug mode for printing in Solidity contracts.
            vm.debug_mode.enabled = true;
        }

        Ok(vm)
    }

    fn enable_backup_hook(&mut self) {
        self.hooks.enable_backup();
        self.preserve_top_level_backup = self.hooks.reads_top_level_backup();
    }

    /// EIP-8037: Charge state gas, drawing from reservoir first, spilling to gas_remaining if exhausted.
    ///
    /// Must only be called for Amsterdam+ forks. All call sites must guard with
    /// `fork >= Fork::Amsterdam` before invoking this method.
    #[expect(
        clippy::arithmetic_side_effects,
        reason = "arithmetic proven safe by min()"
    )]
    pub fn increase_state_gas(&mut self, gas: u64) -> Result<(), VMError> {
        debug_assert!(
            self.env.config.fork >= Fork::Amsterdam,
            "increase_state_gas called pre-Amsterdam"
        );
        // Draw from reservoir first; only spill to gas_remaining if reservoir exhausted
        let from_reservoir = self.state_gas_reservoir.min(gas);
        // Safe: from_reservoir <= gas
        let spill = gas - from_reservoir;
        if spill > 0 {
            // Charge spill from gas_remaining first — if OOG, return early
            // without mutating reservoir or state_gas_used (matches EELS behavior)
            self.current_call_frame.increase_consumed_gas(spill)?;
        }
        // Safe: from_reservoir = min(reservoir, gas) so reservoir >= from_reservoir
        self.state_gas_reservoir -= from_reservoir;
        // Only increment state_gas_used AFTER the charge succeeds.
        // state_gas_used is i64; tx gas_limit caps charges well below i64::MAX.
        self.state_gas_used = self
            .state_gas_used
            .checked_add(i64::try_from(gas).map_err(|_| InternalError::Overflow)?)
            .ok_or(InternalError::Overflow)?;
        // Track the spill for block-accounting: EELS charge_state_gas spills
        // don't count toward regular_gas_used for the regular dimension.
        self.state_gas_spill = self
            .state_gas_spill
            .checked_add(spill)
            .ok_or(InternalError::Overflow)?;
        // Per-frame spill: EELS charge_state_gas does `frame_state_gas_spilled += remainder`.
        // LIFO refund source; propagated to parent on child success.
        self.current_call_frame.frame_state_gas_spilled = self
            .current_call_frame
            .frame_state_gas_spilled
            .checked_add(spill)
            .ok_or(InternalError::Overflow)?;
        Ok(())
    }

    /// EIP-8037 `credit_state_gas_refund`: refund `amount` LIFO, mirroring EELS. The portion
    /// spilled past the reservoir into this frame's `gas_remaining` (`frame_state_gas_spilled`)
    /// is returned to `gas_remaining` first; only the remainder flows to the shared reservoir.
    /// `state_gas_used` drops by the full `amount` (may go negative when the matching charge lives
    /// in an ancestor frame). Block accounting: both spill counters drop by the
    /// `gas_remaining`-credited portion only, never the full `amount`. Amsterdam+ only.
    #[expect(
        clippy::arithmetic_side_effects,
        reason = "subtractions proven safe by min()"
    )]
    pub fn credit_state_gas_refund(&mut self, amount: u64) -> Result<(), VMError> {
        debug_assert!(
            self.env.config.fork >= Fork::Amsterdam,
            "credit_state_gas_refund called pre-Amsterdam"
        );
        // LIFO: drain the frame's spill (gas borrowed from gas_remaining) first.
        // Compute every checked counter BEFORE mutating any field so an overflow/underflow error
        // can never leave partially updated state-gas accounting behind.
        let from_gas_left = self.current_call_frame.frame_state_gas_spilled.min(amount);
        let new_gas_remaining = self
            .current_call_frame
            .gas_remaining
            .checked_add(i64::try_from(from_gas_left).map_err(|_| InternalError::Overflow)?)
            .ok_or(InternalError::Overflow)?;
        let new_state_gas_spill = self
            .state_gas_spill
            .checked_sub(from_gas_left)
            .ok_or(InternalError::Underflow)?;
        // Safe: from_gas_left = min(spill, amount) <= amount.
        let to_reservoir = amount - from_gas_left;
        let new_state_gas_reservoir = self
            .state_gas_reservoir
            .checked_add(to_reservoir)
            .ok_or(InternalError::Overflow)?;
        // state_gas_used always drops by the full amount (may go negative).
        let new_state_gas_used = self
            .state_gas_used
            .checked_sub(i64::try_from(amount).map_err(|_| InternalError::Overflow)?)
            .ok_or(InternalError::Overflow)?;

        self.current_call_frame.gas_remaining = new_gas_remaining;
        // Safe: from_gas_left = min(spill, amount) <= frame_state_gas_spilled.
        self.current_call_frame.frame_state_gas_spilled -= from_gas_left;
        self.state_gas_spill = new_state_gas_spill;
        self.state_gas_reservoir = new_state_gas_reservoir;
        self.state_gas_used = new_state_gas_used;
        Ok(())
    }

    /// Refund the EIP-8037 new-account state gas when `charged` is true. Used by the
    /// CALL paths where a value-bearing call to an empty account charged the new-account
    /// state gas but no account ends up created (insufficient balance, max depth, child
    /// revert / failed precompile).
    #[inline]
    pub fn refund_new_account_state_gas(&mut self, charged: bool) -> Result<(), VMError> {
        if charged {
            self.credit_state_gas_refund(self.state_gas_new_account)?;
        }
        Ok(())
    }

    /// EIP-8037 `repay_state_gas_spill` (EELS `incorporate_child`, success arm): once a
    /// successful child's gas has merged into this frame, the reservoir repays the spill
    /// still outstanding, up to what the reservoir holds.
    ///
    /// A refund can land in a different frame than the charge it undoes: the refunding
    /// frame's spill may be smaller than the refund, so the excess credits the reservoir
    /// even though the charge drew from `gas_remaining`. The merge is where the claim
    /// (this frame's spill) and the credit (the reservoir) first share a frame, so that
    /// is where the two pools settle between themselves.
    ///
    /// No state creation is undone, so `state_gas_used` does not move: the gas only
    /// crosses back between the pools it drifted across. Both settlements stay
    /// unchanged, which is what makes this repayment billing-neutral:
    /// - user gas (`gas_limit - gas_remaining - state_gas_reservoir`) is unchanged
    ///   because `gas_remaining` rises by exactly what the reservoir loses;
    /// - the EIP-7778 regular dimension subtracts the cumulative `state_gas_spill`, so
    ///   that counter drops by the repayment too — the reservoir (the state dimension)
    ///   covered the charge after all, so it must stop being billed as regular gas.
    ///
    /// A failed child repays nothing: its rollback already restored the state whose
    /// removal any refund credited.
    #[expect(
        clippy::arithmetic_side_effects,
        reason = "subtractions proven safe by min()"
    )]
    pub fn repay_state_gas_spill(&mut self) -> Result<(), VMError> {
        debug_assert!(
            self.env.config.fork >= Fork::Amsterdam,
            "repay_state_gas_spill called pre-Amsterdam"
        );
        let repayment = self
            .state_gas_reservoir
            .min(self.current_call_frame.frame_state_gas_spilled);
        if repayment == 0 {
            return Ok(());
        }
        self.current_call_frame.gas_remaining = self
            .current_call_frame
            .gas_remaining
            .checked_add(i64::try_from(repayment).map_err(|_| InternalError::Overflow)?)
            .ok_or(InternalError::Overflow)?;
        // Safe: repayment = min(reservoir, frame spill) <= both.
        self.state_gas_reservoir -= repayment;
        self.current_call_frame.frame_state_gas_spilled -= repayment;
        // Block accounting: every frame spill is mirrored in the cumulative counter, so
        // it covers this repayment (`checked_sub` guards the invariant regardless).
        self.state_gas_spill = self
            .state_gas_spill
            .checked_sub(repayment)
            .ok_or(InternalError::Underflow)?;
        // EELS asserts the claim and the credit cannot both survive a repayment.
        debug_assert!(
            self.state_gas_reservoir == 0 || self.current_call_frame.frame_state_gas_spilled == 0
        );
        Ok(())
    }

    /// EIP-8037 `refill_frame_state_gas`: roll back this frame's state gas in LIFO
    /// order on revert or exceptional halt, mirroring EELS `refill_frame_state_gas`.
    ///
    /// `entry` is the value of `state_gas_used` when this frame began executing
    /// (`current_call_frame.state_gas_used_at_entry`). The frame's net charge is
    /// `frame_used = state_gas_used - entry`. Of that, `frame_state_gas_spilled` was
    /// drawn from `gas_remaining` (spilled past the reservoir) and the remainder came
    /// from the reservoir. LIFO refill returns the spilled portion to `gas_remaining`
    /// first and the rest to the reservoir, restoring the exact pools the charges drew
    /// from. `state_gas_used` is rolled back to `entry` and the per-frame spill counter
    /// is cleared.
    ///
    /// Revert-vs-halt equivalence (load-bearing): on revert, the spilled gas returns to
    /// `gas_remaining` (raising the sender refund / lowering raw_consumed) while
    /// `state_gas_spill` drops by the same amount, so the regular dimension in
    /// `refund_sender` (default_hook) drops by exactly the refilled spill. On exceptional
    /// halt the caller subsequently sets `gas_remaining = 0` and burns it to the regular
    /// dimension — but `state_gas_spill` was already decremented here, so the spilled gas
    /// stays counted as regular. Both paths are correct.
    ///
    /// Must only be called for Amsterdam+ forks.
    pub fn refill_frame_state_gas(&mut self, entry: i64) -> Result<(), VMError> {
        debug_assert!(
            self.env.config.fork >= Fork::Amsterdam,
            "refill_frame_state_gas called pre-Amsterdam"
        );
        // The frame's net state-gas charge since it began executing. May be
        // negative when the frame's inline refunds (e.g. an SSTORE clearing a
        // slot an ancestor set) exceeded its own gross charges.
        let frame_used = self
            .state_gas_used
            .checked_sub(entry)
            .ok_or(InternalError::Underflow)?;
        let spilled = self.current_call_frame.frame_state_gas_spilled;
        // LIFO invariant: any remaining spill is undrained own-charge, so it
        // implies frame_used >= 0. A net-negative frame_used only arises after
        // credit_state_gas_refund has already drained all spill (spilled == 0).
        debug_assert!(
            frame_used >= 0 || spilled == 0,
            "negative frame_used with positive spill violates LIFO invariant \
             (frame_used={frame_used}, spilled={spilled})"
        );
        // LIFO: return the spilled portion (borrowed from gas_remaining) first.
        self.current_call_frame.gas_remaining = self
            .current_call_frame
            .gas_remaining
            .checked_add(i64::try_from(spilled).map_err(|_| InternalError::Overflow)?)
            .ok_or(InternalError::Overflow)?;
        // The remainder (drawn from the reservoir) flows back to the reservoir.
        let to_reservoir = frame_used
            .checked_sub(i64::try_from(spilled).map_err(|_| InternalError::Overflow)?)
            .ok_or(InternalError::Overflow)?;
        // `to_reservoir` is negative in the cross-ancestor refund case
        // (frame_used < 0); clamp so the reservoir never goes negative.
        let reservoir_signed =
            i64::try_from(self.state_gas_reservoir).map_err(|_| InternalError::Overflow)?;
        self.state_gas_reservoir = u64::try_from(
            reservoir_signed
                .checked_add(to_reservoir)
                .ok_or(InternalError::Overflow)?
                .max(0),
        )
        .map_err(|_| InternalError::Overflow)?;
        // Roll back state_gas_used to the frame's entry baseline.
        self.state_gas_used = entry;
        // Block accounting: the refilled spill is no longer regular gas.
        self.state_gas_spill = self
            .state_gas_spill
            .checked_sub(spilled)
            .ok_or(InternalError::Underflow)?;
        self.current_call_frame.frame_state_gas_spilled = 0;
        Ok(())
    }

    /// EIP-8037: enters the atomic prepare region (EELS `interpreter.py`'s depth-0
    /// `try` around `set_delegation` + `prepare_dispatch`, `interpreter.py:353-375`).
    /// Must be called in `prepare_execution`, after the sender nonce bump and fee
    /// deduction (those survive a region rollback) but before the type-4 auth
    /// handling (the first region charge). Captures the pre-region state-gas
    /// baseline and the `call_frame_backup` key-space so `fail_prepare_region` can
    /// later undo exactly the region's writes.
    pub fn enter_prepare_region(&mut self) {
        self.prep_baseline_state_gas = self.current_call_frame.state_gas_used_at_entry;
        self.prep_baseline_reservoir = self.state_gas_reservoir;
        self.prep_baseline_state_gas_spill = self.state_gas_spill;
        let bal_checkpoint = self.db.bal_recorder.as_ref().map(|r| r.checkpoint());
        self.prep_region_backup_marker = self.state_journal.checkpoint(bal_checkpoint);
    }

    /// EIP-8037: rolls back the atomic prepare region on an internal OOG from any of
    /// its charges (7702 auth, CREATE/value `NEW_ACCOUNT`, recipient delegation-resolve).
    /// Restores every `state_journal` entry added since `enter_prepare_region`
    /// (leaving the earlier sender nonce-bump / fee-deduction entries untouched),
    /// refills the frame's state gas back to the pre-region baseline, and sets
    /// `pending_prep_oog` so `run_execution` turns this into a full-gas revert
    /// instead of a tx-level rejection `Err` (which would wrongly invalidate the
    /// block). Mirrors EELS `restore_tx_state(prep_snapshot)` + `refill_frame_state_gas`
    /// (`interpreter.py:366-374`).
    pub fn fail_prepare_region(&mut self) {
        let marker = std::mem::take(&mut self.prep_region_backup_marker);
        let _ = self.state_journal.rollback(marker, self.db);

        // Rewind the state-gas machinery to the pre-region snapshot. The
        // `set_delegation` auth lock-in re-seeds `state_gas_used_at_entry` and zeroes
        // the frame spill, so `refill_frame_state_gas` (which derives the reservoir
        // credit from the frame spill) would leave the reservoir over-credited by the
        // locked-in auth state gas. Restore `state_gas_used`, the reservoir, and the
        // cumulative spill to the values captured by `enter_prepare_region`, and clear
        // the frame spill — this fully reverts the region's state charges (auth +
        // prepare-dispatch) regardless of the lock-in. Mirrors EELS
        // `restore_tx_state(prep_snapshot)` + `message.state_gas_reservoir = prep_reservoir`
        // (`interpreter.py:365-369`). `gas_remaining` is left as-is: the failing charge
        // already drove it negative, so `run_execution` burns all gas (EELS
        // `evm.regular_gas_used += evm.gas_left; evm.gas_left = 0`).
        self.state_gas_used = self.prep_baseline_state_gas;
        self.state_gas_reservoir = self.prep_baseline_reservoir;
        self.state_gas_spill = self.prep_baseline_state_gas_spill;
        self.current_call_frame.frame_state_gas_spilled = 0;
        self.pending_prep_oog = true;
    }

    /// Executes a whole external transaction. Performing validations at the beginning.
    pub fn execute(&mut self) -> Result<ExecutionReport, VMError> {
        // Detect frame transaction and branch to specialized execution
        if self.tx.tx_type() == TxType::Frame {
            return self.execute_frame_tx();
        }

        // Capture pre-prepare state and arm a tx-scoped rollback guard across `prepare_execution`,
        // execution, and `finalize_execution` so any invalid-tx error, propagating abort
        // (`Cancelled`, `InternalError`), finalization error, or panic unwind restores DB,
        // tx-level BAL (`tx_restore`), substate (incl. prepare-time warmth/refunds/logs and CREATE
        // logs), root frame state gas, VM state gas, and tracer cleanly.
        struct ExecuteAbortRollbackGuard<'a, 'b> {
            vm: &'a mut VM<'b>,
            tx_start_checkpoint: Option<StateJournalCheckpoint>,
            tx_bal_checkpoint: Option<TxCheckpoint>,
            substate_backups_before: usize,
            saved_tracer_checkpoint: CallTracerCheckpoint,
            saved_opcode_tracer_checkpoint: OpcodeTracerCheckpoint,
            state_gas_used_at_tx_entry: i64,
            state_gas_reservoir_at_tx_entry: u64,
            state_gas_reservoir_initial_at_tx_entry: u64,
            state_gas_spill_at_tx_entry: u64,
            intrinsic_state_gas_at_tx_entry: u64,
            value_new_account_charged_at_tx_entry: bool,
            saved_prep_baseline_state_gas: i64,
            saved_prep_baseline_reservoir: u64,
            saved_prep_baseline_state_gas_spill: u64,
            root_frame_pc: usize,
            root_frame_gas_remaining: i64,
            root_frame_code_address: Address,
            /// `Some(None)` = originally empty canonical default code; `Some(Some(code))` =
            /// saved non-empty code; `None` = already restored (idempotent if `Drop` retries).
            root_frame_bytecode: Option<Option<Code>>,
            root_frame_stack: Option<Vec<U256>>,
            root_frame_memory: Option<Vec<u8>>,
            root_frame_sub_return_data: Vec<u8>,
            root_frame_sub_return_data_ptr: usize,
            root_frame_sub_return_data_len: usize,
            saved_root_journal_checkpoint: Option<StateJournalCheckpoint>,
            saved_prep_region_backup_marker: Option<StateJournalCheckpoint>,
            root_frame_state_gas_spilled: u64,
            root_frame_state_gas_used_at_entry: i64,
            saved_pending_prep_oog: bool,
            completed: bool,
        }
        impl ExecuteAbortRollbackGuard<'_, '_> {
            fn rollback_inner(&mut self) -> Result<(), VMError> {
                while self.vm.substate.backup_depth() > self.substate_backups_before {
                    self.vm.revert_substate_backup();
                }
                let mut rollback_res = if let Some(cp) = self.tx_start_checkpoint.take() {
                    self.vm.state_journal.rollback(cp, self.vm.db)
                } else {
                    Ok(())
                };
                if let Some(bal_cp) = self.tx_bal_checkpoint.take()
                    && let Some(recorder) = self.vm.db.bal_recorder.as_mut()
                {
                    recorder.tx_restore(bal_cp);
                }
                // Restore the root call frame to its exact tx-entry state (including pre-existing
                // journal boundaries, resolved code, stack, memory, and return data).
                if !self.vm.call_frames.is_empty() {
                    let mut frames = mem::take(&mut self.vm.call_frames).into_iter();
                    if let Some(root_frame) = frames.next() {
                        let mut active = mem::replace(&mut self.vm.current_call_frame, root_frame);
                        active.stack.clear();
                        self.vm.stack_pool.push(active.stack);
                    }
                    for mut frame in frames {
                        frame.stack.clear();
                        self.vm.stack_pool.push(frame.stack);
                    }
                }
                if let Some(cp) = self.saved_root_journal_checkpoint.take() {
                    self.vm.current_call_frame.journal_checkpoint = cp;
                }
                if let Some(cp) = self.saved_prep_region_backup_marker.take() {
                    self.vm.prep_region_backup_marker = cp;
                }
                self.vm.current_call_frame.pc = self.root_frame_pc;
                self.vm.current_call_frame.gas_remaining = self.root_frame_gas_remaining;
                self.vm.current_call_frame.code_address = self.root_frame_code_address;
                if let Some(saved_code) = self.root_frame_bytecode.take() {
                    self.vm.current_call_frame.bytecode = saved_code.unwrap_or_default();
                }
                self.vm.current_call_frame.stack.clear();
                if let Some(saved_stack) = self.root_frame_stack.take() {
                    for word in saved_stack.into_iter().rev() {
                        let _ = self.vm.current_call_frame.stack.push(word);
                    }
                }
                self.vm.current_call_frame.memory.reset_for_reuse();
                if let Some(saved_mem) = self.root_frame_memory.take()
                    && let Err(err) = self.vm.current_call_frame.memory.store_data(0, &saved_mem)
                    && rollback_res.is_ok()
                {
                    rollback_res = Err(err);
                }
                self.vm.current_call_frame.frame_state_gas_spilled =
                    self.root_frame_state_gas_spilled;
                self.vm.current_call_frame.state_gas_used_at_entry =
                    self.root_frame_state_gas_used_at_entry;
                self.vm.state_gas_used = self.state_gas_used_at_tx_entry;
                self.vm.state_gas_reservoir = self.state_gas_reservoir_at_tx_entry;
                self.vm.state_gas_reservoir_initial = self.state_gas_reservoir_initial_at_tx_entry;
                self.vm.state_gas_spill = self.state_gas_spill_at_tx_entry;
                self.vm.intrinsic_state_gas = self.intrinsic_state_gas_at_tx_entry;
                self.vm.value_new_account_charged = self.value_new_account_charged_at_tx_entry;
                self.vm.prep_baseline_state_gas = self.saved_prep_baseline_state_gas;
                self.vm.prep_baseline_reservoir = self.saved_prep_baseline_reservoir;
                self.vm.prep_baseline_state_gas_spill = self.saved_prep_baseline_state_gas_spill;
                self.vm.pending_prep_oog = self.saved_pending_prep_oog;
                self.vm.tracer.rollback(self.saved_tracer_checkpoint);
                self.vm
                    .opcode_tracer
                    .rollback(self.saved_opcode_tracer_checkpoint.clone());
                if (
                    self.vm
                        .current_call_frame
                        .sub_return_data
                        .as_slice()
                        .as_ptr()
                        .addr(),
                    self.vm.current_call_frame.sub_return_data.len(),
                ) != (
                    self.root_frame_sub_return_data_ptr,
                    self.root_frame_sub_return_data_len,
                ) || self.vm.current_call_frame.sub_return_data.as_slice()
                    != self.root_frame_sub_return_data.as_slice()
                {
                    let saved = mem::take(&mut self.root_frame_sub_return_data);
                    self.vm.current_call_frame.sub_return_data = if saved.len() <= 64 {
                        ReturnData::from_slice(&saved)
                    } else {
                        ReturnData::from_bytes(Bytes::from(saved))
                    };
                }
                rollback_res
            }
        }
        impl Drop for ExecuteAbortRollbackGuard<'_, '_> {
            fn drop(&mut self) {
                if !self.completed {
                    let _ = self.rollback_inner();
                }
            }
        }

        let root_frame_memory = if self.current_call_frame.memory.is_empty() {
            None
        } else {
            let mem_len = self.current_call_frame.memory.len();
            Some(
                self.current_call_frame
                    .memory
                    .load_range(0, mem_len)?
                    .to_vec(),
            )
        };
        let tx_start_checkpoint = self.state_journal.checkpoint(None);
        let tx_bal_checkpoint = self.db.bal_recorder.as_ref().map(|r| r.tx_checkpoint());
        let substate_backups_before = self.substate.backup_depth();
        let saved_tracer_checkpoint = self.tracer.checkpoint();
        let saved_opcode_tracer_checkpoint = self.opcode_tracer.checkpoint();
        let state_gas_used_at_tx_entry = self.state_gas_used;
        let state_gas_reservoir_at_tx_entry = self.state_gas_reservoir;
        let state_gas_reservoir_initial_at_tx_entry = self.state_gas_reservoir_initial;
        let state_gas_spill_at_tx_entry = self.state_gas_spill;
        let intrinsic_state_gas_at_tx_entry = self.intrinsic_state_gas;
        let value_new_account_charged_at_tx_entry = self.value_new_account_charged;
        let saved_prep_baseline_state_gas = self.prep_baseline_state_gas;
        let saved_prep_baseline_reservoir = self.prep_baseline_reservoir;
        let saved_prep_baseline_state_gas_spill = self.prep_baseline_state_gas_spill;
        let root_frame_pc = self.current_call_frame.pc;
        let root_frame_gas_remaining = self.current_call_frame.gas_remaining;
        let root_frame_code_address = self.current_call_frame.code_address;
        let root_frame_bytecode = Some(
            if self.current_call_frame.bytecode.is_empty()
                && self.current_call_frame.bytecode.hash
                    == *ethrex_common::constants::EMPTY_KECCAK_HASH
            {
                None
            } else {
                Some(self.current_call_frame.bytecode.clone())
            },
        );
        let root_frame_stack = if self.current_call_frame.stack.is_empty() {
            None
        } else {
            Some(self.current_call_frame.stack.as_slice().to_vec())
        };
        let root_frame_sub_return_data_ptr = self
            .current_call_frame
            .sub_return_data
            .as_slice()
            .as_ptr()
            .addr();
        let root_frame_sub_return_data_len = self.current_call_frame.sub_return_data.len();
        let root_frame_sub_return_data = if self.current_call_frame.sub_return_data.is_empty() {
            Vec::new()
        } else {
            self.current_call_frame.sub_return_data.as_slice().to_vec()
        };
        let saved_root_journal_checkpoint = self.current_call_frame.journal_checkpoint;
        let saved_prep_region_backup_marker = self.prep_region_backup_marker;
        let root_frame_state_gas_spilled = self.current_call_frame.frame_state_gas_spilled;
        let root_frame_state_gas_used_at_entry = self.current_call_frame.state_gas_used_at_entry;
        let saved_pending_prep_oog = self.pending_prep_oog;
        // Push a tx-scoped substate backup before `prepare_execution` so preparation-time warmth,
        // refunds, and transfer logs (as well as CREATE substate) are rolled back if the
        // transaction aborts or panics. `take_logs()` splits off only logs emitted past this
        // checkpoint's `logs_len`, preserving any pre-existing outer-checkpoint logs.
        self.substate.push_backup();

        let mut exec_guard = ExecuteAbortRollbackGuard {
            vm: self,
            tx_start_checkpoint: Some(tx_start_checkpoint),
            tx_bal_checkpoint,
            substate_backups_before,
            saved_tracer_checkpoint,
            saved_opcode_tracer_checkpoint,
            state_gas_used_at_tx_entry,
            state_gas_reservoir_at_tx_entry,
            state_gas_reservoir_initial_at_tx_entry,
            state_gas_spill_at_tx_entry,
            intrinsic_state_gas_at_tx_entry,
            value_new_account_charged_at_tx_entry,
            saved_prep_baseline_state_gas,
            saved_prep_baseline_reservoir,
            saved_prep_baseline_state_gas_spill,
            root_frame_pc,
            root_frame_gas_remaining,
            root_frame_code_address,
            root_frame_bytecode,
            root_frame_stack,
            root_frame_memory,
            root_frame_sub_return_data,
            root_frame_sub_return_data_ptr,
            root_frame_sub_return_data_len,
            saved_root_journal_checkpoint: Some(saved_root_journal_checkpoint),
            saved_prep_region_backup_marker: Some(saved_prep_region_backup_marker),
            root_frame_state_gas_spilled,
            root_frame_state_gas_used_at_entry,
            saved_pending_prep_oog,
            completed: false,
        };

        let tx_result: Result<ExecutionReport, VMError> = (|| {
            exec_guard.vm.prepare_execution()?;

            // Empty bytecode would only execute STOP; skip the dispatch loop.
            // The post-prepare BAL checkpoint below is intentionally skipped: a codeless transfer
            // cannot fail past this point and has no inner calls, so there's nothing to roll back
            // on EVM revert (while `exec_guard` still covers any `finalize_execution` failure).
            if exec_guard.vm.is_simple_transfer_fast_path() {
                exec_guard.vm.current_call_frame.journal_checkpoint =
                    exec_guard.vm.state_journal.checkpoint(None);
                // EIP-8037: no `refill_frame_state_gas` needed here — a codeless transfer always
                // succeeds, runs no opcodes, and charges no execution state gas, so the frame's
                // `frame_state_gas_spilled` is 0 and `state_gas_used` equals its entry baseline.
                #[expect(clippy::as_conversions, reason = "gas_remaining is non-negative here")]
                let gas_used = exec_guard
                    .vm
                    .current_call_frame
                    .gas_limit
                    .checked_sub(exec_guard.vm.current_call_frame.gas_remaining as u64)
                    .ok_or(InternalError::Underflow)?;
                let context_result = ContextResult {
                    result: TxResult::Success,
                    gas_used,
                    gas_spent: gas_used,
                    output: ReturnData::default(),
                };
                return exec_guard.vm.finalize_execution(context_result);
            }

            // Keep `prepare_execution` entries below this post-prepare checkpoint on `state_journal`
            // instead of clearing them:
            // - A normal EVM revert rolls back ONLY to this post-prepare checkpoint (keeping sender
            //   nonce and upfront fee payment written in stone while reverting execution + BAL writes).
            // - An aborted transaction (`Cancelled`, `InternalError`, finalization failure, or panic
            //   unwind) rolls back ALL the way to `tx_start_checkpoint` + `tx_bal_checkpoint`.
            exec_guard.vm.current_call_frame.journal_checkpoint =
                exec_guard.vm.state_journal.checkpoint(
                    exec_guard
                        .vm
                        .db
                        .bal_recorder
                        .as_ref()
                        .map(|r| r.checkpoint()),
                );

            // EIP-8037: skip the CREATE nonce bump / endowment / collision check when the
            // atomic prepare region OOG'd (`pending_prep_oog`). EELS raises in
            // `prepare_dispatch` before `process_create_message` runs, so the contract is
            // never created — `run_execution` below emits the full-gas revert. Bumping the
            // nonce here would leave a phantom nonce=1 the region rollback can't reach.
            if !exec_guard.vm.pending_prep_oog && exec_guard.vm.is_create()? {
                // Create contract, reverting the Tx if address is already occupied.
                if let Some(context_result) = exec_guard.vm.handle_create_transaction()? {
                    return exec_guard.vm.finalize_execution(context_result);
                }
            }

            let tx_scoped_backup_depth = exec_guard.vm.substate.backup_depth();
            exec_guard.vm.substate.push_backup();
            let context_result = exec_guard.vm.run_execution()?;
            // Normal bytecode execution settles the execution-scoped substate backup in
            // `handle_state_backup`, whereas a top-level precompile call returns early from
            // `run_execution`. Settle the execution-scoped backup here (leaving only the outer
            // tx-scoped backup with `logs_len == 0`) before `finalize_execution` drains `substate.logs`.
            while exec_guard.vm.substate.backup_depth() > tx_scoped_backup_depth {
                if context_result.is_success() {
                    exec_guard.vm.substate.commit_backup();
                } else {
                    exec_guard.vm.revert_substate_backup();
                }
            }

            exec_guard.vm.finalize_execution(context_result)
        })();

        match tx_result {
            Ok(report) => {
                while exec_guard.vm.substate.backup_depth() > substate_backups_before {
                    exec_guard.vm.substate.commit_backup();
                }
                exec_guard.completed = true;
                Ok(report)
            }
            Err(err) => {
                // Propagate any rollback failure on ordinary `Err` returns rather than silently
                // leaving partial transaction state behind.
                let rollback_res = exec_guard.rollback_inner();
                exec_guard.completed = true;
                rollback_res?;
                Err(err)
            }
        }
    }

    /// Executes a freshly constructed, single-use transaction VM (used by block execution pools
    /// where the caller immediately reclaims or drops `self` after this call returns, and never
    /// inspects `vm.substate` or `vm.current_call_frame` afterwards).
    ///
    /// Compared to [`VM::execute`]:
    /// - Uses a compact DB/BAL-only abort guard instead of snapshotting root-frame stack,
    ///   memory, bytecode, sub_return_data, and tracer state that the caller discards on error.
    /// - For standard L1 non-traced, non-validating, non-frame transactions with no `BackupHook`
    ///   and no pre-existing substate checkpoints, omits the outer tx-scoped and root-frame
    ///   `substate.push_backup()` checkpoints so `substate.checkpoints.is_empty()` remains `true`
    ///   throughout `prepare_execution` and the entire root call frame — eliminating per-SLOAD,
    ///   per-SSTORE, per-CALL, and per-TSTORE `SubstateJournalEntry` writes in the root frame
    ///   while preserving exact nested-call substate rollback and exact `refunded_gas` /
    ///   `selfdestruct_set` / `logs` semantics on top-level revert.
    pub fn execute_fresh(&mut self) -> Result<ExecutionReport, VMError> {
        if self.tx.tx_type() == TxType::Frame
            || !matches!(self.vm_type, VMType::L1)
            || !matches!(self.hooks, VmHooks::L1)
            || self.preserve_top_level_backup
            || self.tracer.active
            || self.opcode_tracer.active
            || self.validation_observer.active
            || self.substate.backup_depth() != 0
        {
            return self.execute();
        }

        struct FreshExecAbortGuard<'a, 'b> {
            vm: &'a mut VM<'b>,
            tx_start_checkpoint: Option<StateJournalCheckpoint>,
            tx_bal_checkpoint: Option<TxCheckpoint>,
            completed: bool,
        }
        impl FreshExecAbortGuard<'_, '_> {
            #[cold]
            #[inline(never)]
            fn rollback_inner(&mut self) -> Result<(), VMError> {
                self.vm.root_revert_refunded_gas = None;
                let rollback_res = if let Some(cp) = self.tx_start_checkpoint.take() {
                    self.vm.state_journal.rollback(cp, self.vm.db)
                } else {
                    Ok(())
                };
                if let Some(bal_cp) = self.tx_bal_checkpoint.take()
                    && let Some(recorder) = self.vm.db.bal_recorder.as_mut()
                {
                    recorder.tx_restore(bal_cp);
                }
                rollback_res
            }
        }
        impl Drop for FreshExecAbortGuard<'_, '_> {
            fn drop(&mut self) {
                if !self.completed {
                    let _ = self.rollback_inner();
                }
            }
        }

        let tx_start_checkpoint = self.state_journal.checkpoint(None);
        let tx_bal_checkpoint = self.db.bal_recorder.as_ref().map(|r| r.tx_checkpoint());
        let mut exec_guard = FreshExecAbortGuard {
            vm: self,
            tx_start_checkpoint: Some(tx_start_checkpoint),
            tx_bal_checkpoint,
            completed: false,
        };

        let tx_result: Result<ExecutionReport, VMError> = (|| {
            exec_guard.vm.prepare_execution()?;

            if exec_guard.vm.is_simple_transfer_fast_path() {
                // `execute_fresh` guarantees `VmHooks::L1` (no `BackupHook`), and a codeless
                // transfer cannot revert past `prepare_execution`, so `current_call_frame.journal_checkpoint`
                // is never read (abort rollbacks use `tx_start_checkpoint`).
                #[expect(clippy::as_conversions, reason = "gas_remaining is non-negative here")]
                let gas_used = exec_guard
                    .vm
                    .current_call_frame
                    .gas_limit
                    .checked_sub(exec_guard.vm.current_call_frame.gas_remaining as u64)
                    .ok_or(InternalError::Underflow)?;
                let context_result = ContextResult {
                    result: TxResult::Success,
                    gas_used,
                    gas_spent: gas_used,
                    output: ReturnData::default(),
                };
                return exec_guard.vm.finalize_execution(context_result);
            }

            exec_guard.vm.current_call_frame.journal_checkpoint =
                exec_guard.vm.state_journal.checkpoint(
                    exec_guard
                        .vm
                        .db
                        .bal_recorder
                        .as_ref()
                        .map(|r| r.checkpoint()),
                );

            if !exec_guard.vm.pending_prep_oog
                && exec_guard.vm.is_create()?
                && let Some(context_result) = exec_guard.vm.handle_create_transaction()?
            {
                return exec_guard.vm.finalize_execution(context_result);
            }

            // Capture any pre-execution gas refund (e.g. EIP-7702 existing-authority refund)
            // so a root-frame revert restores it cleanly without needing a root-level substate
            // checkpoint that would force journaling every root-frame SLOAD/SSTORE/CALL.
            exec_guard.vm.root_revert_refunded_gas = Some(exec_guard.vm.substate.refunded_gas);
            let context_result = exec_guard.vm.run_execution()?;
            exec_guard.vm.root_revert_refunded_gas = None;

            exec_guard.vm.finalize_execution(context_result)
        })();

        match tx_result {
            Ok(report) => {
                exec_guard.completed = true;
                Ok(report)
            }
            Err(err) => {
                let rollback_res = exec_guard.rollback_inner();
                exec_guard.completed = true;
                rollback_res?;
                Err(err)
            }
        }
    }

    /// Execute a frame transaction (EIP-8141).
    /// This bypasses the normal prepare/finalize hooks and orchestrates per-frame execution.
    fn execute_frame_tx(&mut self) -> Result<ExecutionReport, VMError> {
        // EIP-8141 fork gating: reject frame transactions observed in a block or
        // submitted to any non-mempool entry point before Hegota activates.
        if self.env.config.fork < Fork::Hegota {
            return Err(VMError::from(
                crate::errors::TxValidationError::FrameTxPreFork,
            ));
        }

        let frame_tx = match &self.tx {
            Transaction::FrameTransaction(ft) => ft.clone(),
            _ => unreachable!(),
        };

        // Simplified validation (skip balance deduction, nonce increment, value transfer, EOA check)
        // Keep: gas limit checks, fee validation, nonce mismatch check.
        // The EOA-check skip is required by EIP-8141 §Transaction origination:
        // EIP-3607 must not apply to frame transactions, so the sender may have
        // contract code (SENDER frames legitimately originate from contract
        // accounts).
        let sender = frame_tx.sender;

        // Validate static constraints (frame count, reserved modes, atomic batch flags)
        if let Err(_e) = frame_tx.validate_static_constraints() {
            return Err(VMError::from(
                crate::errors::TxValidationError::InvalidFrameTransaction,
            ));
        }

        // Check nonce matches
        let sender_info = self.db.get_account(sender)?.info.clone();
        if sender_info.nonce != frame_tx.nonce {
            return Err(VMError::from(
                crate::errors::TxValidationError::NonceMismatch {
                    expected: sender_info.nonce,
                    actual: frame_tx.nonce,
                },
            ));
        }

        // Check priority fee <= max fee
        if frame_tx.max_priority_fee_per_gas > frame_tx.max_fee_per_gas {
            return Err(VMError::from(
                crate::errors::TxValidationError::PriorityGreaterThanMaxFeePerGas {
                    priority_fee: U256::from(frame_tx.max_priority_fee_per_gas),
                    max_fee_per_gas: U256::from(frame_tx.max_fee_per_gas),
                },
            ));
        }

        // Check max_fee >= base_fee
        if U256::from(frame_tx.max_fee_per_gas) < self.env.base_fee_per_gas {
            return Err(VMError::from(
                crate::errors::TxValidationError::InsufficientMaxFeePerGas,
            ));
        }

        // EIP-4844 INSUFFICIENT_MAX_FEE_PER_BLOB_GAS: a blob-carrying tx whose
        // max_fee_per_blob_gas is below the block's base blob fee is invalid. The
        // frame path is self-contained and never runs the default hook's
        // validate_max_fee_per_blob_gas, so it is enforced here. APPROVE charges
        // the blob fee at the base rate unconditionally, so without this a frame tx
        // below the base blob fee would execute and silently overpay rather than be
        // rejected — a divergence from a conformant client that rejects it.
        if !frame_tx.blob_versioned_hashes.is_empty() {
            validate_max_fee_per_blob_gas_fields(
                self.env.base_blob_fee_per_gas,
                frame_tx.max_fee_per_blob_gas,
            )?;
        }

        // EIP-8141: every outer signature must validate before installing `FrameTxContext` or
        // executing any frame; otherwise the whole transaction is invalid.
        let sig_hash = frame_tx.compute_sig_hash();
        if !validate_frame_signatures(
            &frame_tx.signatures,
            sig_hash,
            frame_tx.sender,
            self.env.config.fork,
            self.crypto,
        ) {
            return Err(VMError::from(
                crate::errors::TxValidationError::InvalidFrameTransaction,
            ));
        }

        // Initialize FrameTxContext
        let max_gas = frame_tx.max_gas();
        self.frame_tx_context = Some(FrameTxContext {
            frame_results: Vec::new(),
            current_frame_index: 0,
            sig_hash,
            tx: frame_tx.clone(),
            approve_called_in_current_frame: false,
            max_gas,
            // Past 256 bits, the highest fee stands in: the cost of any blob at it overflows, and
            // that of none is 0.
            blob_base_fee: self.env.base_blob_fee_per_gas.unwrap_or(U256::MAX),
        });

        // Tx-level rollback accumulator: if the tx is later declared invalid
        // after frames committed, restore `db.current_accounts_state` so the
        // payload builder (which reuses the shared db across txs) sees no
        // residue — same Err contract as non-frame `execute()`. The per-frame
        // backup is cleared between independent frames (and at batch entry), so
        // each frame's original values are absorbed here (first-seen-wins)
        // before that clear destroys them. Substate is per-VM and discarded on
        // Err, so it needs no snapshot.
        struct FrameTxRollbackGuard<'a, 'b> {
            vm: &'a mut VM<'b>,
            tx_level_checkpoint: Option<crate::call_frame::StateJournalCheckpoint>,
            tx_bal_checkpoint: Option<TxCheckpoint>,
            saved_outer_journal_checkpoint: Option<crate::call_frame::StateJournalCheckpoint>,
            saved_origin: Address,
            substate_backups_before: usize,
            saved_tracer_checkpoint: CallTracerCheckpoint,
            saved_opcode_tracer_checkpoint: OpcodeTracerCheckpoint,
            state_gas_used_at_tx_entry: i64,
            state_gas_reservoir_at_tx_entry: u64,
            state_gas_spill_at_tx_entry: u64,
            committed: bool,
        }
        impl FrameTxRollbackGuard<'_, '_> {
            fn rollback_inner(&mut self) -> Result<(), VMError> {
                while self.vm.substate.backup_depth() > self.substate_backups_before {
                    self.vm.revert_substate_backup();
                }
                self.vm.state_gas_used = self.state_gas_used_at_tx_entry;
                self.vm.state_gas_reservoir = self.state_gas_reservoir_at_tx_entry;
                self.vm.state_gas_spill = self.state_gas_spill_at_tx_entry;
                self.vm.env.origin = self.saved_origin;
                self.vm.frame_tx_context = None;
                let rollback_res = if let Some(mut cp) = self.tx_level_checkpoint.take() {
                    // Use `tx_restore` below rather than call-level `restore` so a rejected or
                    // aborted frame tx leaves no touched addresses or storage reads in BAL.
                    cp.has_bal_checkpoint = false;
                    self.vm.state_journal.rollback(cp, self.vm.db)
                } else {
                    Ok(())
                };
                if let Some(bal_cp) = self.tx_bal_checkpoint.take()
                    && let Some(recorder) = self.vm.db.bal_recorder.as_mut()
                {
                    recorder.tx_restore(bal_cp);
                }
                if let Some(outer_cp) = self.saved_outer_journal_checkpoint.take() {
                    self.vm.current_call_frame.journal_checkpoint = outer_cp;
                }
                // Roll back tracers AFTER DB and BAL restoration so a panicking custom `Bytes`
                // destructor inside live tracer output can never prevent DB/BAL rollback.
                self.vm.tracer.rollback(self.saved_tracer_checkpoint);
                self.vm
                    .opcode_tracer
                    .rollback(self.saved_opcode_tracer_checkpoint.clone());
                rollback_res
            }
        }
        impl Drop for FrameTxRollbackGuard<'_, '_> {
            fn drop(&mut self) {
                if !self.committed {
                    let _ = self.rollback_inner();
                }
            }
        }

        let tx_level_checkpoint = self
            .state_journal
            .checkpoint(self.db.bal_recorder.as_ref().map(|r| r.checkpoint()));
        let tx_bal_checkpoint = self.db.bal_recorder.as_ref().map(|r| r.tx_checkpoint());
        let saved_outer_journal_checkpoint = core::mem::replace(
            &mut self.current_call_frame.journal_checkpoint,
            self.state_journal.checkpoint(None),
        );
        let saved_origin = self.env.origin;
        let substate_backups_before = self.substate.backup_depth();
        let saved_tracer_checkpoint = self.tracer.checkpoint();
        let saved_opcode_tracer_checkpoint = self.opcode_tracer.checkpoint();
        let state_gas_used_at_tx_entry = self.state_gas_used;
        let state_gas_reservoir_at_tx_entry = self.state_gas_reservoir;
        let state_gas_spill_at_tx_entry = self.state_gas_spill;
        // Push a transaction-scoped substate backup so even after earlier frames or atomic
        // batches commit, a later error or panic unwind still rolls back ALL substate mutations
        // (logs, refunds, warm accesses, selfdestructs) to tx entry.
        self.substate.push_backup();

        let mut tx_guard = FrameTxRollbackGuard {
            vm: self,
            tx_level_checkpoint: Some(tx_level_checkpoint),
            tx_bal_checkpoint,
            saved_outer_journal_checkpoint: Some(saved_outer_journal_checkpoint),
            saved_origin,
            substate_backups_before,
            saved_tracer_checkpoint,
            saved_opcode_tracer_checkpoint,
            state_gas_used_at_tx_entry,
            state_gas_reservoir_at_tx_entry,
            state_gas_spill_at_tx_entry,
            committed: false,
        };

        let tx_result = tx_guard.vm.execute_frame_tx_body(&frame_tx);

        match tx_result {
            Ok(report) => {
                // Frame txs short-circuit the hook/finalize path, so the BackupHook never
                // runs and `db.tx_backup` stays None on the success path. Populate it on
                // success so a block builder rejecting the tx post-execution (`undo_last_tx`)
                // can roll back every committed frame's originals. Defer dropping any prior
                // `db.tx_backup` until after committing (`CallFrameBackup` holds only plain
                // maps/primitives with no custom `Drop`).
                let prev_backup = if tx_guard.vm.preserve_top_level_backup {
                    let bal_cp = tx_guard
                        .tx_level_checkpoint
                        .as_ref()
                        .and_then(|cp| tx_guard.vm.state_journal.bal_checkpoint(cp).cloned());
                    let new_backup = tx_guard.vm.state_journal.to_call_frame_backup(bal_cp);
                    tx_guard.vm.db.tx_backup.replace(new_backup)
                } else {
                    None
                };
                while tx_guard.vm.substate.backup_depth() > substate_backups_before {
                    tx_guard.vm.substate.commit_backup();
                }
                tx_guard.committed = true;
                drop(prev_backup);
                Ok(report)
            }
            Err(e) => {
                tx_guard.committed = true;
                tx_guard.rollback_inner()?;
                Err(e)
            }
        }
    }

    fn execute_frame_tx_body(
        &mut self,
        frame_tx: &ethrex_common::types::FrameTransaction,
    ) -> Result<ExecutionReport, VMError> {
        use crate::errors::TxResult;
        let sender = frame_tx.sender;
        // ENTRY_POINT address used as caller for DEFAULT/VERIFY frames
        let entry_point = ethrex_common::types::frame_tx_entry_point();

        let mut all_logs: Vec<Log> = Vec::new();
        let sum_frame_gas_limits: u64 = frame_tx
            .frames
            .iter()
            .map(|f| f.gas_limit)
            .fold(0u64, |acc, g| acc.saturating_add(g));
        // The non-frame part of `standard_gas_limit`, not of `max_gas`: when the
        // calldata floor dominates, the extra reservation is not intrinsic gas and
        // is applied once at settlement instead.
        let intrinsic_gas = frame_tx
            .mandatory_gas()
            .saturating_add(frame_tx.data_cost());
        let mut total_gas_used: u64 = intrinsic_gas;
        let mut tx_invalid = false;

        // Atomic batching state: track whether we're inside a batch and
        // which frames belong to it so we can revert them all on failure.
        let mut in_atomic_batch = false;
        let mut batch_start_idx: usize = 0;
        let mut batch_logs_start: usize = 0;
        let mut batch_bal_checkpoint: Option<BlockAccessListCheckpoint> = None;
        let mut batch_tracer_checkpoint: Option<CallTracerCheckpoint> = None;
        // EIP-8037: snapshot the shared `state_gas_used` at batch entry so a batch
        // revert (which unrolls every in-batch frame's state) also drops the state
        // gas those frames accumulated.
        let mut state_gas_used_at_batch_entry: i64 = 0;
        let mut skip_until_batch_end: Option<usize> = None; // skip remaining frames in a failed batch

        // Execute frames sequentially
        for (frame_idx, frame) in frame_tx.frames.iter().enumerate() {
            // If we're skipping frames due to an atomic batch revert, record
            // the frame with status SKIPPED. Per EIP-8141, the
            // gas allotted to skipped frames is refunded at the end of the
            // transaction, so we record `gas_used = 0` and do NOT add the
            // frame's `gas_limit` to `total_gas_used`.
            //
            // Note (EIP-8141): an expiry verifier frame has flags
            // == 0, so it can only be a batch TERMINATOR, never a flagged
            // member. A failed batch therefore skips a trailing expiry frame
            // and its deadline is not checked at execution time. This is
            // benign, not a bypass: `compute_sig_hash` commits to the full
            // frame layout (modes, flags incl. the atomic-batch flag, targets,
            // and the expiry deadline), and the VERIFY signature is recovered
            // over that hash — so no relayer/proposer can wrap a signed tx's
            // expiry frame in a failing batch. Only the sender can build this
            // layout, and doing so merely disarms their own expiry. The normal
            // pattern (a standalone expiry VERIFY frame, not batched) is fully
            // enforced. The skip itself is spec-mandated batch semantics; do
            // not change it unilaterally — that would be a consensus divergence.
            if let Some(end_idx) = skip_until_batch_end {
                if frame_idx <= end_idx {
                    let ctx = self.frame_tx_context.as_mut().ok_or_else(|| {
                        VMError::from(InternalError::Custom(
                            "missing frame tx context".to_string(),
                        ))
                    })?;
                    ctx.current_frame_index = frame_idx;
                    ctx.frame_results.push((
                        ethrex_common::types::FRAME_RECEIPT_STATUS_SKIPPED,
                        0,
                        Vec::new(),
                    ));
                    if frame_idx == end_idx {
                        skip_until_batch_end = None;
                        in_atomic_batch = false;
                    }
                    continue;
                }
                skip_until_batch_end = None;
                in_atomic_batch = false;
            }

            // Clear the outer call-frame backup at the start of each independent
            // frame so that a later frame's failure-path `restore_cache_state()`
            // only reverts that frame's own effects — not APPROVE/state deltas
            // produced by earlier, already-successful frames. Inside an open
            // atomic batch we keep accumulating, since a batch revert needs to
            // undo every in-batch frame's effects together.
            if !in_atomic_batch {
                // Record a fresh checkpoint on the outer frame so a standalone frame's
                // failure only rolls back this frame's own effects while keeping earlier
                // committed frames on `state_journal` for `tx_level_checkpoint`.
                self.current_call_frame.journal_checkpoint = self.state_journal.checkpoint(None);
            }

            // Start a new atomic batch if this frame has the batch flag
            // and we're not already in one.
            if !in_atomic_batch && frame.is_atomic_batch() {
                self.substate.push_backup(); // batch-level snapshot
                // EIP-7928: the batch's state changes must leave the block access
                // list as well when the batch unrolls, or the builder records
                // writes the block does not contain and the block fails its own
                // BAL validation on re-execution.
                batch_bal_checkpoint = self.db.bal_recorder.as_ref().map(|r| r.checkpoint());
                batch_tracer_checkpoint = Some(self.tracer.checkpoint());
                // The outer call-frame backup is already empty here: the
                // `!in_atomic_batch` block above absorbed it into
                // `tx_level_backup` and cleared it on entry to this frame, so
                // the batch starts accumulating a clean, self-contained set of
                // state changes that batch-revert can undo wholesale.
                in_atomic_batch = true;
                batch_start_idx = frame_idx;
                batch_logs_start = all_logs.len();
                state_gas_used_at_batch_entry = self.state_gas_used;
            }

            let ctx = self.frame_tx_context.as_mut().ok_or_else(|| {
                VMError::from(InternalError::Custom(
                    "missing frame tx context".to_string(),
                ))
            })?;
            ctx.current_frame_index = frame_idx;
            ctx.approve_called_in_current_frame = false;

            let target = frame.target.unwrap_or(sender);

            // Determine caller and static mode per frame mode
            let (caller, is_static) = match frame.execution_mode() {
                FrameMode::Default => (entry_point, false),
                FrameMode::Verify => (entry_point, true),
                FrameMode::Sender => {
                    // SENDER mode requires sender_approved
                    if !self.state_journal.frame_approvals().sender_approved {
                        tx_invalid = true;
                        break;
                    }
                    (sender, false)
                }
            };

            // Set env.origin for this frame (ORIGIN opcode reads this)
            self.env.origin = caller;

            // Resolve any EIP-7702 delegation at the resolved target. For a non-delegated
            // target this is equivalent to `db.get_account_code(target)`; for a delegated
            // target it follows the 0xef0100 || addr indicator and returns the delegatee's
            // bytecode plus the resolved code_address. EIP-8141 §Execution step 1 requires
            // delegated targets to execute the delegatee's code while keeping ADDRESS/storage
            // tied to the delegator — which is why `to` below stays `target` but the
            // CallFrame receives the resolved `code_address`. Mirrors the pattern used at
            // top-level tx entry in default_hook::set_bytecode_and_code_address.
            //
            // access_cost is intentionally discarded: this frame entry is analogous to a
            // top-level tx entry (a call from 0xaa / tx.sender, not a CALL opcode), and
            // default_hook.rs drops the same cost there. EIP-8141 §Execution is silent on
            // billing the 7702 access cost for `resolved_target`, so we keep frame-entry
            // behavior consistent with tx-entry behavior.
            let (is_delegation_7702, _access_cost, code_address, bytecode) =
                crate::utils::eip7702_get_code(
                    self.db,
                    &mut self.substate,
                    target,
                    self.env.config.fork,
                )?;

            // Mirror default_hook::set_bytecode_and_code_address: when delegation was
            // followed, record the delegatee (code_address) as touched in BAL so EIP-7928
            // reconstructors see the cross-address read.
            if is_delegation_7702 && let Some(recorder) = self.db.bal_recorder.as_mut() {
                recorder.record_touched_address(code_address);
            }

            // Log count of the scope this frame's backup will be committed into.
            // The CallFrame branch below relies on `run_execution` having already
            // committed the frame (merging its logs up into this scope), then
            // slices `[substate_logs_before..]` to recover exactly this frame's
            // logs without re-committing.
            let substate_logs_before = self.substate.logs_len();

            // Push substate backup for per-frame state isolation
            self.substate.push_backup();

            // EIP-8141 top-level value transfer: the outer
            // frame call owns CALLVALUE delivery. We only CHECK affordability
            // here; the actual transfer runs inside whichever branch executes
            // the frame, so it is recorded in the backup that branch restores on
            // failure (fixes the value-leak where a reverting contract-target
            // SENDER frame kept the funds). Static validation guarantees only
            // SENDER frames reach here with a non-zero value.
            let value_transfer_reverted = if !frame.value.is_zero() {
                self.db.observe_balance(sender);
                let sender_balance = self.db.get_account(sender)?.info.balance;
                frame_value_exceeds_balance(sender_balance, frame.value)
            } else {
                false
            };

            // Performs the deferred SENDER-frame value transfer + EIP-7708 log.
            // Invoked in BOTH execution branches so the transfer is recorded in
            // the call_frame_backup that branch's failure path restores.
            macro_rules! do_frame_value_transfer {
                ($vm:expr) => {
                    if !frame.value.is_zero() && !value_transfer_reverted {
                        $vm.transfer(sender, target, frame.value)?;
                        // EIP-7708 / traceTransfers log parity with
                        // default_hook::transfer_value: which logs apply is decided in
                        // `push_eth_transfer_logs`.
                        $vm.add_eth_transfer_logs(sender, target, frame.value);
                    }
                };
            }

            // EIP-8037: capture state-gas accounting before the frame runs so a
            // reverted frame (which commits no state) can be rolled back to
            // contribute zero state gas. The reservoir/spill are captured too:
            // each frame is gas-isolated, so an inline state-gas refund (e.g. an
            // SSTORE 0->N->0 clear, which credits the reservoir) inside one frame
            // must NOT carry over to a later frame's charges — the reservoir is
            // reset to this entry value after the frame completes.
            let state_gas_used_at_frame_entry = self.state_gas_used;
            let state_gas_reservoir_at_frame_entry = self.state_gas_reservoir;
            let state_gas_spill_at_frame_entry = self.state_gas_spill;

            // Capture a per-frame BAL checkpoint alongside the state journal so a reverting
            // standalone frame (or non-propagating `VMError`) discards its BAL writes while
            // keeping reads/touched addresses per EIP-7928.
            let frame_checkpoint = self
                .state_journal
                .checkpoint(self.db.bal_recorder.as_ref().map(|r| r.checkpoint()));
            let (frame_success, frame_gas_used, frame_logs) = if value_transfer_reverted {
                self.revert_substate_backup();
                self.state_journal.rollback(frame_checkpoint, self.db)?;
                (false, frame.gas_limit, Vec::new())
            } else if bytecode.is_empty() && !is_delegation_7702 {
                // Default code runs only when the target has NEITHER code NOR a delegation
                // indicator (EIP-8141 §Execution). After eip7702_get_code,
                // bytecode is the delegatee's code when delegated, so a delegation to an
                // empty delegatee still falls into the CallFrame branch below and returns
                // success without executing anything — NOT into the default-code path.
                // Rollback targets `frame_checkpoint`, so the deferred transfer is undone
                // on a default-code revert without disturbing earlier batch frames.
                do_frame_value_transfer!(self);
                use crate::opcode_handlers::frame_tx::execute_default_code;
                match execute_default_code(self, frame, target) {
                    Ok((success, gas_used, logs)) => {
                        if success {
                            // Capture this frame's substate logs (incl. the
                            // EIP-7708 transfer log added by
                            // do_frame_value_transfer!) BEFORE commit_backup
                            // merges them into the parent — mirrors the
                            // CallFrame branch. execute_default_code returns its
                            // own logs separately, so include both.
                            let mut this_frame_logs = self.substate.current_logs();
                            this_frame_logs.extend(logs);
                            self.substate.commit_backup();
                            (true, gas_used, this_frame_logs)
                        } else {
                            self.revert_substate_backup();
                            self.state_journal.rollback(frame_checkpoint, self.db)?;
                            (false, gas_used, Vec::new())
                        }
                    }
                    Err(e) => {
                        if e.should_propagate() {
                            return Err(e);
                        }
                        self.revert_substate_backup();
                        self.state_journal.rollback(frame_checkpoint, self.db)?;
                        (false, frame.gas_limit, Vec::new())
                    }
                }
            } else {
                // Normal code execution via CallFrame. msg_value carries
                // `frame.value` so the contract sees the correct CALLVALUE
                // (EIP-8141 §Behavior), but `should_transfer_value` stays
                // false because the deferred `do_frame_value_transfer!()` below
                // (invoked after the frame swap) owns the transfer — the inner
                // CALL machinery must not move the funds a second time.
                let mut frame_stack = self.stack_pool.pop().unwrap_or_default();
                frame_stack.clear();
                let mut call_frame = CallFrame::new(
                    caller,                                // msg_sender
                    target,                                // to (delegator; ADDRESS/storage)
                    code_address,                          // code_address (delegatee when 7702)
                    bytecode,                              // bytecode (delegatee's code when 7702)
                    frame.value,                           // msg_value -- CALLVALUE
                    CallData::from_bytes_ref(&frame.data), // calldata
                    is_static,                             // is_static
                    frame.gas_limit,                       // gas_limit
                    0,                                     // depth
                    false, // should_transfer_value (do_frame_value_transfer! handles it)
                    false, // is_create
                    0,     // ret_offset
                    0,     // ret_size
                    frame_stack,
                    Memory::default(), // memory
                );
                call_frame.journal_checkpoint = frame_checkpoint;

                struct InnerFrameRestoreGuard<'a, 'b> {
                    vm: &'a mut VM<'b>,
                    saved_call_frame: Option<CallFrame>,
                    saved_call_frames: Option<Vec<CallFrame>>,
                    saved_tracer_checkpoint: CallTracerCheckpoint,
                    completed: bool,
                }
                impl Drop for InnerFrameRestoreGuard<'_, '_> {
                    fn drop(&mut self) {
                        if let Some(saved_frame) = self.saved_call_frame.take() {
                            let mut finished_frame =
                                mem::replace(&mut self.vm.current_call_frame, saved_frame);
                            finished_frame.stack.clear();
                            self.vm.stack_pool.push(finished_frame.stack);
                        }
                        if let Some(saved_frames) = self.saved_call_frames.take() {
                            self.vm.call_frames = saved_frames;
                        }
                        if !self.completed {
                            self.vm.tracer.rollback(self.saved_tracer_checkpoint);
                        }
                    }
                }

                let saved_call_frame = mem::replace(&mut self.current_call_frame, call_frame);
                let saved_call_frames = mem::take(&mut self.call_frames);
                let saved_tracer_checkpoint = self.tracer.checkpoint();
                let frame_backup_depth = self.substate.backup_depth();
                let frame_outcome: Result<(bool, u64, Vec<Log>), VMError> = {
                    let mut inner_guard = InnerFrameRestoreGuard {
                        vm: self,
                        saved_call_frame: Some(saved_call_frame),
                        saved_call_frames: Some(saved_call_frames),
                        saved_tracer_checkpoint,
                        completed: false,
                    };
                    let outcome = {
                        let vm = &mut *inner_guard.vm;
                        (|| {
                            // current_call_frame is now the INNER frame, so the deferred
                            // transfer records into the inner backup that the revert failure
                            // path (vm.substate.revert_backup + restore_cache_state)
                            // restores — fixing the value-leak on a reverting SENDER frame.
                            do_frame_value_transfer!(vm);

                            let frame_result = vm.run_execution();

                            match frame_result {
                                Ok(ctx_result) => {
                                    let gas_used = ctx_result.gas_used;
                                    let success = ctx_result.is_success();

                                    if success {
                                        // Normal code execution commits this frame's backup inside
                                        // `run_execution::handle_state_backup`, but a precompile
                                        // frame at a code-bearing address returns before
                                        // `handle_state_backup`. Commit if still open so logs merge
                                        // into the parent scope before slicing and the tx-level
                                        // backup stays balanced.
                                        if vm.substate.backup_depth() >= frame_backup_depth {
                                            vm.substate.commit_backup();
                                        }
                                        let mut merged_logs = vm.substate.current_logs();
                                        let this_frame_logs = merged_logs
                                            .split_off(substate_logs_before.min(merged_logs.len()));
                                        Ok((true, gas_used, this_frame_logs))
                                    } else {
                                        // Normal EVM revert already reverted the backup and cache
                                        // inside `handle_state_backup`; handle a reverting precompile
                                        // frame that returned early before `handle_state_backup`.
                                        if vm.substate.backup_depth() >= frame_backup_depth {
                                            vm.revert_substate_backup();
                                            vm.restore_cache_state()?;
                                        }
                                        Ok((false, gas_used, Vec::new()))
                                    }
                                }
                                Err(e) => {
                                    if e.should_propagate() {
                                        return Err(e);
                                    }
                                    // A non-propagating `VMError` exits `run_execution` before it reaches
                                    // `handle_state_backup`, so this frame's backup (and any nested
                                    // backups left open) must be reverted and the cache rolled back to
                                    // `frame_checkpoint` here.
                                    while vm.substate.backup_depth() >= frame_backup_depth {
                                        vm.revert_substate_backup();
                                    }
                                    vm.state_journal.rollback(frame_checkpoint, vm.db)?;
                                    // Roll back abandoned nested tracer entries for this failed frame.
                                    vm.tracer.rollback(saved_tracer_checkpoint);
                                    Ok((false, frame.gas_limit, Vec::new()))
                                }
                            }
                        })()
                    };
                    // Keep tracer entries only when the inner frame succeeded; reverted, failed,
                    // or unwinding frames roll back logs/calls appended to the enclosing parent
                    // trace frame because EIP-8141 frames share the outer call-tracer context.
                    if matches!(outcome, Ok((true, _, _))) {
                        inner_guard.completed = true;
                    }
                    outcome
                };

                frame_outcome?
            };

            // EIP-8037: a failed frame's state changes were reverted above, so it
            // creates no state and must contribute zero state gas. Roll the shared
            // `state_gas_used` back to this frame's entry value (the cache/substate
            // were already restored in the failure arms). Successful frames keep
            // their accumulated state gas.
            if !frame_success {
                self.state_gas_used = state_gas_used_at_frame_entry;
            }
            // EIP-8037: frames are gas-isolated, so the state-gas reservoir/spill
            // must not leak across the frame boundary. A reservoir credit from an
            // inline refund inside this frame (or a reverted frame's inflated
            // reservoir) would otherwise subsidize the next frame's state charges
            // (drawn before any spill to gas_remaining). Reset both to this frame's
            // entry value unconditionally — a successful frame already folded its
            // inline refund into `state_gas_used`, so the leftover reservoir credit
            // is spent and must be dropped.
            self.state_gas_reservoir = state_gas_reservoir_at_frame_entry;
            self.state_gas_spill = state_gas_spill_at_frame_entry;

            total_gas_used = total_gas_used
                .checked_add(frame_gas_used)
                .ok_or_else(|| VMError::from(InternalError::Overflow))?;
            all_logs.extend(frame_logs.clone());

            // Store frame result in context
            let ctx = self.frame_tx_context.as_mut().ok_or_else(|| {
                VMError::from(InternalError::Custom(
                    "missing frame tx context".to_string(),
                ))
            })?;
            let status_code = if frame_success {
                ethrex_common::types::FRAME_RECEIPT_STATUS_SUCCESS
            } else {
                ethrex_common::types::FRAME_RECEIPT_STATUS_FAILURE
            };
            ctx.frame_results
                .push((status_code, frame_gas_used, frame_logs));

            // Atomic batch: if a frame in the batch reverted, revert the
            // batch-level snapshot and skip remaining frames in the batch.
            if in_atomic_batch && !frame_success {
                self.revert_substate_backup(); // revert batch-level snapshot
                self.restore_cache_state()?;
                // EIP-7928: drop the batch's recorded changes. `restore` re-files a
                // freshly-written slot as a read and leaves `touched_addresses`
                // alone, so the accesses the batch made still appear -- only the
                // reverted changes go.
                if let Some(checkpoint) = batch_bal_checkpoint.take()
                    && let Some(recorder) = self.db.bal_recorder.as_mut()
                {
                    recorder.restore(checkpoint);
                }
                if let Some(tracer_cp) = batch_tracer_checkpoint.take() {
                    self.tracer.rollback(tracer_cp);
                }
                // EIP-8037: the whole batch unrolled, so none of its frames created
                // state — drop the state gas accumulated since batch entry.
                self.state_gas_used = state_gas_used_at_batch_entry;

                // EIP-8141: frames that executed before the failure retain their
                // execution status and gas used; only their logs are discarded,
                // together with the state changes the unroll drops. `total_gas_used`
                // therefore stands as executed, and the failing frame keeps the gas
                // the single-frame path already charged it (actual `gas_used` for a
                // `REVERT`, the full `gas_limit` for an exceptional halt).
                let ctx = self.frame_tx_context.as_mut().ok_or_else(|| {
                    VMError::from(InternalError::Custom(
                        "missing frame tx context".to_string(),
                    ))
                })?;
                for result in ctx
                    .frame_results
                    .get_mut(batch_start_idx..=frame_idx)
                    .into_iter()
                    .flatten()
                {
                    result.2 = Vec::new();
                }
                // Remove only logs from the batch, preserving pre-batch logs
                all_logs.truncate(batch_logs_start);

                // Spec: a reverted VERIFY frame invalidates the transaction even
                // inside an atomic batch. The batch unroll above already rolled
                // back state/approvals; validity is a tx-level decision. (The
                // failing `frame` here is the one that triggered the revert.)
                if frame.execution_mode() == FrameMode::Verify {
                    tx_invalid = true;
                    break;
                }

                // Find the end of this batch (the first frame at or after the
                // failing one without the flag)
                let batch_end = find_batch_end(&frame_tx.frames, frame_idx);

                if batch_end > frame_idx {
                    skip_until_batch_end = Some(batch_end);
                } else {
                    in_atomic_batch = false;
                }
                self.substate.clear_transient_storage();
                continue;
            }

            // If this is the last frame of a batch (a frame without the flag), commit the batch
            if in_atomic_batch && !frame.is_atomic_batch() {
                self.substate.commit_backup(); // commit batch-level snapshot
                in_atomic_batch = false;
            }

            // VERIFY frame enforcement: a reverted
            // VERIFY frame invalidates the transaction. A VERIFY frame that
            // succeeds WITHOUT calling APPROVE is valid (e.g. the expiry
            // verifier frame). A reverted VERIFY frame invalidates the tx;
            // batched VERIFY reverts are handled in the atomic-batch-revert
            // branch above (which also sets tx_invalid).
            if frame.execution_mode() == FrameMode::Verify && !frame_success {
                tx_invalid = true;
                break;
            }

            // Clear transient storage between frames
            self.substate.clear_transient_storage();
        }

        // Post-execution, per EIP-8141: "verify that `payer` has been set
        // (i.e. `payer != None`). If `payer` is set, refund any unpaid gas to
        // the payer. If it is not, the whole transaction is invalid."
        let payer = match self.state_journal.frame_approvals().payer {
            Some(payer) if !tx_invalid => payer,
            _ => {
                return Err(VMError::from(
                    crate::errors::TxValidationError::InvalidFrameTransaction,
                ));
            }
        };

        // Take ownership of frame context
        let ctx = self.frame_tx_context.take().ok_or_else(|| {
            VMError::from(InternalError::Custom(
                "missing frame tx context".to_string(),
            ))
        })?;

        // EIP-8141 gas finalization. EIP-3529 storage refunds accumulate into a
        // single transaction-scoped counter across frames — `substate.refunded_gas`,
        // which a reverted frame or an unrolled atomic batch drops along with its
        // state changes — and are applied once here, capped at a fifth of the gas
        // used before refunds. The EIP-7623 calldata floor then applies to the frame
        // and signature data: the mandatory costs are always charged, and the data
        // cost is floored against what execution actually consumed.
        self.pre_floor_gas_used = Some(total_gas_used);
        let mandatory_gas = frame_tx.mandatory_gas();
        let applied_refund = self
            .substate
            .refunded_gas
            .min(total_gas_used / crate::hooks::default_hook::MAX_REFUND_QUOTIENT);
        let data_and_execution = total_gas_used
            .saturating_sub(applied_refund)
            .saturating_sub(mandatory_gas);
        let total_gas_used =
            mandatory_gas.saturating_add(data_and_execution.max(frame_tx.calldata_floor_gas()));

        // Gas refunds: the payer was debited the transaction's `max_cost` at
        // APPROVE (`max_gas` at `max_fee_per_gas`, plus the blob cost already at
        // the base rate, `compute_tx_max_cost`, §Gas accounting). What the payer
        // owes is the effective-rate cost of the gas actually used plus the same
        // base-rate blob burn, so the blob terms cancel and the burn is collected
        // exactly once and never refunded. Everything above that is returned here.
        // Intrinsic gas is inside `total_gas_used`, so it stays non-refundable.
        // When max_fee == effective_gas_price this reduces exactly to the unused
        // -frame-gas refund: max·T + B − e·U − B = e·(T − U).
        let effective_gas_price = self.env.gas_price;
        let charged = crate::opcode_handlers::frame_tx::compute_tx_max_cost(&ctx)
            .map_err(|_| VMError::from(InternalError::Overflow))?;
        let blob_burn = crate::utils::calculate_blob_gas_cost(
            &ctx.tx.blob_versioned_hashes,
            self.env.base_blob_fee_per_gas,
        )?;
        let owed = effective_gas_price
            .checked_mul(U256::from(total_gas_used))
            .and_then(|gas_owed| gas_owed.checked_add(blob_burn))
            .ok_or_else(|| VMError::from(InternalError::Overflow))?;
        // charged >= owed always: effective <= max_fee (by construction of the
        // effective price), the blob terms are identical, and total_gas_used <=
        // max_gas (frames are bounded by their limits, and the floor is charged
        // on both sides).
        let refund_amount = charged
            .checked_sub(owed)
            .ok_or_else(|| VMError::from(InternalError::Underflow))?;

        self.increase_account_balance(payer, refund_amount)?;

        // Pay coinbase. Mirror `pay_coinbase` on the normal-tx path so a frame
        // transaction has the same coinbase BlockAccessList / witness footprint:
        // EIP-7928 requires the coinbase to appear in the BAL for any user tx even
        // when the priority fee is zero, and EELS reads the coinbase account
        // unconditionally during fee transfer (so EIP-8025 witnesses record its
        // trie path even at zero fee). A frame tx is always a user tx, never a
        // system call, even when its effective gas price is zero (possible on a
        // chain whose base fee is zero).
        let priority_fee = effective_gas_price.saturating_sub(self.env.base_fee_per_gas);
        let coinbase_fee = priority_fee
            .checked_mul(U256::from(total_gas_used))
            .ok_or_else(|| VMError::from(InternalError::Overflow))?;
        if !self.env.is_system_call
            && let Some(recorder) = self.db.bal_recorder.as_mut()
        {
            recorder.record_touched_address(self.env.coinbase);
        }
        if coinbase_fee.is_zero() {
            // Zero priority fee: still read the coinbase so its witness/BAL trie
            // path (incl. an exclusion proof if absent) is recorded.
            self.db.get_account(self.env.coinbase)?;
        } else {
            self.increase_account_balance(self.env.coinbase, coinbase_fee)?;
        }

        // EIP-8141: finalize self-destructs at tx end, mirroring the default
        // finalize hook ordering (refund -> coinbase -> delete). SELFDESTRUCT is
        // unrestricted during frame execution (the banned-opcode set only applies
        // to the mempool validation prefix), so a frame may mark same-tx-created
        // accounts for deletion (EIP-6780). Without this they leak into the
        // post-state. `iter_selfdestruct` walks the full substate chain, so a
        // single call here covers every committed frame. Any EIP-7708 burn logs
        // emitted (rare: only when a destroyed account later received ETH in the
        // same tx) are appended to the tx-level aggregate `all_logs`: the per-frame
        // consensus receipts have no slot for end-of-tx logs, but the header and
        // receipt blooms are derived from these aggregate logs (receipt.rs,
        // payload.rs), so they must be recorded there.
        //
        // KNOWN SPEC GAP (cross-client interop): these tx-end burn logs are in the
        // aggregate bloom but NOT in any per-frame consensus receipt, so a client
        // that re-derives the type-0x06 logs_bloom purely from the canonical
        // per-frame logs would compute a different bloom (part of the block hash).
        // ethrex producer and validator agree (both execute over the live
        // aggregate), so this is not an intra-client split; it only bites
        // cross-client and only for this rare destroy-after-receiving-ETH case.
        // EIP-7708 is silent on receipt placement and EIP-8141's frame receipt has
        // no tx-level logs slot, so the canonical home is genuinely undefined; do
        // not pin one (e.g. attribute to the last frame) unilaterally — confirm the
        // bloom-derivation rule against another client / the devnet first.
        if self.substate.has_selfdestruct() {
            let logs_before = self.substate.current_logs().len();
            crate::hooks::default_hook::delete_self_destruct_accounts(self)?;
            let mut logs_after = self.substate.current_logs();
            if logs_after.len() > logs_before {
                all_logs.extend(logs_after.split_off(logs_before));
            }
        }

        // Derive top-level status from ALL frames: the transaction succeeded
        // only if every executed frame succeeded; a reverted or skipped frame of
        // ANY mode (SENDER, DEFAULT, VERIFY) yields a failed top-level status
        // (analogous to status 0 in standard transactions). This MUST match the
        // consensus-receipt derivation in `Receipt` decoding (receipt.rs), which
        // re-derives `succeeded` from the per-frame statuses ALONE — the
        // consensus `frame_receipt` carries no frame mode, so an all-frames rule
        // is the only definition the encode side (here) and a wire/trie decode
        // can compute identically. Deriving from SENDER frames only would make a
        // freshly-executed receipt's `status` disagree with the same receipt
        // decoded from consensus bytes. (A reverted VERIFY frame already
        // invalidated the tx above via `tx_invalid`; this additionally covers
        // reverted SENDER/DEFAULT frames, which do not.)
        let any_frame_reverted = ctx
            .frame_results
            .iter()
            .any(|(status, _, _)| *status != ethrex_common::types::FRAME_RECEIPT_STATUS_SUCCESS);

        let result = if any_frame_reverted {
            TxResult::Revert(VMError::RevertOpcode)
        } else {
            TxResult::Success
        };

        // EIP-8037: report the transaction's net state gas (same formula as the
        // normal-tx path in default_hook). `total_gas_used` already includes the
        // state gas — it spilled into each frame's gas_remaining, exactly as for any
        // sub-TX_MAX_GAS_LIMIT transaction whose reservoir is 0 — so reporting
        // `state_gas_used` here lets the block-level regular/state split
        // (regular = gas_used - state_gas_used) attribute it to the state dimension
        // instead of billing the whole amount as regular gas.
        let state_gas_used =
            u64::try_from(self.state_gas_used.max(0)).map_err(|_| InternalError::Overflow)?;

        // Unused frame gas in GAS UNITS for the report — distinct from the wei
        // refund above (which also returns the max-vs-effective fee delta).
        let frame_gas_used = total_gas_used.saturating_sub(intrinsic_gas);
        let gas_refund = sum_frame_gas_limits.saturating_sub(frame_gas_used);

        let report = ExecutionReport {
            result,
            gas_used: total_gas_used,
            gas_spent: total_gas_used,
            gas_refunded: gas_refund,
            state_gas_used,
            output: Bytes::new(),
            logs: all_logs,
            payer_address: Some(payer),
            frame_results: Some(ctx.frame_results),
        };

        Ok(report)
    }

    /// EIP-8141 mempool entry point: set up the frame-tx context and observer,
    /// then simulate the validation prefix.
    ///
    /// Performs the frame-tx preamble (static constraints, nonce, fee sanity,
    /// `FrameTxContext` init, outer-signature validation) — the same checks
    /// `execute_frame_tx` runs before any frame — then activates the
    /// [`ValidationObserver`](crate::validation_observer::ValidationObserver) for
    /// `sender` with the prefix's `deploy_index`, runs the prefix via
    /// [`VM::simulate_validation_prefix`], and returns the raw simulation
    /// result. Does NOT charge or refund gas. `canonical_paymaster_pay_frame`
    /// is the index of a canonical paymaster's pay frame (always `None` today,
    /// OQ1); when set, the access-restriction skip fires for that frame.
    pub fn run_frame_validation_prefix(
        &mut self,
        frame_indices: &[usize],
        deploy_index: Option<usize>,
        canonical_paymaster_pay_frame: Option<usize>,
    ) -> Result<PrefixSimResult, VMError> {
        use crate::validation_observer::ValidationObserver;

        if self.env.config.fork < Fork::Hegota {
            return Err(VMError::from(
                crate::errors::TxValidationError::FrameTxPreFork,
            ));
        }

        let frame_tx = match &self.tx {
            Transaction::FrameTransaction(ft) => ft.clone(),
            _ => {
                return Err(VMError::from(InternalError::Custom(
                    "run_frame_validation_prefix called on non-frame tx".to_string(),
                )));
            }
        };

        let sender = frame_tx.sender;

        if frame_tx.validate_static_constraints().is_err() {
            return Err(VMError::from(
                crate::errors::TxValidationError::InvalidFrameTransaction,
            ));
        }

        let sender_info = self.db.get_account(sender)?.info.clone();
        if sender_info.nonce != frame_tx.nonce {
            return Err(VMError::from(
                crate::errors::TxValidationError::NonceMismatch {
                    expected: sender_info.nonce,
                    actual: frame_tx.nonce,
                },
            ));
        }

        if frame_tx.max_priority_fee_per_gas > frame_tx.max_fee_per_gas {
            return Err(VMError::from(
                crate::errors::TxValidationError::PriorityGreaterThanMaxFeePerGas {
                    priority_fee: U256::from(frame_tx.max_priority_fee_per_gas),
                    max_fee_per_gas: U256::from(frame_tx.max_fee_per_gas),
                },
            ));
        }

        if U256::from(frame_tx.max_fee_per_gas) < self.env.base_fee_per_gas {
            return Err(VMError::from(
                crate::errors::TxValidationError::InsufficientMaxFeePerGas,
            ));
        }

        let sig_hash = frame_tx.compute_sig_hash();
        let max_gas = frame_tx.max_gas();
        self.frame_tx_context = Some(FrameTxContext {
            frame_results: Vec::new(),
            current_frame_index: 0,
            sig_hash,
            tx: frame_tx.clone(),
            approve_called_in_current_frame: false,
            max_gas,
            // Past 256 bits, the highest fee stands in: the cost of any blob at it overflows, and
            // that of none is 0.
            blob_base_fee: self.env.base_blob_fee_per_gas.unwrap_or(U256::MAX),
        });

        if !validate_frame_signatures(
            &frame_tx.signatures,
            sig_hash,
            frame_tx.sender,
            self.env.config.fork,
            self.crypto,
        ) {
            return Err(VMError::from(
                crate::errors::TxValidationError::InvalidFrameTransaction,
            ));
        }

        let expiry_verifier = ethrex_common::types::frame_tx_expiry_verifier();
        let mut observer = ValidationObserver::new(sender, deploy_index, expiry_verifier);
        observer.canonical_paymaster_pay_frame = canonical_paymaster_pay_frame;
        self.validation_observer = observer;

        self.simulate_validation_prefix(frame_indices)
    }

    /// EIP-8141 mempool validation-prefix simulation (local peer policy).
    ///
    /// Runs ONLY the validation-prefix frames (the verify/pay/deploy frames that
    /// must execute before the transaction's payer is established) of a frame
    /// transaction, under an active [`ValidationObserver`](crate::validation_observer::ValidationObserver),
    /// then stops as soon as the payer has been set. Reuses the real frame
    /// execution primitives (`eip7702_get_code`, `execute_default_code`,
    /// `run_execution`, substate backups, value transfer) over the DEFAULT/VERIFY
    /// subset that prefixes are restricted to (Phase 1 structural rules forbid
    /// SENDER and atomic-batch frames in the prefix), so it dispatches real
    /// opcodes through the real handlers — not a separate mini-EVM.
    ///
    /// `frame_indices` are the prefix frame indices (in order), as identified by
    /// `FrameTransaction::validation_prefix`; expiry-verifier frames interleaved
    /// in the prefix are run too (they may appear between prefix frames). The
    /// caller must have set `frame_tx_context` and activated the observer.
    ///
    /// Returns [`PrefixSimResult`] describing the outcome. Does NOT charge fees
    /// or refund gas (mempool simulation only); state changes accumulate in the
    /// shared `db` and are discarded by the caller (a fresh simulation database).
    pub fn simulate_validation_prefix(
        &mut self,
        frame_indices: &[usize],
    ) -> Result<PrefixSimResult, VMError> {
        let frame_tx = match &self.tx {
            Transaction::FrameTransaction(ft) => ft.clone(),
            _ => {
                return Err(VMError::from(InternalError::Custom(
                    "simulate_validation_prefix called on non-frame tx".to_string(),
                )));
            }
        };

        let sender = frame_tx.sender;
        let entry_point = ethrex_common::types::frame_tx_entry_point();

        let mut total_gas_used: u64 = 0;
        let mut any_revert = false;
        // The highest prefix-frame index we must run before stopping. We run the
        // prefix in source order, executing every frame from 0 up to and
        // including the last prefix index (covering interleaved expiry frames).
        let last_prefix_idx = frame_indices.iter().copied().max();

        for (frame_idx, frame) in frame_tx.frames.iter().enumerate() {
            // Stop once the whole prefix has run (and the payer break below).
            if let Some(stop) = last_prefix_idx {
                if frame_idx > stop {
                    break;
                }
            } else {
                break;
            }

            // Each independent prefix frame starts with a fresh journal checkpoint
            // so a later frame's failure only reverts its own effects.
            let prefix_frame_cp = self.state_journal.checkpoint(None);
            self.current_call_frame.journal_checkpoint = prefix_frame_cp;

            let ctx = self.frame_tx_context.as_mut().ok_or_else(|| {
                VMError::from(InternalError::Custom(
                    "missing frame tx context".to_string(),
                ))
            })?;
            ctx.current_frame_index = frame_idx;
            ctx.approve_called_in_current_frame = false;

            let target = frame.target.unwrap_or(sender);

            // Sync observer per-frame fields before the frame runs.
            self.validation_observer.current_frame_index = frame_idx;
            self.validation_observer.current_frame_mode = frame.mode;

            // Prefix frames are DEFAULT (deploy) or VERIFY only; both run with
            // ENTRY_POINT as caller (DEFAULT not static, VERIFY static).
            let (caller, is_static) = match frame.execution_mode() {
                FrameMode::Default => (entry_point, false),
                FrameMode::Verify => (entry_point, true),
                FrameMode::Sender => {
                    // Structural rules exclude SENDER frames from the prefix.
                    return Err(VMError::from(InternalError::Custom(
                        "SENDER frame in validation prefix".to_string(),
                    )));
                }
            };

            self.env.origin = caller;

            let (is_delegation_7702, _access_cost, code_address, bytecode) =
                crate::utils::eip7702_get_code(
                    self.db,
                    &mut self.substate,
                    target,
                    self.env.config.fork,
                )?;

            self.substate.push_backup();

            let value_transfer_reverted = if !frame.value.is_zero() {
                self.db.observe_balance(sender);
                let sender_balance = self.db.get_account(sender)?.info.balance;
                frame_value_exceeds_balance(sender_balance, frame.value)
            } else {
                false
            };

            let (frame_success, frame_gas_used) = if value_transfer_reverted {
                self.revert_substate_backup();
                self.restore_cache_state()?;
                (false, frame.gas_limit)
            } else if bytecode.is_empty() && !is_delegation_7702 {
                // Default-code path (target has neither code nor a delegation).
                if !frame.value.is_zero() {
                    self.transfer(sender, target, frame.value)?;
                }
                use crate::opcode_handlers::frame_tx::execute_default_code;
                match execute_default_code(self, frame, target) {
                    Ok((success, gas_used, _logs)) => {
                        if success {
                            self.substate.commit_backup();
                            (true, gas_used)
                        } else {
                            self.revert_substate_backup();
                            self.restore_cache_state()?;
                            (false, gas_used)
                        }
                    }
                    Err(e) if e.is_database() => return Err(e),
                    Err(_) => {
                        self.revert_substate_backup();
                        self.restore_cache_state()?;
                        (false, frame.gas_limit)
                    }
                }
            } else {
                // Normal code execution via a child CallFrame.
                let mut frame_stack = self.stack_pool.pop().unwrap_or_default();
                frame_stack.clear();
                let mut call_frame = CallFrame::new(
                    caller,
                    target,
                    code_address,
                    bytecode,
                    frame.value,
                    CallData::from_bytes_ref(&frame.data),
                    is_static,
                    frame.gas_limit,
                    0,
                    false,
                    false,
                    0,
                    0,
                    frame_stack,
                    Memory::default(),
                );
                call_frame.journal_checkpoint = prefix_frame_cp;

                let saved_call_frame = mem::replace(&mut self.current_call_frame, call_frame);
                let saved_call_frames = mem::take(&mut self.call_frames);

                if !frame.value.is_zero() {
                    self.transfer(sender, target, frame.value)?;
                }

                let frame_result = match self.run_execution() {
                    // A database failure must not reject the transaction as invalid.
                    Err(e) if e.is_database() => {
                        self.current_call_frame = saved_call_frame;
                        self.call_frames = saved_call_frames;
                        return Err(e);
                    }
                    other => other,
                };

                let result = match frame_result {
                    Ok(ctx_result) => {
                        let gas_used = ctx_result.gas_used;
                        // The inner frame is the initial call frame, so `run_execution`
                        // already committed (success) or reverted + restored the cache
                        // (revert) this frame's backup via `handle_state_backup`. Only a
                        // `VMError` (the `Err` arm) leaves the backup live for us to undo.
                        (ctx_result.is_success(), gas_used)
                    }
                    Err(_e) => {
                        self.revert_substate_backup();
                        self.restore_cache_state()?;
                        (false, frame.gas_limit)
                    }
                };

                let mut finished_frame =
                    mem::replace(&mut self.current_call_frame, saved_call_frame);
                self.call_frames = saved_call_frames;
                finished_frame.stack.clear();
                self.stack_pool.push(finished_frame.stack);

                result
            };

            total_gas_used = total_gas_used
                .checked_add(frame_gas_used)
                .ok_or_else(|| VMError::from(InternalError::Overflow))?;

            if !frame_success {
                any_revert = true;
            }

            // A reverted prefix frame is fatal: the transaction can never reach a
            // valid payer through a reverted verify/pay/deploy frame.
            if !frame_success {
                break;
            }

            self.substate.clear_transient_storage();

            // Stop as soon as the payer has been set (the prefix is complete).
            if self.state_journal.frame_approvals().payer.is_some() {
                break;
            }
        }

        let approvals = self.state_journal.frame_approvals();
        Ok(PrefixSimResult {
            any_revert,
            payer_address: approvals.payer,
            sender_approved: approvals.sender_approved,
            total_gas_used,
        })
    }

    /// Must run after `prepare_execution` so EIP-7702 delegation is already resolved into
    /// `bytecode`.
    #[inline(always)]
    fn is_simple_transfer_fast_path(&self) -> bool {
        !self.current_call_frame.is_create
            && self.current_call_frame.bytecode.is_empty()
            // Privileged L2 txs can leave gas negative; let the slow path surface that as OOG.
            && self.current_call_frame.gas_remaining >= 0
            && self.tx.authorization_list().is_none()
            // Precompiles dispatch via run_execution even with empty bytecode.
            && !self.address_is_precompile(&self.current_call_frame.to)
    }

    /// [`precompiles::is_precompile`], honoring simulation-only relocations from
    /// `movePrecompileToAddress`. Identical to the plain check on consensus paths,
    /// where `db.precompile_moves` is `None`.
    pub(crate) fn address_is_precompile(&self, address: &Address) -> bool {
        precompiles::is_precompile_with_moves(
            address,
            self.env.config.fork,
            self.vm_type,
            self.db.precompile_moves.as_deref(),
        )
    }

    /// The address whose precompile implementation should execute for a call to
    /// `address` (identity mapping unless `address` is a relocation destination).
    pub(crate) fn effective_precompile_address(&self, address: Address) -> Address {
        precompiles::effective_precompile_address(address, self.db.precompile_moves.as_deref())
    }

    /// Main execution loop.
    pub fn run_execution(&mut self) -> Result<ContextResult, VMError> {
        // If gas is already exhausted (negative), fail immediately.
        // This can happen when intrinsic gas exceeds the gas limit in privileged L2 transactions.
        // Without this check, casting negative gas_remaining to u64 would wrap to a huge value.
        if self.current_call_frame.gas_remaining < 0 {
            return Ok(ContextResult {
                result: TxResult::Revert(ExceptionalHalt::OutOfGas.into()),
                gas_used: self.current_call_frame.gas_limit,
                gas_spent: self.current_call_frame.gas_limit,
                output: ReturnData::default(),
            });
        }

        // EIP-8037: the atomic prepare region rolled back (one of its charges — 7702
        // auth, CREATE/value NEW_ACCOUNT, recipient delegation-resolve — OOG'd).
        // Burn all gas and revert the tx rather than rejecting it as invalid (which
        // would wrongly invalidate the block). Mirrors EELS depth-0
        // `except ExceptionalHalt: evm.regular_gas_used += evm.gas_left; evm.gas_left = 0`
        // (`interpreter.py:366-374`).
        if self.pending_prep_oog {
            return Ok(ContextResult {
                result: TxResult::Revert(ExceptionalHalt::OutOfGas.into()),
                gas_used: self.current_call_frame.gas_limit,
                gas_spent: self.current_call_frame.gas_limit,
                output: ReturnData::default(),
            });
        }

        // A charged value-to-not-alive NEW_ACCOUNT means the recipient was not yet alive
        // at tx start and the tx transfers value. If the recipient is a precompile that
        // then exceptionally halts/reverts, the account is never materialized, so the
        // charge is rolled back in the precompile branch below (mirrors EELS
        // `refill_frame_state_gas`). Set in-region by `prepare_execution`.
        let top_frame_new_account_charged = self.value_new_account_charged;

        #[expect(clippy::as_conversions, reason = "remaining gas conversion")]
        if self.address_is_precompile(&self.current_call_frame.to) {
            // `execute_precompile` itself never touches state gas (it only mutates
            // `gas_remaining`; it takes `&self`, so it cannot change `state_gas_used` /
            // `state_gas_reservoir` / `state_gas_spill`) — the assert below guards that. The
            // in-region EIP-2780 value-to-not-alive NEW_ACCOUNT charge (`prepare_execution`),
            // however, IS frame state gas, and on an exceptional halt/revert it must be
            // rolled back (see below). `self` is borrowed by field rather than via
            // `&mut self.current_call_frame` so the refund call, which needs `&mut self`,
            // can run after `execute_precompile`.
            let state_gas_used_before_precompile = self.state_gas_used;
            let precompile_gas_limit = self.current_call_frame.gas_limit;
            let mut gas_remaining = self.current_call_frame.gas_remaining as u64;
            let result = self.execute_precompile(
                self.current_call_frame.code_address,
                &self.current_call_frame.calldata,
                precompile_gas_limit,
                &mut gas_remaining,
            );

            debug_assert_eq!(
                self.state_gas_used, state_gas_used_before_precompile,
                "precompile execution must not mutate state_gas_used"
            );

            // EIP-8037 Amsterdam 2D accounting recomputes `block_gas_used` from
            // `raw_consumed = gas_limit - gas_remaining` inside `refund_sender`. On a
            // top-level precompile exceptional halt, `handle_precompile_result` already
            // sets `ContextResult.gas_used = gas_limit`, but `gas_remaining` retains the
            // untouched forwarded amount — under Amsterdam that would make the block
            // report only the intrinsic portion. Zero it so the block matches the
            // `gas_used = gas_limit` contract from `handle_precompile_result`, and roll
            // back the in-region value NEW_ACCOUNT charge (the recipient is never materialized
            // on halt) so the burned gas counts entirely as regular gas, matching EELS
            // `refill_frame_state_gas`. Pre-Amsterdam reads `ctx_result.gas_used` directly
            // and is unaffected by this path either way.
            if self.env.config.fork >= Fork::Amsterdam
                && let Ok(ctx) = &result
                && !ctx.is_success()
            {
                gas_remaining = 0;
                self.refund_new_account_state_gas(top_frame_new_account_charged)?;
            }

            self.current_call_frame.gas_remaining = gas_remaining as i64;

            return result;
        }

        // Specialize the dispatch loop on whether a struct-log tracer is active.
        // The `(!TRACED, !VALIDATING)` fast path uses `run_dispatch_fast`, which keeps `pc`,
        // `stack.offset`, `gas_remaining`, and frame pointers in CPU registers across inline
        // opcodes and fused basic blocks, spilling only on slow-path handler calls or frame exits.
        match (self.opcode_tracer.active, self.validation_observer.active) {
            // Only `run_dispatch` keeps what each opcode names for an access list, so the fast
            // loops have no such step.
            (false, false) if self.substate.kept_accesses.is_some() => {
                self.run_dispatch::<false, false>()
            }
            #[cfg(all(
                feature = "nightly-tco",
                not(feature = "perf_opcode_timings"),
                not(target_os = "zkvm"),
                any(target_arch = "x86_64", target_arch = "aarch64")
            ))]
            (false, false) => {
                #[cfg(feature = "debug")]
                let debug_enabled = self.debug_mode.enabled;
                #[cfg(not(feature = "debug"))]
                let debug_enabled = false;
                if !debug_enabled && self.env.config.fork >= Fork::Shanghai {
                    self.run_dispatch_tco()
                } else {
                    self.run_dispatch_fast()
                }
            }
            #[cfg(all(
                not(feature = "perf_opcode_timings"),
                not(all(
                    feature = "nightly-tco",
                    not(target_os = "zkvm"),
                    any(target_arch = "x86_64", target_arch = "aarch64")
                ))
            ))]
            (false, false) => self.run_dispatch_fast(),
            #[cfg(feature = "perf_opcode_timings")]
            (false, false) => self.run_dispatch::<false, false>(),
            (false, true) => self.run_dispatch::<false, true>(),
            (true, false) => self.run_dispatch::<true, false>(),
            (true, true) => self.run_dispatch::<true, true>(),
        }
    }

    /// Register-localized fast dispatch loop for the common non-traced, non-validating execution
    /// mode. Pins `pc`, stack offset `sp`, `gas_remaining`, and immutable frame slices in locals
    /// across all inline opcodes, superinstructions, and fused basic blocks, spilling back to
    /// `self.current_call_frame` only when falling through to `opcode_table`, `STOP`, or exit.
    #[cfg(not(feature = "perf_opcode_timings"))]
    #[expect(
        clippy::arithmetic_side_effects,
        clippy::as_conversions,
        reason = "gas, stack offset, and padded bytecode bounds are checked before every op"
    )]
    pub(crate) fn run_dispatch_fast(&mut self) -> Result<ContextResult, VMError> {
        use crate::constants::STACK_LIMIT;
        use crate::opcode_handlers::bitwise_comparison::store_u64;

        enum InnerExit {
            Stop,
            Cancelled,
            Error(VMError),
            SlowOp(u8),
        }

        #[cold]
        #[inline(never)]
        #[expect(clippy::too_many_arguments, reason = "cold register spill helper")]
        fn poll_cancel_fast(
            check: &(dyn Fn() -> bool + Sync),
            pc_slot: &mut usize,
            sp_slot: &mut usize,
            gas_slot: &mut i64,
            memory: &mut crate::memory::Memory,
            pre_pc: usize,
            pre_sp: usize,
            pre_gas: i64,
        ) -> Result<bool, VMError> {
            struct FastCancelGuard<'a>(&'a mut crate::memory::Memory);
            impl Drop for FastCancelGuard<'_> {
                #[inline]
                fn drop(&mut self) {
                    self.0.refresh_cached_base_no_alloc();
                }
            }
            *pc_slot = pre_pc;
            *sp_slot = pre_sp;
            *gas_slot = pre_gas;
            let cancelled = {
                let _guard = FastCancelGuard(memory);
                check()
            };
            if cancelled {
                let _ = memory.refresh_cached_base();
                return Ok(true);
            }
            memory.refresh_cached_base()?;
            Ok(false)
        }

        let mut error = OnceCell::<VMError>::new();
        let opcode_table = self.opcode_table;
        let has_push0 = self.env.config.fork >= Fork::Shanghai;
        let cancel_check = self.cancel_check;
        let cancel_atomic = self.cancel_atomic;
        let mut progress_countdown: u32 = if cancel_atomic.is_some_and(|a| a.has_progress()) {
            1
        } else {
            u32::MAX
        };
        #[cfg(feature = "debug")]
        let debug_enabled = self.debug_mode.enabled;
        #[cfg(not(feature = "debug"))]
        let debug_enabled = false;
        if has_push0 && !debug_enabled {
            self.ensure_current_frame_basic_blocks();
        }
        // Disable jump superinstruction fusion when cancellation is installed so every taken
        // `JUMP`/`JUMPI` polls cancellation cleanly in `run_dispatch_fast`.
        let allow_jump_fusion = !debug_enabled && cancel_check.is_none() && cancel_atomic.is_none();

        loop {
            // Repair backing memory at loop entry (matches `run_dispatch` and `run_dispatch_tco`)
            // so resuming after a truncating callback unwind sees consistent ancestor/frame memory.
            self.current_call_frame.memory.refresh_cached_base()?;
            let (exit, final_pc, final_sp, final_gas) = {
                let frame = &mut self.current_call_frame;
                let mut pc = frame.pc;
                let mut sp = frame.stack.offset;
                let mut gas = frame.gas_remaining;
                let bytecode = &frame.bytecode;
                let raw_buf = bytecode.dispatch_buf();
                let bb_table = if has_push0 && !debug_enabled {
                    frame.basic_blocks.as_ref().map(|h| h.as_table())
                } else {
                    None
                };
                let dispatch_buf = bb_table.map_or(raw_buf, |t| t.quickened());
                let vals = &mut frame.stack.values.0;
                let memory = &mut frame.memory;
                let to = &frame.to.0;
                let origin = &self.env.origin.0;
                let msg_sender = &frame.msg_sender.0;
                let msg_value = &frame.msg_value;
                let gas_price = &self.env.gas_price;
                let chain_id = &self.env.chain_id;
                let base_fee = &self.env.base_fee_per_gas;
                let block_number = self.env.block_number;
                let calldata = &frame.calldata;
                let (cd_ptr, cd_len) = match calldata {
                    crate::memory::CallData::Owned(b) => (b.as_ptr(), b.len()),
                    crate::memory::CallData::CallerMemory(_) => (core::ptr::null(), calldata.len()),
                };
                let sub_return_data = &frame.sub_return_data;

                let exit = loop {
                    let pc_of_current_op = pc;
                    #[expect(
                        unsafe_code,
                        reason = "pc bounded by padded dispatch_buf (len + BYTECODE_PADDING)"
                    )]
                    let opcode = unsafe { *dispatch_buf.get_unchecked(pc_of_current_op) };
                    pc = pc_of_current_op + 1;

                    match opcode {
                        // Quickened compiled basic-block sentinel (0xEE): single gas + stack check
                        // for the entire block; runs pre-decoded micro-ops and terminator.
                        crate::basic_block::FUSED_BLOCK_SENTINEL if has_push0 => {
                            if let Some(table) = bb_table
                                && let Some(bb) = table.get(pc_of_current_op)
                            {
                                let stack_len = STACK_LIMIT - sp;
                                if gas >= i64::from(bb.gas)
                                    && stack_len >= usize::from(bb.min_stack)
                                    && stack_len + usize::from(bb.max_growth) <= STACK_LIMIT
                                    && (allow_jump_fusion
                                        || bb.term_kind == crate::basic_block::TERM_FALLTHROUGH
                                        || bb.term_pc_off > 0)
                                {
                                    let fused_env = crate::basic_block::FusedBlockEnv {
                                        to,
                                        origin,
                                        msg_sender,
                                        msg_value,
                                        gas_price,
                                        chain_id,
                                        base_fee,
                                        block_number,
                                        calldata_ptr: cd_ptr,
                                        calldata_len: cd_len,
                                        bytecode_len: bytecode.len(),
                                        sub_return_data_len: sub_return_data.len(),
                                    };
                                    #[expect(
                                        unsafe_code,
                                        reason = "stack_len >= min_stack, stack_len + max_growth <= STACK_LIMIT, and bb range validated above"
                                    )]
                                    let (body_exit, term_eval) = unsafe {
                                        let res = crate::basic_block::execute_compiled_block_body(
                                            vals.as_mut_ptr(),
                                            memory,
                                            table,
                                            &bb,
                                            &fused_env,
                                            pc_of_current_op,
                                            sp,
                                        );
                                        let term = if let crate::basic_block::CompiledBodyExit::Done(
                                            new_sp,
                                        ) = res
                                            && bb.term_kind != crate::basic_block::TERM_FALLTHROUGH
                                            && allow_jump_fusion
                                        {
                                            Some(crate::basic_block::eval_block_terminator(
                                                vals, &bb, new_sp,
                                            ))
                                        } else {
                                            None
                                        };
                                        (res, term)
                                    };
                                    match body_exit {
                                        crate::basic_block::CompiledBodyExit::Done(new_sp) => {
                                            #[cfg(test)]
                                            crate::basic_block::test_probe::record(|p| {
                                                p.blocks_executed += 1;
                                                p.completed_blocks += 1;
                                                p.record_completed_start_pc(pc_of_current_op);
                                                if term_eval.is_some() {
                                                    p.terminators_evaluated += 1;
                                                }
                                            });
                                            gas -= i64::from(bb.body_gas);
                                            if let Some((take, post_sp)) = term_eval {
                                                sp = post_sp;
                                                gas -= i64::from(bb.term_gas);
                                                pc = if take {
                                                    bb.term_target_pc as usize
                                                } else {
                                                    bb.end_pc as usize
                                                };
                                            } else {
                                                sp = new_sp;
                                                pc = if bb.term_kind
                                                    == crate::basic_block::TERM_FALLTHROUGH
                                                {
                                                    bb.end_pc as usize
                                                } else {
                                                    pc_of_current_op + usize::from(bb.term_pc_off)
                                                };
                                            }
                                            continue;
                                        }
                                        crate::basic_block::CompiledBodyExit::MemGrow {
                                            sp: new_sp,
                                            op_pc,
                                            gas_spent,
                                            is_mstore,
                                        } => {
                                            #[cfg(test)]
                                            crate::basic_block::test_probe::record(|p| {
                                                p.blocks_executed += 1;
                                                p.mem_grow_bailouts += 1;
                                            });
                                            sp = new_sp;
                                            gas -= i64::from(gas_spent);
                                            pc = op_pc + 1;
                                            break InnerExit::SlowOp(if is_mstore {
                                                0x52
                                            } else {
                                                0x51
                                            });
                                        }
                                        crate::basic_block::CompiledBodyExit::CalldataBail {
                                            sp: new_sp,
                                            op_pc,
                                            gas_spent,
                                        } => {
                                            #[cfg(test)]
                                            crate::basic_block::test_probe::record(|p| {
                                                p.blocks_executed += 1;
                                                p.calldata_bailouts += 1;
                                            });
                                            sp = new_sp;
                                            gas -= i64::from(gas_spent);
                                            pc = op_pc + 1;
                                            break InnerExit::SlowOp(0x35);
                                        }
                                    }
                                }
                                let raw_op =
                                    raw_buf.get(pc_of_current_op).copied().unwrap_or(opcode);
                                break InnerExit::SlowOp(raw_op);
                            }
                            let raw_op = raw_buf.get(pc_of_current_op).copied().unwrap_or(opcode);
                            break InnerExit::SlowOp(raw_op);
                        }
                        // STOP (0x00)
                        0x00 => break InnerExit::Stop,
                        // JUMPDEST (0x5B): 1 gas no-op
                        0x5B if gas >= 1 => {
                            gas -= 1;
                            continue;
                        }
                        // POP (0x50): 2 gas
                        0x50 if gas >= 2 && sp < STACK_LIMIT => {
                            gas -= 2;
                            sp += 1;
                            continue;
                        }
                        // PUSH0 (0x5F, Shanghai+): 2 gas
                        0x5F if has_push0 && gas >= 2 && sp > 0 => {
                            gas -= 2;
                            sp -= 1;
                            #[expect(unsafe_code, reason = "sp < STACK_LIMIT after sp > 0 check")]
                            unsafe {
                                crate::opcode_handlers::bitwise_comparison::store_u64_uninit(
                                    vals.get_unchecked_mut(sp),
                                    0,
                                );
                            }
                            continue;
                        }
                        // PUSH1 (0x60) + superinstructions: PUSH1+MLOAD, PUSH1+MSTORE, PUSH1+JUMP, PUSH1+JUMPI
                        0x60 => {
                            #[expect(
                                unsafe_code,
                                reason = "padded bytecode has BYTECODE_PADDING > 32"
                            )]
                            let (imm, next_op) = unsafe {
                                (
                                    *raw_buf.get_unchecked(pc) as usize,
                                    *raw_buf.get_unchecked(pc + 1),
                                )
                            };
                            match next_op {
                                // PUSH1 + MLOAD (e.g. Solidity free-memory pointer `PUSH1 0x40; MLOAD`)
                                0x51 if gas >= 6 && sp > 0 && imm + 32 <= memory.len() => {
                                    gas -= 6;
                                    pc += 2;
                                    sp -= 1;
                                    #[expect(
                                        unsafe_code,
                                        reason = "imm + 32 <= memory.len(), cached_base refreshed at loop entry, and sp < STACK_LIMIT checked"
                                    )]
                                    unsafe {
                                        vals.get_unchecked_mut(sp)
                                            .write(memory.load_word_cached(imm));
                                    }
                                    continue;
                                }
                                // PUSH1 + MSTORE
                                0x52 if !debug_enabled
                                    && gas >= 6
                                    && sp > 0
                                    && sp < STACK_LIMIT
                                    && imm + 32 <= memory.len() =>
                                {
                                    #[expect(
                                        unsafe_code,
                                        reason = "sp < STACK_LIMIT, imm + 32 <= memory.len(), and cached_base refreshed at loop entry"
                                    )]
                                    unsafe {
                                        let val = vals.get_unchecked(sp).assume_init();
                                        memory.store_word_cached(imm, val);
                                    }
                                    gas -= 6;
                                    pc += 2;
                                    sp += 1;
                                    continue;
                                }
                                // PUSH1 + JUMP
                                0x56 if allow_jump_fusion
                                    && gas >= 11
                                    && sp > 0
                                    && bytecode.is_valid_jumpdest(imm) =>
                                {
                                    gas -= 11;
                                    pc = imm;
                                    continue;
                                }
                                // PUSH1 + JUMPI
                                0x57 if allow_jump_fusion
                                    && gas >= 13
                                    && sp > 0
                                    && sp < STACK_LIMIT =>
                                {
                                    #[expect(unsafe_code, reason = "sp < STACK_LIMIT checked")]
                                    let cond_zero = unsafe {
                                        vals.get_unchecked(sp).assume_init_ref().is_zero()
                                    };
                                    if cond_zero {
                                        gas -= 13;
                                        sp += 1;
                                        pc += 2;
                                        continue;
                                    } else if bytecode.is_valid_jumpdest(imm) {
                                        gas -= 13;
                                        sp += 1;
                                        pc = imm;
                                        continue;
                                    }
                                }
                                _ => {}
                            }
                            if gas >= 3 && sp > 0 {
                                gas -= 3;
                                pc += 1;
                                sp -= 1;
                                #[expect(unsafe_code, reason = "sp < STACK_LIMIT checked")]
                                unsafe {
                                    crate::opcode_handlers::bitwise_comparison::store_u64_uninit(
                                        vals.get_unchecked_mut(sp),
                                        imm as u64,
                                    );
                                }
                                continue;
                            }
                            break InnerExit::SlowOp(opcode);
                        }
                        // PUSH2 (0x61) + superinstructions: PUSH2+JUMP, PUSH2+JUMPI
                        0x61 => {
                            #[expect(
                                unsafe_code,
                                reason = "padded bytecode has BYTECODE_PADDING > 32"
                            )]
                            let (imm, next_op) = unsafe {
                                let hi = *raw_buf.get_unchecked(pc) as usize;
                                let lo = *raw_buf.get_unchecked(pc + 1) as usize;
                                ((hi << 8) | lo, *raw_buf.get_unchecked(pc + 2))
                            };
                            match next_op {
                                // PUSH2 + JUMP
                                0x56 if allow_jump_fusion
                                    && gas >= 11
                                    && sp > 0
                                    && bytecode.is_valid_jumpdest(imm) =>
                                {
                                    gas -= 11;
                                    pc = imm;
                                    continue;
                                }
                                // PUSH2 + JUMPI
                                0x57 if allow_jump_fusion
                                    && gas >= 13
                                    && sp > 0
                                    && sp < STACK_LIMIT =>
                                {
                                    #[expect(unsafe_code, reason = "sp < STACK_LIMIT checked")]
                                    let cond_zero = unsafe {
                                        vals.get_unchecked(sp).assume_init_ref().is_zero()
                                    };
                                    if cond_zero {
                                        gas -= 13;
                                        sp += 1;
                                        pc += 3;
                                        continue;
                                    } else if bytecode.is_valid_jumpdest(imm) {
                                        gas -= 13;
                                        sp += 1;
                                        pc = imm;
                                        continue;
                                    }
                                }
                                _ => {}
                            }
                            if gas >= 3 && sp > 0 {
                                gas -= 3;
                                pc += 2;
                                sp -= 1;
                                #[expect(unsafe_code, reason = "sp < STACK_LIMIT checked")]
                                unsafe {
                                    crate::opcode_handlers::bitwise_comparison::store_u64_uninit(
                                        vals.get_unchecked_mut(sp),
                                        imm as u64,
                                    );
                                }
                                continue;
                            }
                            break InnerExit::SlowOp(opcode);
                        }
                        // PUSH3 (0x62)
                        0x62 if gas >= 3 && sp > 0 => {
                            #[expect(
                                unsafe_code,
                                reason = "padded bytecode has BYTECODE_PADDING > 32"
                            )]
                            let val = unsafe {
                                ((*raw_buf.get_unchecked(pc) as u64) << 16)
                                    | ((*raw_buf.get_unchecked(pc + 1) as u64) << 8)
                                    | (*raw_buf.get_unchecked(pc + 2) as u64)
                            };
                            gas -= 3;
                            pc += 3;
                            sp -= 1;
                            #[expect(unsafe_code, reason = "sp < STACK_LIMIT checked")]
                            unsafe {
                                crate::opcode_handlers::bitwise_comparison::store_u64_uninit(
                                    vals.get_unchecked_mut(sp),
                                    val,
                                );
                            }
                            continue;
                        }
                        // PUSH4 (0x63) — function selectors
                        0x63 if gas >= 3 && sp > 0 => {
                            #[expect(
                                unsafe_code,
                                reason = "padded bytecode has BYTECODE_PADDING > 32"
                            )]
                            let val = unsafe {
                                u32::from_be_bytes([
                                    *raw_buf.get_unchecked(pc),
                                    *raw_buf.get_unchecked(pc + 1),
                                    *raw_buf.get_unchecked(pc + 2),
                                    *raw_buf.get_unchecked(pc + 3),
                                ]) as u64
                            };
                            gas -= 3;
                            pc += 4;
                            sp -= 1;
                            #[expect(unsafe_code, reason = "sp < STACK_LIMIT checked")]
                            unsafe {
                                crate::opcode_handlers::bitwise_comparison::store_u64_uninit(
                                    vals.get_unchecked_mut(sp),
                                    val,
                                );
                            }
                            continue;
                        }
                        // DUP1..DUP16 (0x80..=0x8F)
                        0x80..=0x8F if gas >= 3 => {
                            let depth = (opcode - 0x80) as usize;
                            if sp > 0 && sp + depth < STACK_LIMIT {
                                gas -= 3;
                                #[expect(
                                    unsafe_code,
                                    reason = "sp > 0 and sp + depth < STACK_LIMIT checked"
                                )]
                                unsafe {
                                    let v = *vals.get_unchecked(sp + depth);
                                    sp -= 1;
                                    *vals.get_unchecked_mut(sp) = v;
                                }
                                continue;
                            }
                            break InnerExit::SlowOp(opcode);
                        }
                        // SWAP1..SWAP16 (0x90..=0x9F), with SWAP1 + POP fusion
                        0x90..=0x9F if gas >= 3 => {
                            if opcode == 0x90 {
                                #[expect(
                                    unsafe_code,
                                    reason = "padded bytecode has BYTECODE_PADDING > 32"
                                )]
                                let next_op = unsafe { *raw_buf.get_unchecked(pc) };
                                if next_op == 0x50 && gas >= 5 && sp + 1 < STACK_LIMIT {
                                    gas -= 5;
                                    pc += 1;
                                    #[expect(unsafe_code, reason = "sp + 1 < STACK_LIMIT checked")]
                                    unsafe {
                                        let top = *vals.get_unchecked(sp);
                                        *vals.get_unchecked_mut(sp + 1) = top;
                                    }
                                    sp += 1;
                                    continue;
                                }
                            }
                            let depth = (opcode - 0x8F) as usize;
                            if sp + depth < STACK_LIMIT {
                                gas -= 3;
                                #[expect(unsafe_code, reason = "sp + depth < STACK_LIMIT checked")]
                                unsafe {
                                    let ptr = vals.as_mut_ptr();
                                    core::ptr::swap(ptr.add(sp), ptr.add(sp + depth));
                                }
                                continue;
                            }
                            break InnerExit::SlowOp(opcode);
                        }
                        // ISZERO (0x15) + superinstruction ISZERO + PUSH1/2 + JUMPI
                        0x15 if gas >= 3 && sp < STACK_LIMIT => {
                            if allow_jump_fusion && gas >= 16 && sp > 0 {
                                #[expect(
                                    unsafe_code,
                                    reason = "padded bytecode has BYTECODE_PADDING > 32"
                                )]
                                let next_op = unsafe { *raw_buf.get_unchecked(pc) };
                                if next_op == 0x61 {
                                    #[expect(
                                        unsafe_code,
                                        reason = "padded bytecode has BYTECODE_PADDING > 32"
                                    )]
                                    let (imm, third_op) = unsafe {
                                        let hi = *raw_buf.get_unchecked(pc + 1) as usize;
                                        let lo = *raw_buf.get_unchecked(pc + 2) as usize;
                                        ((hi << 8) | lo, *raw_buf.get_unchecked(pc + 3))
                                    };
                                    if third_op == 0x57 {
                                        #[expect(unsafe_code, reason = "sp < STACK_LIMIT checked")]
                                        let cond_zero = unsafe {
                                            vals.get_unchecked(sp).assume_init_ref().is_zero()
                                        };
                                        if !cond_zero {
                                            gas -= 16;
                                            sp += 1;
                                            pc += 4;
                                            continue;
                                        } else if bytecode.is_valid_jumpdest(imm) {
                                            gas -= 16;
                                            sp += 1;
                                            pc = imm;
                                            continue;
                                        }
                                    }
                                } else if next_op == 0x60 {
                                    #[expect(
                                        unsafe_code,
                                        reason = "padded bytecode has BYTECODE_PADDING > 32"
                                    )]
                                    let (imm, third_op) = unsafe {
                                        (
                                            *raw_buf.get_unchecked(pc + 1) as usize,
                                            *raw_buf.get_unchecked(pc + 2),
                                        )
                                    };
                                    if third_op == 0x57 {
                                        #[expect(unsafe_code, reason = "sp < STACK_LIMIT checked")]
                                        let cond_zero = unsafe {
                                            vals.get_unchecked(sp).assume_init_ref().is_zero()
                                        };
                                        if !cond_zero {
                                            gas -= 16;
                                            sp += 1;
                                            pc += 3;
                                            continue;
                                        } else if bytecode.is_valid_jumpdest(imm) {
                                            gas -= 16;
                                            sp += 1;
                                            pc = imm;
                                            continue;
                                        }
                                    }
                                }
                            }
                            gas -= 3;
                            #[expect(unsafe_code, reason = "sp < STACK_LIMIT checked")]
                            unsafe {
                                let top = vals.get_unchecked_mut(sp).assume_init_mut();
                                store_u64(top, u64::from(top.is_zero()));
                            }
                            continue;
                        }
                        // ADD (0x01)
                        0x01 if gas >= 3 && sp + 1 < STACK_LIMIT => {
                            gas -= 3;
                            #[expect(unsafe_code, reason = "sp + 1 < STACK_LIMIT checked")]
                            unsafe {
                                let lhs = vals.get_unchecked(sp).assume_init();
                                sp += 1;
                                let rhs = vals.get_unchecked_mut(sp).assume_init_mut();
                                *rhs = lhs.overflowing_add(*rhs).0;
                            }
                            continue;
                        }
                        // SUB (0x03)
                        0x03 if gas >= 3 && sp + 1 < STACK_LIMIT => {
                            gas -= 3;
                            #[expect(unsafe_code, reason = "sp + 1 < STACK_LIMIT checked")]
                            unsafe {
                                let lhs = vals.get_unchecked(sp).assume_init();
                                sp += 1;
                                let rhs = vals.get_unchecked_mut(sp).assume_init_mut();
                                *rhs = lhs.overflowing_sub(*rhs).0;
                            }
                            continue;
                        }
                        // LT (0x10)
                        0x10 if gas >= 3 && sp + 1 < STACK_LIMIT => {
                            gas -= 3;
                            #[expect(unsafe_code, reason = "sp + 1 < STACK_LIMIT checked")]
                            unsafe {
                                let lhs = vals.get_unchecked(sp).assume_init();
                                sp += 1;
                                let rhs = vals.get_unchecked_mut(sp).assume_init_mut();
                                store_u64(rhs, u64::from(lhs < *rhs));
                            }
                            continue;
                        }
                        // GT (0x11)
                        0x11 if gas >= 3 && sp + 1 < STACK_LIMIT => {
                            gas -= 3;
                            #[expect(unsafe_code, reason = "sp + 1 < STACK_LIMIT checked")]
                            unsafe {
                                let lhs = vals.get_unchecked(sp).assume_init();
                                sp += 1;
                                let rhs = vals.get_unchecked_mut(sp).assume_init_mut();
                                store_u64(rhs, u64::from(lhs > *rhs));
                            }
                            continue;
                        }
                        // EQ (0x14)
                        0x14 if gas >= 3 && sp + 1 < STACK_LIMIT => {
                            gas -= 3;
                            #[expect(unsafe_code, reason = "sp + 1 < STACK_LIMIT checked")]
                            unsafe {
                                let lhs = vals.get_unchecked(sp).assume_init();
                                sp += 1;
                                let rhs = vals.get_unchecked_mut(sp).assume_init_mut();
                                store_u64(rhs, u64::from(lhs == *rhs));
                            }
                            continue;
                        }
                        // AND (0x16)
                        0x16 if gas >= 3 && sp + 1 < STACK_LIMIT => {
                            gas -= 3;
                            #[expect(unsafe_code, reason = "sp + 1 < STACK_LIMIT checked")]
                            unsafe {
                                let lhs = vals.get_unchecked(sp).assume_init();
                                sp += 1;
                                let rhs = vals.get_unchecked_mut(sp).assume_init_mut();
                                *rhs = lhs & *rhs;
                            }
                            continue;
                        }
                        // OR (0x17)
                        0x17 if gas >= 3 && sp + 1 < STACK_LIMIT => {
                            gas -= 3;
                            #[expect(unsafe_code, reason = "sp + 1 < STACK_LIMIT checked")]
                            unsafe {
                                let lhs = vals.get_unchecked(sp).assume_init();
                                sp += 1;
                                let rhs = vals.get_unchecked_mut(sp).assume_init_mut();
                                *rhs = lhs | *rhs;
                            }
                            continue;
                        }
                        // XOR (0x18)
                        0x18 if gas >= 3 && sp + 1 < STACK_LIMIT => {
                            gas -= 3;
                            #[expect(unsafe_code, reason = "sp + 1 < STACK_LIMIT checked")]
                            unsafe {
                                let lhs = vals.get_unchecked(sp).assume_init();
                                sp += 1;
                                let rhs = vals.get_unchecked_mut(sp).assume_init_mut();
                                *rhs = lhs ^ *rhs;
                            }
                            continue;
                        }
                        // NOT (0x19)
                        0x19 if gas >= 3 && sp < STACK_LIMIT => {
                            gas -= 3;
                            #[expect(unsafe_code, reason = "sp < STACK_LIMIT checked")]
                            unsafe {
                                let top = vals.get_unchecked_mut(sp).assume_init_mut();
                                top.0[0] = !top.0[0];
                                top.0[1] = !top.0[1];
                                top.0[2] = !top.0[2];
                                top.0[3] = !top.0[3];
                            }
                            continue;
                        }
                        // MLOAD (0x51) in-bounds fast path
                        0x51 if gas >= 3 && sp < STACK_LIMIT => {
                            #[expect(unsafe_code, reason = "sp < STACK_LIMIT checked")]
                            let top = unsafe { vals.get_unchecked_mut(sp).assume_init_mut() };
                            if top.0[1] == 0
                                && top.0[2] == 0
                                && top.0[3] == 0
                                && top.0[0] <= u64::from(u32::MAX)
                            {
                                let offset = top.0[0] as usize;
                                if offset
                                    .checked_add(32)
                                    .is_some_and(|end| end <= memory.len())
                                {
                                    gas -= 3;
                                    #[expect(
                                        unsafe_code,
                                        reason = "offset + 32 <= memory.len() and cached_base refreshed at loop entry"
                                    )]
                                    {
                                        *top = unsafe { memory.load_word_cached(offset) };
                                    }
                                    continue;
                                }
                            }
                            break InnerExit::SlowOp(opcode);
                        }
                        // MSTORE (0x52) in-bounds fast path
                        0x52 if !debug_enabled && gas >= 3 && sp + 1 < STACK_LIMIT => {
                            #[expect(unsafe_code, reason = "sp + 1 < STACK_LIMIT checked")]
                            let offset_u256 = unsafe { vals.get_unchecked(sp).assume_init() };
                            if offset_u256.0[1] == 0
                                && offset_u256.0[2] == 0
                                && offset_u256.0[3] == 0
                                && offset_u256.0[0] <= u64::from(u32::MAX)
                            {
                                let offset = offset_u256.0[0] as usize;
                                if offset
                                    .checked_add(32)
                                    .is_some_and(|end| end <= memory.len())
                                {
                                    #[expect(
                                        unsafe_code,
                                        reason = "sp + 1 < STACK_LIMIT, offset + 32 <= memory.len(), and cached_base refreshed at loop entry"
                                    )]
                                    unsafe {
                                        let value = vals.get_unchecked(sp + 1).assume_init();
                                        memory.store_word_cached(offset, value);
                                    }
                                    gas -= 3;
                                    sp += 2;
                                    continue;
                                }
                            }
                            break InnerExit::SlowOp(opcode);
                        }
                        // JUMP (0x56) fast path
                        0x56 if !debug_enabled && gas >= 8 && sp < STACK_LIMIT => {
                            #[expect(unsafe_code, reason = "sp < STACK_LIMIT checked")]
                            let dest_u256 = unsafe { vals.get_unchecked(sp).assume_init() };
                            if dest_u256.0[1] == 0
                                && dest_u256.0[2] == 0
                                && dest_u256.0[3] == 0
                                && dest_u256.0[0] <= u64::from(u32::MAX)
                            {
                                let dest = dest_u256.0[0] as usize;
                                if bytecode.is_valid_jumpdest(dest) {
                                    if let Some(check) = cancel_check {
                                        if cancel_atomic.is_some_and(|a| a.poll_with_progress()) {
                                            break InnerExit::Cancelled;
                                        }
                                        match poll_cancel_fast(
                                            check,
                                            &mut frame.pc,
                                            &mut frame.stack.offset,
                                            &mut frame.gas_remaining,
                                            memory,
                                            pc_of_current_op,
                                            sp,
                                            gas,
                                        ) {
                                            Ok(true) => break InnerExit::Cancelled,
                                            Ok(false) => {}
                                            Err(err) => break InnerExit::Error(err),
                                        }
                                    } else if let Some(atomic) = cancel_atomic {
                                        if atomic.is_cancelled() {
                                            break InnerExit::Cancelled;
                                        }
                                        let rem = progress_countdown.wrapping_sub(1);
                                        progress_countdown = rem;
                                        if rem == 0 {
                                            atomic
                                                .record_progress_and_reset(&mut progress_countdown);
                                        }
                                    }
                                    gas -= 8;
                                    sp += 1;
                                    pc = dest;
                                    continue;
                                }
                            }
                            break InnerExit::SlowOp(opcode);
                        }
                        // JUMPI (0x57) fast path
                        0x57 if !debug_enabled && gas >= 10 && sp + 1 < STACK_LIMIT => {
                            #[expect(unsafe_code, reason = "sp + 1 < STACK_LIMIT checked")]
                            let cond_zero =
                                unsafe { vals.get_unchecked(sp + 1).assume_init_ref().is_zero() };
                            if cond_zero {
                                gas -= 10;
                                sp += 2;
                                continue;
                            }
                            #[expect(unsafe_code, reason = "sp < STACK_LIMIT checked")]
                            let dest_u256 = unsafe { vals.get_unchecked(sp).assume_init() };
                            if dest_u256.0[1] == 0
                                && dest_u256.0[2] == 0
                                && dest_u256.0[3] == 0
                                && dest_u256.0[0] <= u64::from(u32::MAX)
                            {
                                let dest = dest_u256.0[0] as usize;
                                if bytecode.is_valid_jumpdest(dest) {
                                    if let Some(check) = cancel_check {
                                        if cancel_atomic.is_some_and(|a| a.poll_with_progress()) {
                                            break InnerExit::Cancelled;
                                        }
                                        match poll_cancel_fast(
                                            check,
                                            &mut frame.pc,
                                            &mut frame.stack.offset,
                                            &mut frame.gas_remaining,
                                            memory,
                                            pc_of_current_op,
                                            sp,
                                            gas,
                                        ) {
                                            Ok(true) => break InnerExit::Cancelled,
                                            Ok(false) => {}
                                            Err(err) => break InnerExit::Error(err),
                                        }
                                    } else if let Some(atomic) = cancel_atomic {
                                        if atomic.is_cancelled() {
                                            break InnerExit::Cancelled;
                                        }
                                        let rem = progress_countdown.wrapping_sub(1);
                                        progress_countdown = rem;
                                        if rem == 0 {
                                            atomic
                                                .record_progress_and_reset(&mut progress_countdown);
                                        }
                                    }
                                    gas -= 10;
                                    sp += 2;
                                    pc = dest;
                                    continue;
                                }
                            }
                            break InnerExit::SlowOp(opcode);
                        }
                        _ => {
                            let raw_op = raw_buf.get(pc_of_current_op).copied().unwrap_or(opcode);
                            break InnerExit::SlowOp(raw_op);
                        }
                    }
                };
                (exit, pc, sp, gas)
            };

            // Spill register-pinned state back to `current_call_frame` before out-of-line handling.
            self.current_call_frame.pc = final_pc;
            self.current_call_frame.stack.offset = final_sp;
            self.current_call_frame.gas_remaining = final_gas;

            let op_result = match exit {
                InnerExit::Cancelled => {
                    // Rewind past the fetched opcode so `pc` points at the exact pre-jump
                    // instruction boundary (matching TCO `check_cancelled_cold` / `op_cancelled`).
                    self.current_call_frame.pc = final_pc.saturating_sub(1);
                    return Err(VMError::from(InternalError::Custom(
                        "execution cancelled".to_string(),
                    )));
                }
                InnerExit::Error(err) => {
                    self.current_call_frame.pc = final_pc.saturating_sub(1);
                    return Err(err);
                }
                InnerExit::Stop => OpcodeResult::Halt,
                InnerExit::SlowOp(opcode) =>
                {
                    #[allow(clippy::indexing_slicing, clippy::as_conversions)]
                    opcode_table[opcode as usize].call(self, &mut error)
                }
            };

            let result = match op_result {
                OpcodeResult::Continue => continue,
                OpcodeResult::Halt => match error.take() {
                    None => self.handle_opcode_result()?,
                    Some(error) => self.handle_opcode_error(error)?,
                },
            };

            if self.is_initial_call_frame() {
                self.handle_state_backup(&result, !self.preserve_top_level_backup)?;
                return Ok(result);
            }

            let mut result = result;
            self.handle_return(&mut result)?;
        }
    }

    /// Opcode dispatch loop, monomorphized over whether a struct-log tracer is
    /// active. With `TRACED = false` the compiler eliminates the tracer branches
    /// and the cold `trace_*_step` calls entirely, so the hot loop body stays
    /// minimal; the traced variant keeps the cold helpers out of line.
    fn run_dispatch<const TRACED: bool, const VALIDATING: bool>(
        &mut self,
    ) -> Result<ContextResult, VMError> {
        let mut error = OnceCell::<VMError>::new();

        // Copy the `&'static` table pointer once; it doesn't borrow `self`, so dispatch can still
        // pass `self` mutably to the handler without reloading the pointer each iteration.
        let opcode_table = self.opcode_table;

        loop {
            // Re-check backing memory borrow state and bounds before each canonical opcode
            // (matching `run_dispatch_fast` and `run_dispatch_tco` after slow ops / callbacks).
            self.current_call_frame.memory.refresh_cached_base()?;

            // Capture pc BEFORE advance_pc() — this is the address of the current opcode.
            let pc_of_current_op = self.current_call_frame.pc;
            let opcode = self.current_call_frame.next_opcode();
            self.advance_pc();

            // EIP-8141 mempool validation-trace observer (single branch on the
            // fast path when inactive). Enforces the banned-opcode set and the
            // sequential `GAS`-before-`*CALL` rule before the handler runs.
            if VALIDATING {
                self.check_validation_banned_opcode(opcode);
            }

            if self.substate.kept_accesses.is_some() {
                self.keep_opcode_access(opcode);
            }

            // Struct-log pre-step capture (compiled out entirely when !TRACED).
            let (gas_before_op, state_gas_spill_before_op) = if TRACED {
                self.trace_pre_step(opcode, pc_of_current_op)
            } else {
                (0, 0)
            };

            #[cfg(feature = "perf_opcode_timings")]
            let opcode_time_start = std::time::Instant::now();

            #[allow(clippy::indexing_slicing, clippy::as_conversions)]
            let op_result = opcode_table[opcode as usize].call(self, &mut error);

            #[cfg(feature = "perf_opcode_timings")]
            {
                let time = opcode_time_start.elapsed();
                let mut timings = crate::timings::OPCODE_TIMINGS
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                timings.update(opcode, time);
            }

            // Struct-log post-step (compiled out entirely when !TRACED).
            if TRACED {
                self.trace_post_step(gas_before_op, state_gas_spill_before_op, &error);
            }

            let result = match op_result {
                OpcodeResult::Continue => continue,
                OpcodeResult::Halt => match error.take() {
                    None => self.handle_opcode_result()?,
                    Some(error) => self.handle_opcode_error(error)?,
                },
            };

            // Return the ExecutionReport if the executed callframe was the first one.
            if self.is_initial_call_frame() {
                // Consume the backup (move it out) unless a `BackupHook` will read it afterward
                // to build the tx-level undo snapshot (L2 / stateless). On L1 nothing reads it
                // once the cache is restored, so cloning it would be dead work.
                self.handle_state_backup(&result, !self.preserve_top_level_backup)?;
                return Ok(result);
            }

            // Handle interaction between child and parent callframe.
            let mut result = result;
            self.handle_return(&mut result)?;
        }
    }

    /// EIP-8141 validation-trace banned-opcode check (mempool simulation only).
    ///
    /// Called once per dispatch-loop iteration, AFTER the opcode is fetched and
    /// BEFORE the handler runs, gated by `self.validation_observer.active`. Byte
    /// values are pinned against `opcodes.rs`.
    ///
    /// Static bans: `ORIGIN`, `GASPRICE`, `BLOCKHASH`, `COINBASE`, `TIMESTAMP`
    /// (except when the current frame's target is EXPIRY_VERIFIER), `NUMBER`,
    /// `PREVRANDAO`, `GASLIMIT`, `BASEFEE`, `BLOBHASH`, `BLOBBASEFEE`, `INVALID`,
    /// `SELFDESTRUCT`, `BALANCE`, `SELFBALANCE`, `TLOAD`, `TSTORE`, and `CALLCODE`
    /// in non-deploy prefix frames (ERC-7562 bans CALLCODE in validation;
    /// DELEGATECALL is allowed subject to the CALL-family trace rules in the
    /// handlers). `SSTORE`/`CREATE`/`CREATE2` are allowed only inside the deploy
    /// frame and are enforced in their handlers (state-write rules), not here.
    ///
    /// Sequential `GAS` rule: `GAS` is allowed only immediately before a
    /// `*CALL` (`CALL`/`CALLCODE`/`DELEGATECALL`/`STATICCALL`). We detect this by
    /// remembering `last_opcode`: if the previous iteration was `GAS` and this
    /// opcode is NOT a `*CALL`, the prior `GAS` was illegal.
    pub fn check_validation_banned_opcode(&mut self, opcode: u8) {
        use crate::validation_observer::FrameSimViolation;

        // Opcode bytes, pinned against `opcodes.rs`. The literal values are
        // asserted equal to the `Opcode` enum discriminants by
        // `validation_observer_opcode_byte_pins` below (avoids a `const`-context
        // `as` cast, which the workspace clippy config denies).
        const ORIGIN: u8 = 0x32;
        const GASPRICE: u8 = 0x3A;
        const BLOCKHASH: u8 = 0x40;
        const COINBASE: u8 = 0x41;
        const TIMESTAMP: u8 = 0x42;
        const NUMBER: u8 = 0x43;
        const PREVRANDAO: u8 = 0x44;
        const GASLIMIT: u8 = 0x45;
        const BASEFEE: u8 = 0x48;
        const BLOBHASH: u8 = 0x49;
        const BLOBBASEFEE: u8 = 0x4A;
        const INVALID: u8 = 0xFE;
        const SELFDESTRUCT: u8 = 0xFF;
        const BALANCE: u8 = 0x31;
        const SELFBALANCE: u8 = 0x47;
        const TLOAD: u8 = 0x5C;
        const TSTORE: u8 = 0x5D;
        const GAS: u8 = 0x5A;
        const CALL: u8 = 0xF1;
        const CALLCODE: u8 = 0xF2;
        const DELEGATECALL: u8 = 0xF4;
        const STATICCALL: u8 = 0xFA;

        let is_call_family = matches!(opcode, CALL | CALLCODE | DELEGATECALL | STATICCALL);

        // Sequential GAS rule: a `GAS` on the previous iteration is only legal if
        // THIS opcode is a `*CALL`. Evaluate before updating `last_opcode`.
        if self.validation_observer.last_opcode == GAS && !is_call_family {
            self.validation_observer
                .record_violation(FrameSimViolation::BannedOpcode(GAS));
        }

        // Carry `GAS` forward for the next iteration's check; reset otherwise.
        self.validation_observer.last_opcode = if opcode == GAS { GAS } else { 0 };

        let banned = match opcode {
            ORIGIN | GASPRICE | BLOCKHASH | COINBASE | NUMBER | PREVRANDAO | GASLIMIT | BASEFEE
            | BLOBHASH | BLOBBASEFEE | INVALID | SELFDESTRUCT | BALANCE | SELFBALANCE | TLOAD
            | TSTORE => true,
            // TIMESTAMP is permitted only when the currently executing contract
            // IS the EXPIRY_VERIFIER predeploy (checked by code_address so the
            // rule tracks the executing contract at every call depth, not just the
            // top-level frame target). A nested call FROM an expiry frame INTO
            // another contract is correctly banned; a nested call INTO the
            // predeploy from any frame is correctly allowed.
            TIMESTAMP => {
                self.current_call_frame.code_address != self.validation_observer.expiry_verifier
            }
            // CALLCODE is banned in non-deploy prefix frames (ERC-7562).
            CALLCODE => !self.validation_observer.in_deploy_frame(),
            _ => false,
        };

        if banned {
            self.validation_observer
                .record_violation(FrameSimViolation::BannedOpcode(opcode));
        }
    }

    /// EIP-8141 validation-trace `SLOAD` check (mempool simulation only).
    ///
    /// `SLOAD` is allowed only when the storage owner (`address`, the executing
    /// frame's `to`) is the transaction sender. Records the touched slot for the
    /// admission-time revalidation affected-set.
    pub fn validation_check_sload(&mut self, address: Address, slot: H256) {
        self.validation_observer.check_sload(address, slot);
    }

    /// EIP-8141 validation-trace `SSTORE` check (mempool simulation only).
    ///
    /// `SSTORE` is allowed only inside the deploy frame AND only when the storage
    /// owner (`address`, the executing frame's `to`) is the transaction sender.
    pub fn validation_check_sstore(&mut self, address: Address, slot: H256) {
        use crate::validation_observer::FrameSimViolation;
        if self.validation_observer.in_canonical_pay_frame() {
            return;
        }
        if self.validation_observer.in_deploy_frame() && address == self.validation_observer.sender
        {
            self.validation_observer.touched_sender_slots.push(slot);
        } else {
            self.validation_observer
                .record_violation(FrameSimViolation::StateWriteOutsideDeploy);
        }
    }

    /// EIP-8141 validation-trace state-creation check for `CREATE`/`CREATE2`
    /// (mempool simulation only). Contract creation is a state write permitted
    /// only inside the deploy frame.
    pub fn validation_check_create(&mut self) {
        use crate::validation_observer::FrameSimViolation;
        if self.validation_observer.in_canonical_pay_frame() {
            return;
        }
        if !self.validation_observer.in_deploy_frame() {
            self.validation_observer
                .record_violation(FrameSimViolation::StateWriteOutsideDeploy);
        }
    }

    /// EIP-8141 validation-trace `CALL*`/`EXTCODE*` target check (mempool
    /// simulation only).
    ///
    /// The target must be an existing account or a precompile and must NOT be
    /// EIP-7702-delegated, except the sender running its own default code (the
    /// sender is exempt — its existence is a transaction precondition and it may
    /// have no code). `is_delegation_7702` is the flag already computed by
    /// `eip7702_get_code` in the CALL-family handlers, threaded in to avoid a
    /// second delegation resolution (and the `&mut VM` / `&mut db` borrow
    /// conflict a dispatch-loop stack-peek would create).
    pub fn validation_check_call_target(
        &mut self,
        target: Address,
        is_delegation_7702: bool,
    ) -> Result<(), VMError> {
        use crate::validation_observer::FrameSimViolation;
        if self.validation_observer.in_canonical_pay_frame() {
            return Ok(());
        }
        // The sender is always a legitimate target (its existence is a tx
        // precondition; it may legitimately have no code).
        if target == self.validation_observer.sender {
            return Ok(());
        }
        // A delegated target is disallowed in validation.
        if is_delegation_7702 {
            self.validation_observer
                .record_violation(FrameSimViolation::CallToNonexistentOrDelegated(target));
            return Ok(());
        }
        // Precompiles are always valid targets.
        if precompiles::is_precompile(&target, self.env.config.fork, self.vm_type) {
            return Ok(());
        }
        // Otherwise the target must be an existing (non-empty) account.
        if self.db.get_account(target)?.is_empty() {
            self.validation_observer
                .record_violation(FrameSimViolation::CallToNonexistentOrDelegated(target));
        }
        Ok(())
    }

    /// EIP-8141 validation-trace `EXTCODE*` target check (mempool simulation
    /// only). Like [`VM::validation_check_call_target`], but resolves the
    /// EIP-7702 delegation flag itself (the EXTCODE handlers do not call
    /// `eip7702_get_code`). The `substate.add_accessed_address` warming the
    /// EXTCODE gas already performed has happened; resolving here only follows a
    /// delegation indicator to read its flag, mirroring the CALL-family path.
    pub fn validation_check_extcode_target(&mut self, target: Address) -> Result<(), VMError> {
        if self.validation_observer.in_canonical_pay_frame()
            || target == self.validation_observer.sender
        {
            return Ok(());
        }
        let (is_delegation_7702, _access_cost, _code_address, _bytecode) =
            crate::utils::eip7702_get_code(
                self.db,
                &mut self.substate,
                target,
                self.env.config.fork,
            )?;
        self.validation_check_call_target(target, is_delegation_7702)
    }

    /// Keeps, for the access list built from this execution, the account or the storage slot
    /// `opcode` names: the operand on top of the stack, or the second one for a call. Runs
    /// before the opcode, so it holds what an opcode that then fails was about to access, out
    /// of gas for a cold access included, with the opcodes and the operand counts that
    /// go-ethereum's access-list tracer looks at.
    #[cold]
    #[inline(never)]
    fn keep_opcode_access(&mut self, opcode: u8) {
        let Some(kept) = self.substate.kept_accesses.as_deref_mut() else {
            return;
        };
        let frame = &self.current_call_frame;
        match Opcode::from(opcode) {
            Opcode::SLOAD | Opcode::SSTORE => {
                if let Ok(&[key]) = frame.stack.peek() {
                    kept.slots.insert((frame.to, u256_to_h256(key)));
                }
            }
            Opcode::BALANCE
            | Opcode::EXTCODESIZE
            | Opcode::EXTCODECOPY
            | Opcode::EXTCODEHASH
            | Opcode::SELFDESTRUCT => {
                if let Ok(&[address]) = frame.stack.peek() {
                    kept.addresses.insert(word_to_address(address));
                }
            }
            Opcode::CALL | Opcode::CALLCODE | Opcode::DELEGATECALL | Opcode::STATICCALL => {
                if let Ok(&[_, address, _, _, _]) = frame.stack.peek() {
                    kept.addresses.insert(word_to_address(address));
                }
            }
            _ => {}
        }
    }

    /// Struct-log pre-step capture, split out of the interpreter loop and kept
    /// cold + non-inlined so the hot dispatch loop stays small (this code is
    /// only reached when a struct-log tracer is active). Returns `gas_before` and the
    /// EIP-8037 `state_gas_spill` before the step, which `trace_post_step` needs.
    #[cold]
    #[inline(never)]
    fn trace_pre_step(&mut self, opcode: u8, pc_of_current_op: usize) -> (u64, u64) {
        #[expect(
            clippy::as_conversions,
            reason = "gas_remaining is i64; clamp to 0 before converting to u64"
        )]
        let gas_before = self.current_call_frame.gas_remaining.max(0) as u64;
        // A frame without code runs only the padding's implicit STOP. geth never
        // starts its interpreter for such a frame, so it traces no step; neither
        // do we.
        if self.current_call_frame.bytecode.is_empty() {
            self.opcode_tracer.skip_step();
            return (gas_before, self.state_gas_spill);
        }
        #[expect(
            clippy::as_conversions,
            reason = "call depth bounded by STACK_LIMIT=1024, fits in u32"
        )]
        let depth = (self.call_frames.len() as u32).saturating_add(1);
        let refund = self.substate.refunded_gas;
        let stack_view = self.collect_stack_for_trace();
        let mem_view = self.collect_memory_for_trace();
        // mem_size always reflects actual memory size, regardless of enable_memory.
        #[expect(
            clippy::as_conversions,
            reason = "memory size is bounded by gas; fits in u64"
        )]
        let mem_size_for_trace = self.current_call_frame.memory.len() as u64;
        let storage_kv = self.read_storage_for_trace(opcode);
        let return_data = if self.opcode_tracer.cfg.enable_return_data {
            self.current_call_frame.sub_return_data.clone().into_bytes()
        } else {
            Bytes::new()
        };
        #[expect(
            clippy::as_conversions,
            reason = "pc is usize, fits in u64 on supported targets"
        )]
        let pc_u64 = pc_of_current_op as u64;
        self.opcode_tracer.pre_step_capture(
            pc_u64,
            opcode,
            gas_before,
            depth,
            refund,
            &stack_view,
            &mem_view,
            mem_size_for_trace,
            &return_data,
            storage_kv,
        );
        (gas_before, self.state_gas_spill)
    }

    /// Struct-log post-step: patch gas_cost, refund-after-op, and error into the
    /// buffered entry. Cold + non-inlined for the same reason as `trace_pre_step`.
    #[cold]
    #[inline(never)]
    fn trace_post_step(
        &mut self,
        gas_before_op: u64,
        state_gas_spill_before_op: u64,
        error: &OnceCell<VMError>,
    ) {
        #[expect(
            clippy::as_conversions,
            reason = "gas_remaining is i64; clamp to 0 before converting to u64"
        )]
        let gas_after = self.current_call_frame.gas_remaining.max(0) as u64;
        // Prefer the explicit opcode-overhead cost written by CALL/CREATE handlers;
        // fall back to the gas diff for all other opcodes.
        //
        // The step reports the execution gas the opcode charged, without EIP-8037 state gas.
        // State gas can still move gas left during the step: a charge the reservoir cannot
        // cover spills into gas left, and a refund pays that spill back first, so an SSTORE
        // restoring a slot created earlier in the transaction leaves more gas than it found.
        // `state_gas_spill` moves by exactly those amounts, so adding it back on both sides
        // leaves the execution gas. Before Amsterdam it never moves.
        let gas_cost = self
            .opcode_tracer
            .last_opcode_gas_cost
            .take()
            .unwrap_or_else(|| {
                gas_before_op
                    .saturating_add(state_gas_spill_before_op)
                    .saturating_sub(gas_after.saturating_add(self.state_gas_spill))
            });
        // refund-after-op matches geth's structLogger timing: for SSTORE and
        // (pre-London) SELFDESTRUCT, the refund counter shown is the value
        // *after* the opcode's accounting applied.
        let refund_after = self.substate.refunded_gas;
        let err_str = error.get().map(|e| e.to_string());
        self.opcode_tracer
            .finalize_step(gas_cost, refund_after, err_str.as_deref());
    }

    /// Returns `true` if any `Rc` or `Weak` clone of `self.current_call_frame.memory.buffer`
    /// exists outside `self`.
    ///
    /// Taking `&mut self` guarantees no other reference to `self` can exist while the caller runs
    /// (preventing a callback from cloning `self.current_call_frame.memory` after this check).
    /// Because `Rc::strong_count` and `Rc::weak_count` cannot be forged in safe Rust, returning
    /// `false` proves no external callback can hold a handle to the backing buffer or mutate it
    /// while a slice is borrowed — allowing zero-copy `KECCAK256` on zkVM guests and normal custom
    /// providers without extra scratch allocations.
    #[inline]
    pub(crate) fn has_external_memory_clones(&mut self) -> bool {
        let buffer = std::rc::Rc::clone(&self.current_call_frame.memory.buffer);
        // Subtract 1 for the local `buffer` clone we just created to avoid holding an active
        // borrow into `self.current_call_frame` while scanning frames.
        self.has_external_memory_clones_for_buffer(&buffer, 1)
    }

    /// Returns `true` if any `Rc` or `Weak` clone of `buffer` exists outside `self` (plus
    /// `extra_owned` uniquely owned local handles held by the caller).
    ///
    /// Taking `&mut self` guarantees no other `&VM` or `&mut VM` reference exists while the caller
    /// runs, so no callback can clone a frame's `Memory` after this check returns `false`.
    #[inline]
    fn has_external_memory_clones_for_buffer(
        &mut self,
        buffer: &std::rc::Rc<core::cell::RefCell<Vec<u8>>>,
        extra_owned: usize,
    ) -> bool {
        use std::rc::Rc;
        if Rc::weak_count(buffer) != 0 {
            return true;
        }
        let mut owned = extra_owned;
        let mut count_frame = |frame: &CallFrame| {
            if Rc::ptr_eq(&frame.memory.buffer, buffer) {
                owned = owned.saturating_add(1);
            }
            if let CallData::CallerMemory(view) = &frame.calldata
                && Rc::ptr_eq(&view.buffer, buffer)
            {
                owned = owned.saturating_add(1);
            }
        };
        count_frame(&self.current_call_frame);
        for frame in &self.call_frames {
            count_frame(frame);
        }
        Rc::strong_count(buffer) != owned
    }

    /// Exclusive-borrow (`&mut self`) entry point used by EVM `CALL`/`STATICCALL`/`DELEGATECALL`
    /// precompile dispatch.
    ///
    /// Taking `calldata` by value alongside `&mut self` proves at compile time that no callback
    /// can share `calldata` via an outer `Rc` or reentrantly borrow `&VM` and clone `Memory`. When
    /// no external `Memory` clone exists (covering all zkVM guests and normal EVM execution),
    /// precompiles execute directly from caller memory with zero scratch allocation. When an
    /// external clone does exist, delegates to [`Self::execute_precompile`] to capture caller
    /// memory before any callback runs.
    pub(crate) fn execute_precompile_exclusive(
        &mut self,
        code_address: Address,
        calldata: CallData,
        gas_limit: u64,
        gas_remaining: &mut u64,
    ) -> Result<ContextResult, VMError> {
        let precompile_address = self.effective_precompile_address(code_address);
        if precompile_address == precompiles::IDENTITY.address
            && let CallData::Owned(bytes) = calldata
        {
            let output = precompiles::identity_with_output(bytes.len(), gas_remaining, || bytes);
            return Self::handle_precompile_result(output, gas_limit, *gas_remaining);
        }
        let is_execute = self.env.config.fork >= Fork::LStar
            && precompile_address == precompiles::EXECUTE.address;

        let cache_maybe_eligible = !is_execute
            && precompiles::is_table_precompile(precompile_address)
            && precompiles::precompile_cache_eligible_input(precompile_address, calldata.len());

        // O(1) callback-free fast paths (`Owned`, `IDENTITY`, and cache-ineligible native calls
        // that invoke neither `Database::precompile_cache()` nor custom `Crypto`) OR
        // exclusive-borrow zero-copy when no external `Memory` clone exists. Note:
        // `(dyn Crypto)::is_native_keccak256()` is a sealed inherent pointer-identity check
        // against the process-wide `NativeCrypto` singleton — it runs zero user code and returns
        // `true` iff `self.crypto` is `NativeCrypto`. Checking
        // `has_external_memory_clones_for_buffer` when a callback may run guarantees neither
        // `Database::precompile_cache()` nor a custom provider can mutate/truncate a retained
        // clone before `calldata` is captured; in normal execution no external clone exists so
        // this stays zero-copy with no scratch allocation.
        let can_zero_copy = match &calldata {
            CallData::Owned(_) => true,
            CallData::CallerMemory(_)
                if precompile_address == precompiles::IDENTITY.address
                    || (self.crypto.is_native_keccak256()
                        && !is_execute
                        && !cache_maybe_eligible) =>
            {
                true
            }
            CallData::CallerMemory(view) => {
                // `calldata` is owned by value on our stack (+1 strong ref to `view.buffer`).
                !self.has_external_memory_clones_for_buffer(&view.buffer, 1)
            }
        };
        if can_zero_copy {
            let precompile_cache = if !cache_maybe_eligible {
                None
            } else {
                self.db.store.precompile_cache()
            };
            let output = calldata.with_slice(|input| {
                precompiles::execute_precompile(
                    precompile_address,
                    input,
                    gas_remaining,
                    self.env.config.fork,
                    precompile_cache,
                    self.crypto,
                    self.stateless_validator,
                )
            })?;
            return Self::handle_precompile_result(output, gas_limit, *gas_remaining);
        }

        self.execute_precompile(code_address, &calldata, gas_limit, gas_remaining)
    }

    /// Executes the precompile at `code_address` (a relocation destination resolves to the
    /// precompile it hosts) and handles the output that it returns, generating a report.
    /// The precompile reads `calldata` in place, even when it is a range of caller memory.
    pub fn execute_precompile(
        &self,
        code_address: Address,
        calldata: &CallData,
        gas_limit: u64,
        gas_remaining: &mut u64,
    ) -> Result<ContextResult, VMError> {
        let precompile_address = self.effective_precompile_address(code_address);
        if precompile_address == precompiles::IDENTITY.address
            && let CallData::Owned(bytes) = calldata
        {
            let output =
                precompiles::identity_with_output(bytes.len(), gas_remaining, || bytes.clone());
            return Self::handle_precompile_result(output, gas_limit, *gas_remaining);
        }
        let is_execute = self.env.config.fork >= Fork::LStar
            && precompile_address == precompiles::EXECUTE.address;

        // Fast O(1) zero-copy paths that never invoke any user callback before or during
        // `CallData::CallerMemory` capture:
        // 1. Owned calldata (not backed by caller `Memory`).
        // 2. Callback-free `IDENTITY` precompile (no `Database::precompile_cache`, no `Crypto`).
        // 3. Cache-ineligible calls on the sealed `NativeCrypto` singleton (`is_native_keccak256()`
        //    is an inherent pointer-identity check on `dyn Crypto + '_` that runs zero user code).
        let len = calldata.len();
        let cache_maybe_eligible = !is_execute
            && precompiles::is_table_precompile(precompile_address)
            && precompiles::precompile_cache_eligible_input(precompile_address, len);
        if !matches!(calldata, CallData::CallerMemory(_))
            || precompile_address == precompiles::IDENTITY.address
            || (self.crypto.is_native_keccak256() && !is_execute && !cache_maybe_eligible)
        {
            let precompile_cache = if !cache_maybe_eligible {
                None
            } else {
                self.db.store.precompile_cache()
            };
            let output = calldata.with_slice(|input| {
                precompiles::execute_precompile(
                    precompile_address,
                    input,
                    gas_remaining,
                    self.env.config.fork,
                    precompile_cache,
                    self.crypto,
                    self.stateless_validator,
                )
            })?;
            return Self::handle_precompile_result(output, gas_limit, *gas_remaining);
        }

        // Remaining cases are `CallData::CallerMemory` where a callback (`StatelessValidator`,
        // `Database::precompile_cache`, `Crypto::is_native_crypto`, or a custom `Crypto` backend)
        // may run. Because `execute_precompile` takes `&self`, a callback could hold an externally
        // retained `Memory` clone or reentrantly borrow `&VM` and clone `Memory`, so ALWAYS capture
        // or decode the caller-memory bytes FIRST (with zero callbacks) and release the
        // `CallData::CallerMemory` borrow BEFORE invoking any callback.
        if is_execute {
            let output = match self.stateless_validator {
                None => Err(VMError::from(InternalError::Custom(
                    "EXECUTE precompile requires a StatelessValidator but none was provided"
                        .to_string(),
                ))),
                Some(validator) => match calldata.with_slice(|src| {
                    crate::execute_precompile::decode_and_charge(src, gas_remaining)
                })? {
                    Ok(decoded) => crate::execute_precompile::verify_decoded(validator, &decoded),
                    Err(err) => Err(err),
                },
            };
            return Self::handle_precompile_result(output, gas_limit, *gas_remaining);
        }

        // Large (`> PRECOMPILE_CACHE_MAX_INPUT_BYTES`, hence `!cache_maybe_eligible`) BLS12
        // `G1MSM`/`G2MSM`/`PAIRING_CHECK` calls already decode into owned coordinates/pairs before
        // invoking `Crypto`: decode directly under the caller-memory borrow (zero callbacks),
        // release it, and evaluate on the owned pairs with zero raw-byte scratch allocation.
        if !cache_maybe_eligible
            && (precompile_address == precompiles::BLS12_G1MSM.address
                || precompile_address == precompiles::BLS12_G2MSM.address
                || precompile_address == precompiles::BLS12_PAIRING_CHECK.address)
        {
            #[cfg(feature = "perf_opcode_timings")]
            let precompile_time_start = std::time::Instant::now();

            let output = if precompile_address == precompiles::BLS12_G1MSM.address {
                match calldata
                    .with_slice(|src| precompiles::decode_bls12_g1msm(src, gas_remaining))?
                {
                    Ok(pairs) => precompiles::eval_bls12_g1msm(&pairs, self.crypto),
                    Err(err) => Err(err),
                }
            } else if precompile_address == precompiles::BLS12_G2MSM.address {
                match calldata
                    .with_slice(|src| precompiles::decode_bls12_g2msm(src, gas_remaining))?
                {
                    Ok(pairs) => precompiles::eval_bls12_g2msm(&pairs, self.crypto),
                    Err(err) => Err(err),
                }
            } else {
                match calldata
                    .with_slice(|src| precompiles::decode_bls12_pairing_check(src, gas_remaining))?
                {
                    Ok(pairs) => precompiles::eval_bls12_pairing_check(&pairs, self.crypto),
                    Err(err) => Err(err),
                }
            };

            #[cfg(feature = "perf_opcode_timings")]
            {
                let time = precompile_time_start.elapsed();
                let mut timings = crate::timings::PRECOMPILES_TIMINGS
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                timings.update(precompile_address, time);
            }

            return Self::handle_precompile_result(output, gas_limit, *gas_remaining);
        }

        // Pure-Rust pre-check (zero callbacks): opt into the borrowed path (with `cache = None`)
        // ONLY for invalid addresses, callback-free `IDENTITY`, and known precompiles that fail
        // length, MODEXP header, or gas validation (or exit early without invoking `Crypto`). Any
        // unknown/future table entry defaults to snapshotting `Some(len)` so callbacks never run
        // before capture or under a live caller-memory borrow.
        let avail_gas = *gas_remaining;
        let snapshot_len = if !precompiles::is_table_precompile(precompile_address) {
            None
        } else {
            match precompile_address {
                a if a == precompiles::IDENTITY.address => None,
                a if a == precompiles::SHA2_256.address => crate::gas_cost::sha2_256(len)
                    .ok()
                    .filter(|&c| c <= avail_gas)
                    .map(|_| len),
                a if a == precompiles::RIPEMD_160.address => crate::gas_cost::ripemd_160(len)
                    .ok()
                    .filter(|&c| c <= avail_gas)
                    .map(|_| len),
                a if a == precompiles::MODEXP.address => calldata.with_slice(|src| {
                    precompiles::modexp_snapshot_len(src, avail_gas, self.env.config.fork)
                })?,
                a if a == precompiles::ECPAIRING.address => (len.is_multiple_of(192)
                    && crate::gas_cost::ecpairing(len / 192).is_ok_and(|c| c <= avail_gas))
                .then_some(len),
                a if a == precompiles::BLAKE2F.address => {
                    if len == 213 {
                        let rounds = calldata.with_slice(|src| {
                            src.first_chunk::<4>().map(|b| u32::from_be_bytes(*b))
                        })?;
                        rounds.filter(|&r| u64::from(r) <= avail_gas).map(|_| len)
                    } else {
                        None
                    }
                }
                a if a == precompiles::POINT_EVALUATION.address => (len == 192
                    && crate::gas_cost::POINT_EVALUATION_COST <= avail_gas)
                    .then_some(len),
                a if a == precompiles::P256VERIFY.address => {
                    (len == 160 && crate::gas_cost::P256_VERIFY_COST <= avail_gas).then_some(len)
                }
                a if a == precompiles::ECRECOVER.address => {
                    (crate::gas_cost::ECRECOVER_COST <= avail_gas).then_some(len.min(128))
                }
                a if a == precompiles::ECADD.address => {
                    (crate::gas_cost::ECADD_COST <= avail_gas).then_some(len.min(128))
                }
                a if a == precompiles::ECMUL.address => {
                    (crate::gas_cost::ECMUL_COST <= avail_gas).then_some(len.min(96))
                }
                a if a == precompiles::BLS12_G1ADD.address => (len == 256
                    && crate::gas_cost::BLS12_381_G1ADD_COST <= avail_gas)
                    .then_some(len),
                a if a == precompiles::BLS12_G2ADD.address => (len == 512
                    && crate::gas_cost::BLS12_381_G2ADD_COST <= avail_gas)
                    .then_some(len),
                a if a == precompiles::BLS12_G1MSM.address => (len > 0
                    && len.is_multiple_of(160)
                    && crate::gas_cost::bls12_msm(
                        len / 160,
                        &crate::gas_cost::BLS12_381_G1_K_DISCOUNT,
                        crate::gas_cost::G1_MUL_COST,
                    )
                    .is_ok_and(|c| c <= avail_gas))
                .then_some(len),
                a if a == precompiles::BLS12_G2MSM.address => (len > 0
                    && len.is_multiple_of(288)
                    && crate::gas_cost::bls12_msm(
                        len / 288,
                        &crate::gas_cost::BLS12_381_G2_K_DISCOUNT,
                        crate::gas_cost::G2_MUL_COST,
                    )
                    .is_ok_and(|c| c <= avail_gas))
                .then_some(len),
                a if a == precompiles::BLS12_PAIRING_CHECK.address => (len > 0
                    && len.is_multiple_of(384)
                    && crate::gas_cost::bls12_pairing_check(len / 384)
                        .is_ok_and(|c| c <= avail_gas))
                .then_some(len),
                a if a == precompiles::BLS12_MAP_FP_TO_G1.address => (len == 64
                    && crate::gas_cost::BLS12_381_MAP_FP_TO_G1_COST <= avail_gas)
                    .then_some(len),
                a if a == precompiles::BLS12_MAP_FP2_TO_G2.address => (len == 128
                    && crate::gas_cost::BLS12_381_MAP_FP2_TO_G2_COST <= avail_gas)
                    .then_some(len),
                _ => Some(len),
            }
        };
        let output = if let Some(prefix_len) = snapshot_len {
            // Capture caller memory BEFORE calling `Database::precompile_cache()` or
            // `Crypto::is_native_crypto()` so neither callback can mutate or truncate caller
            // memory before lookup/execution. When `cache_maybe_eligible`, `len <= 4 KiB` so we
            // snapshot the full original input to preserve the exact cache key.
            let copy_len = if cache_maybe_eligible {
                len
            } else {
                prefix_len
            };
            const STACK_BUF_LEN: usize = 256;
            if copy_len <= STACK_BUF_LEN {
                let mut stack_buf = [0u8; STACK_BUF_LEN];
                calldata.with_slice(|src| {
                    if let (Some(dst), Some(prefix)) =
                        (stack_buf.get_mut(..copy_len), src.get(..copy_len))
                    {
                        dst.copy_from_slice(prefix);
                    }
                })?;
                let snapshot = stack_buf.get(..copy_len).unwrap_or(&[]);
                if cache_maybe_eligible {
                    precompiles::execute_precompile(
                        precompile_address,
                        snapshot,
                        gas_remaining,
                        self.env.config.fork,
                        self.db.store.precompile_cache(),
                        self.crypto,
                        self.stateless_validator,
                    )
                } else {
                    precompiles::execute_precompile_with_checked_cache(
                        precompile_address,
                        snapshot,
                        gas_remaining,
                        self.env.config.fork,
                        None,
                        self.crypto,
                        self.stateless_validator,
                    )
                }
            } else {
                struct ScratchRestore<'a> {
                    slot: &'a std::sync::Mutex<Vec<u8>>,
                    buf: Vec<u8>,
                }
                impl Drop for ScratchRestore<'_> {
                    #[inline]
                    fn drop(&mut self) {
                        let guard = match self.slot.try_lock() {
                            Ok(slot) => Some(slot),
                            Err(std::sync::TryLockError::Poisoned(e)) => {
                                self.slot.clear_poison();
                                Some(e.into_inner())
                            }
                            Err(std::sync::TryLockError::WouldBlock) => None,
                        };
                        if let Some(mut slot) = guard
                            && self.buf.capacity() >= slot.capacity()
                        {
                            *slot = core::mem::take(&mut self.buf);
                        }
                    }
                }
                let mut scratch = ScratchRestore {
                    slot: &self.substate.keccak_scratch,
                    buf: match self.substate.keccak_scratch.try_lock() {
                        Ok(mut slot) => core::mem::take(&mut *slot),
                        Err(std::sync::TryLockError::Poisoned(e)) => {
                            self.substate.keccak_scratch.clear_poison();
                            core::mem::take(&mut *e.into_inner())
                        }
                        Err(std::sync::TryLockError::WouldBlock) => Vec::new(),
                    },
                };
                scratch.buf.clear();
                if copy_len > scratch.buf.capacity() && scratch.buf.try_reserve(copy_len).is_err() {
                    scratch.buf.reserve_exact(copy_len);
                }
                calldata.with_slice(|src| {
                    if let Some(prefix) = src.get(..copy_len) {
                        scratch.buf.extend_from_slice(prefix);
                    }
                })?;
                if cache_maybe_eligible {
                    precompiles::execute_precompile(
                        precompile_address,
                        &scratch.buf,
                        gas_remaining,
                        self.env.config.fork,
                        self.db.store.precompile_cache(),
                        self.crypto,
                        self.stateless_validator,
                    )
                } else {
                    precompiles::execute_precompile_with_checked_cache(
                        precompile_address,
                        &scratch.buf,
                        gas_remaining,
                        self.env.config.fork,
                        None,
                        self.crypto,
                        self.stateless_validator,
                    )
                }
            }
        } else {
            // Borrowed callback-free path (invalid address, OOG, bad length, or pure-Rust early
            // exit such as `MODEXP` with `mod_size == 0`): never invokes `precompile_cache()`,
            // `is_native_crypto()`, or any `Crypto` backend.
            calldata.with_slice(|input| {
                precompiles::execute_precompile_with_checked_cache(
                    precompile_address,
                    input,
                    gas_remaining,
                    self.env.config.fork,
                    None,
                    self.crypto,
                    self.stateless_validator,
                )
            })?
        };
        Self::handle_precompile_result(output, gas_limit, *gas_remaining)
    }

    /// True if external transaction is a contract creation
    #[inline(always)]
    pub fn is_create(&self) -> Result<bool, InternalError> {
        Ok(self.current_call_frame.is_create)
    }

    /// Emit every ETH-transfer log that applies to `value` moving `from` → `to`.
    ///
    /// Two independent logs exist and both are emitted when both apply:
    /// * the consensus EIP-7708 log from SYSTEM_ADDRESS, Amsterdam+ only. The EIP
    ///   excludes self-transfers, since no balance changes.
    /// * the informational `eth_simulateV1` traceTransfers log from the
    ///   TRACE_TRANSFER_ADDRESS sentinel. It is fork-independent and includes
    ///   self-transfers, so what a client sees for the flag keeps its shape across
    ///   Amsterdam activation rather than silently emptying out; geth's tracer is
    ///   fork-independent for the same reason.
    ///
    /// `trace_to` is the recipient the trace log names. It differs from `to` only for
    /// CALLCODE, where the value stays with the caller: see
    /// [`VM::add_call_eth_transfer_logs`].
    fn push_eth_transfer_logs(
        &mut self,
        from: Address,
        to: Address,
        trace_to: Address,
        value: U256,
    ) {
        if value.is_zero() {
            return;
        }
        if self.env.config.fork >= Fork::Amsterdam && from != to {
            let log = crate::utils::create_eth_transfer_log(
                ethrex_common::constants::SYSTEM_ADDRESS,
                from,
                to,
                value,
            );
            self.substate.add_log(log);
        }
        if self.env.trace_eth_transfers {
            let log = crate::utils::create_eth_transfer_log(
                crate::constants::TRACE_TRANSFER_ADDRESS,
                from,
                trace_to,
                value,
            );
            self.substate.add_log(log);
        }
    }

    /// Emit the ETH-transfer logs for `value` moving `from` → `to`.
    #[inline]
    pub fn add_eth_transfer_logs(&mut self, from: Address, to: Address, value: U256) {
        self.push_eth_transfer_logs(from, to, to, value);
    }

    /// Message-call variant of [`VM::add_eth_transfer_logs`]. `callcode_target` is
    /// `Some` only for CALLCODE, whose value never leaves the caller: `to` is the
    /// caller itself, which suppresses the consensus log as a self-transfer, while the
    /// trace log still names the callee, as geth's tracer does (its `OnEnter` hook
    /// excludes DELEGATECALL and nothing else).
    #[inline]
    pub fn add_call_eth_transfer_logs(
        &mut self,
        from: Address,
        to: Address,
        callcode_target: Option<Address>,
        value: U256,
    ) {
        self.push_eth_transfer_logs(from, to, callcode_target.unwrap_or(to), value);
    }

    /// Executes without making changes to the cache.
    pub fn stateless_execute(&mut self) -> Result<ExecutionReport, VMError> {
        // Add backup hook to restore state after execution.
        self.enable_backup_hook();
        let report = self.execute()?;
        // Restore cache to the state before execution.
        self.db.undo_last_transaction()?;
        Ok(report)
    }

    /// Runs a closure with `self.hooks` temporarily extracted, unconditionally restoring
    /// `self.hooks` on `Ok`, `Err`, and panic unwind so a panicking hook can never leave
    /// `VmHooks::Empty` installed.
    fn with_hooks<R>(&mut self, f: impl FnOnce(&mut Self, &mut VmHooks) -> R) -> R {
        struct HooksRestoreGuard<'a, 'b> {
            vm: &'a mut VM<'b>,
            hooks: Option<VmHooks>,
        }
        impl Drop for HooksRestoreGuard<'_, '_> {
            fn drop(&mut self) {
                if let Some(hooks) = self.hooks.take() {
                    self.vm.hooks = hooks;
                }
            }
        }

        let hooks = mem::replace(&mut self.hooks, VmHooks::Empty);
        let mut guard = HooksRestoreGuard {
            vm: self,
            hooks: Some(hooks),
        };
        let hooks_ref = guard
            .hooks
            .as_mut()
            .unwrap_or_else(|| unreachable!("hooks guard initialized with Some"));
        f(guard.vm, hooks_ref)
    }

    pub(crate) fn prepare_execution(&mut self) -> Result<(), VMError> {
        match &self.hooks {
            VmHooks::Empty => Ok(()),
            VmHooks::L1 => DefaultHook.prepare_execution(self),
            VmHooks::L1WithBackup(_) | VmHooks::L2(_) => self.with_hooks(|vm, hooks| match hooks {
                VmHooks::L1WithBackup(backup) => DefaultHook
                    .prepare_execution(vm)
                    .and_then(|()| backup.prepare_execution(vm)),
                VmHooks::L2(pair) => pair
                    .0
                    .prepare_execution(vm)
                    .and_then(|()| pair.1.prepare_execution(vm)),
                _ => Ok(()),
            }),
        }
    }

    fn finalize_execution(
        &mut self,
        mut ctx_result: ContextResult,
    ) -> Result<ExecutionReport, VMError> {
        // Run settlement hooks first while `state_journal` is still intact, deferring
        // `BackupHook::finalize_execution` (which clears `state_journal`) until AFTER
        // `tracer.exit_context` so any fallible step in finalization still rolls back completely.
        match &self.hooks {
            VmHooks::Empty => {}
            VmHooks::L1 | VmHooks::L1WithBackup(_) => {
                DefaultHook.finalize_execution(self, &mut ctx_result)?;
            }
            VmHooks::L2(_) => {
                self.with_hooks(|vm, hooks| {
                    if let VmHooks::L2(pair) = hooks {
                        pair.0.finalize_execution(vm, &mut ctx_result)
                    } else {
                        Ok(())
                    }
                })?;
            }
        }

        // Struct-log end-of-tx capture: record final output, gas used, and revert error BEFORE
        // `tracer.exit_context` and `BackupHook::finalize_execution` so any unwind while replacing
        // `opcode_tracer.output` still sees intact call-tracer and state-journal rollback state.
        // gas matches geth's `executionResult.Gas` which is post-refund (`receipt.GasUsed`).
        if self.opcode_tracer.active {
            self.opcode_tracer.output = ctx_result.output.clone().into_bytes();
            self.opcode_tracer.gas_used = ctx_result.gas_spent;
            self.opcode_tracer.error = match ctx_result.result {
                TxResult::Revert(ref err) => Some(err.to_string()),
                _ => None,
            };
        }

        // EIP-8037: `state_gas_used` is already net (signed; credits decrement it
        // inline), so `tx_state_gas = intrinsic_state_gas + state_gas_used` exactly
        // (EELS `fork.py::process_transaction`, which no longer carries a separate
        // tx-level refund channel). Clamp at zero — `state_gas_used` may be negative when
        // inline refunds exceed gross charges.
        let net_state_gas_used: u64 =
            u64::try_from(self.state_gas_used.max(0)).map_err(|_| InternalError::Overflow)?;

        // Final fallible settlement step before infallible report/backup commit.
        self.tracer.exit_context(&ctx_result, true)?;

        // Only include logs if transaction succeeded. When a transaction reverts,
        // no logs should be emitted (including EIP-7708 Transfer logs).
        let logs = if ctx_result.is_success() {
            self.substate.take_logs()
        } else {
            Vec::new()
        };

        let needs_backup_hook = matches!(self.hooks, VmHooks::L1WithBackup(_) | VmHooks::L2(_));
        let report_result = if needs_backup_hook {
            ctx_result.result.clone()
        } else {
            mem::replace(&mut ctx_result.result, TxResult::Success)
        };
        let report = ExecutionReport {
            result: report_result,
            gas_used: ctx_result.gas_used,
            gas_spent: ctx_result.gas_spent,
            gas_refunded: self.substate.refunded_gas,
            state_gas_used: net_state_gas_used,
            output: std::mem::take(&mut ctx_result.output).into_bytes(),
            logs,
            payer_address: None,
            frame_results: None,
        };

        // Run `BackupHook::finalize_execution` (which snapshots `state_journal` into
        // `db.tx_backup` and clears `state_journal`) as the very last step before returning
        // `Ok(report)` so no earlier error or unwind can ever observe a cleared journal. Reset
        // the root frame's journal checkpoint afterward so it never retains nonzero offsets past
        // the cleared journal.
        if needs_backup_hook {
            self.with_hooks(|vm, hooks| match hooks {
                VmHooks::L1WithBackup(backup) => backup.finalize_execution(vm, &mut ctx_result),
                VmHooks::L2(pair) => pair.1.finalize_execution(vm, &mut ctx_result),
                _ => Ok(()),
            })?;
            self.current_call_frame.journal_checkpoint = StateJournalCheckpoint::default();
        }

        Ok(report)
    }

    // ── Struct-log helper methods ─────────────────────────────────────────────

    /// Collects the current stack in bottom-first order for struct-log emission.
    ///
    /// LEVM stack is top-first in memory (`values[offset]` = top), so we reverse
    /// the active slice to produce the bottom-first wire format geth uses.
    /// Returns an empty `Vec` when `cfg.disable_stack` is true.
    pub fn collect_stack_for_trace(&self) -> Vec<U256> {
        if self.opcode_tracer.cfg.disable_stack {
            return Vec::new();
        }
        self.current_call_frame
            .stack
            .as_slice()
            .iter()
            .rev()
            .copied()
            .collect()
    }

    /// Collects the live memory bytes for the current frame.
    ///
    /// Returns an empty `Vec` when `cfg.enable_memory` is false or memory is empty.
    pub fn collect_memory_for_trace(&self) -> Vec<u8> {
        if !self.opcode_tracer.cfg.enable_memory {
            return Vec::new();
        }
        self.current_call_frame.memory.live_bytes()
    }

    /// Pre-reads the storage key/value for the current SLOAD or SSTORE opcode.
    ///
    /// Returns `None` when:
    /// - `cfg.disable_storage` is set, or
    /// - `opcode` is not SLOAD (0x54) or SSTORE (0x55), or
    /// - the stack is empty (guard against underflow before the handler runs), or
    /// - the storage read fails for any reason (including `AccountNotFound` —
    ///   the trace omits the entry rather than emitting an ambiguous zero).
    ///
    /// For SLOAD: key = `stack.top`; value = the *current* stored value read from the DB.
    /// For SSTORE: key = `stack.top`, value = `stack[top-1]` (the new value being written).
    pub fn read_storage_for_trace(&mut self, opcode: u8) -> Option<(H256, H256)> {
        const SLOAD: u8 = 0x54;
        const SSTORE: u8 = 0x55;

        if self.opcode_tracer.cfg.disable_storage {
            return None;
        }
        if opcode != SLOAD && opcode != SSTORE {
            return None;
        }

        // Need at least one element on stack for SLOAD, two for SSTORE.
        let key_u256 = *self.current_call_frame.stack.as_slice().first()?;

        // SLOAD/SSTORE operate on the call's storage context (`to`), not the code's
        // address. Under DELEGATECALL/CALLCODE these differ.
        let addr = self.current_call_frame.to;
        let key = BigEndianHash::from_uint(&key_u256);

        if opcode == SLOAD {
            // Omit the entry on any read failure (incl. account not yet cached);
            // a zero value would be indistinguishable from a legitimate never-written slot.
            let v = self.get_storage_value(addr, key).ok()?;
            let value = BigEndianHash::from_uint(&v);
            Some((key, value))
        } else {
            // SSTORE: need two stack elements (second from top = stack[top-1]).
            let value_u256 = *self.current_call_frame.stack.as_slice().get(1)?;
            let value = BigEndianHash::from_uint(&value_u256);
            Some((key, value))
        }
    }
}

impl Substate {
    /// Initializes the VM substate, mainly adding addresses to the "accessed_addresses" field and the same with storage slots
    pub fn initialize(env: &Environment, tx: &Transaction) -> Result<Substate, VMError> {
        let fork = env.config.fork;

        // Sender, recipient and (EIP-3651) coinbase are warm from the start of the tx
        // [https://www.evm.codes/about#access_list]; they live in `warm_tx_addresses`, not in
        // this set, and neither do precompiles, which are warm by construction (see
        // `is_warm_precompile`). The set keeps access-list and touched addresses (real p99 ~7
        // with the three entry addresses), so a capacity of 8 covers most txs with little waste.
        let mut initial_accessed_addresses =
            AccessedAddresses::with_capacity_and_hasher(8, Default::default());
        // Storage slots are ~98% empty (p95 0, p99 4), so `default()` (alloc-free until first
        // insert) beats pre-sizing, which would tax the common empty case.
        let mut initial_accessed_storage_slots = AccessedStorageSlots::default();

        // Add access lists contents to accessed accounts and accessed storage slots.
        // Iterate by reference (`Address`/`H256` are `Copy`); the old `.clone()` deep-copied
        // the whole `Vec<(Address, Vec<H256>)>` per tx just to read it.
        let mut initial_access_list_addresses = Vec::new();
        for (address, keys) in tx.access_list() {
            initial_accessed_addresses.insert(*address);
            if keys.is_empty() {
                initial_access_list_addresses.push(*address);
            }
            for slot in keys {
                initial_accessed_storage_slots.insert(
                    (*address, *slot),
                    SlotAccess {
                        warm: true,
                        original: None,
                    },
                );
            }
        }

        let mut substate = Substate::from_accesses_with_list(
            fork,
            initial_accessed_addresses,
            initial_accessed_storage_slots,
            initial_access_list_addresses,
        );
        substate.warm_tx_sender_and_coinbase(env.origin, env.coinbase);

        Ok(substate)
    }

    /// Clears all per-transaction entries while retaining bounded buffer capacities so the
    /// allocation can be parked in a per-block pool without retaining unbounded memory from
    /// unusually large transactions.
    #[inline]
    pub(crate) fn clear_for_pool(&mut self) {
        self.journal.clear();
        self.checkpoints.clear();
        if !self.selfdestruct_set.is_empty() {
            self.selfdestruct_set.clear();
        }
        self.warm_tx_addresses = None;
        if !self.accessed_addresses.is_empty() {
            self.accessed_addresses.clear();
        }
        if !self.accessed_storage_slots.is_empty() {
            self.accessed_storage_slots.clear();
        }
        self.has_access_list_slots = false;
        self.tx_originals.clear();
        self.initial_access_list_addresses.clear();
        if !self.created_accounts.is_empty() {
            self.created_accounts.clear();
        }
        self.refunded_gas = 0;
        // Always reset (even when empty) so a store that spilled and reverted all overflow
        // entries clears `TRANSIENT_SPILLED` back to the inline fast path for the next tx.
        self.transient_storage.clear();
        self.transient_journal.clear();
        self.transient_journal_epoch = 0;
        self.logs.clear();
        // Keep `keccak_scratch` capacity across transactions in the block so bump-allocated
        // zkVM guests reuse the single buffer instead of re-allocating per transaction.
        match self.keccak_scratch.get_mut() {
            Ok(buf) => {
                if !buf.is_empty() {
                    buf.clear();
                }
            }
            Err(_) => {
                self.keccak_scratch.clear_poison();
                self.keccak_scratch
                    .get_mut()
                    .unwrap_or_else(|e| e.into_inner())
                    .clear();
            }
        }
        if self.journal.capacity() > 1024
            || self.checkpoints.capacity() > 64
            || self.selfdestruct_set.capacity() > 64
            || self.accessed_addresses.capacity() > 256
            || self.accessed_storage_slots.capacity() > 256
            || self.tx_originals.capacity() > 256
            || self.initial_access_list_addresses.capacity() > 64
            || self.created_accounts.capacity() > 64
            || self.transient_storage.capacity() > 64
            || self.transient_journal.capacity() > 64
            || self.logs.capacity() > 64
        {
            self.shrink_oversized_buffers();
        }
        self.kept_accesses = None;
        self.clean_in_pool = true;
    }

    #[cold]
    #[inline(never)]
    fn shrink_oversized_buffers(&mut self) {
        if self.journal.capacity() > 1024 {
            self.journal.shrink_to(256);
        }
        if self.checkpoints.capacity() > 64 {
            self.checkpoints.shrink_to(16);
        }
        if self.selfdestruct_set.capacity() > 64 {
            self.selfdestruct_set.shrink_to(0);
        }
        if self.accessed_addresses.capacity() > 256 {
            self.accessed_addresses.shrink_to(64);
        }
        if self.accessed_storage_slots.capacity() > 256 {
            self.accessed_storage_slots.shrink_to(64);
        }
        if self.tx_originals.capacity() > 256 {
            self.tx_originals.shrink_to(64);
        }
        if self.initial_access_list_addresses.capacity() > 64 {
            self.initial_access_list_addresses.shrink_to(0);
        }
        if self.created_accounts.capacity() > 64 {
            self.created_accounts.shrink_to(0);
        }
        if self.transient_storage.capacity() > 64 {
            self.transient_storage.shrink_to(0);
        }
        if self.transient_journal.capacity() > 64 {
            self.transient_journal.shrink_to(0);
        }
        if self.logs.capacity() > 64 {
            self.logs.shrink_to(0);
        }
    }

    /// Normalizes hash-table tombstones and bounds all `Substate` buffers before parking a pooled
    /// `Substate` across blocks so one large or reverted transaction cannot pin multi-MiB tables
    /// or scratch buffers in thread-local storage.
    ///
    /// Uses `shrink_to(...)` (which inspects the underlying bucket allocation rather than
    /// tombstone-reduced `capacity()`) so delete-to-empty rollback tables can never bypass the cap.
    pub fn trim_scratch_for_block_pool(&mut self, max_keccak_scratch_bytes: usize) {
        self.selfdestruct_set.clear();
        self.selfdestruct_set.shrink_to(0);
        self.created_accounts.clear();
        self.created_accounts.shrink_to(0);
        self.transient_storage.clear();
        self.transient_storage.shrink_to(0);
        self.accessed_addresses.clear();
        self.accessed_addresses.shrink_to(256);
        self.accessed_storage_slots.clear();
        self.accessed_storage_slots.shrink_to(256);
        self.has_access_list_slots = false;
        self.tx_originals.clear();
        if self.tx_originals.capacity() > 256 {
            self.tx_originals.shrink_to(64);
        }
        self.keccak_scratch.clear_poison();
        let buf = self
            .keccak_scratch
            .get_mut()
            .unwrap_or_else(|e| e.into_inner());
        buf.clear();
        if buf.capacity() > max_keccak_scratch_bytes {
            let _ = core::mem::take(buf);
        }
    }

    /// Resets a pooled `Substate` to the exact initial state produced by [`Substate::initialize`].
    pub(crate) fn reset_for_reuse(&mut self, env: &Environment, tx: &Transaction) {
        if !self.clean_in_pool || self.refunded_gas != 0 {
            self.clear_for_pool();
        } else {
            debug_assert!(self.journal.is_empty());
            debug_assert!(self.checkpoints.is_empty());
            debug_assert!(self.selfdestruct_set.is_empty());
            debug_assert!(self.warm_tx_addresses.is_none());
            debug_assert!(self.accessed_addresses.is_empty());
            debug_assert!(self.accessed_storage_slots.is_empty());
            debug_assert!(!self.has_access_list_slots);
            debug_assert!(self.tx_originals.is_empty());
            debug_assert!(self.initial_access_list_addresses.is_empty());
            debug_assert!(self.created_accounts.is_empty());
            debug_assert!(self.transient_storage.is_empty());
            debug_assert!(self.transient_journal.is_empty());
            debug_assert!(self.logs.is_empty());
            debug_assert!(self.kept_accesses.is_none());
        }
        self.clean_in_pool = false;
        self.fork = env.config.fork;

        self.warm_tx_sender_and_coinbase(env.origin, env.coinbase);
        for (address, keys) in tx.access_list() {
            self.accessed_addresses.insert(*address);
            if keys.is_empty() {
                self.initial_access_list_addresses.push(*address);
            }
            for slot in keys {
                self.accessed_storage_slots.insert(
                    (*address, *slot),
                    SlotAccess {
                        warm: true,
                        original: None,
                    },
                );
                self.has_access_list_slots = true;
            }
        }
    }
}

// Test-support surface for the EIP-8037 state-gas reservoir/clamp-spill unit tests, which live
// in the `ethrex-test` crate (`test/tests/levm/eip8037_reservoir_tests.rs`) per the repo's
// test-location convention but must drive crate-private VM internals. Everything here is
// `#[doc(hidden)]` and exposes only what those tests touch: a fixture-free VM harness plus a
// handful of reservoir accessors. The harness builds the VM via struct literal to sidestep
// `VM::new`'s DB reads (which would pull `ethrex-storage`/`ethrex-blockchain` into levm and form
// a dependency cycle), keeping the two-pool arithmetic isolated.
#[doc(hidden)]
impl<'a> VM<'a> {
    /// Gas budget seeded into the harness top frame; large enough that spills never run it OOG.
    pub const STATE_GAS_HARNESS_FRAME_GAS: u64 = 1_000_000;

    /// Builds a fixture-free VM on `fork` with a single top frame and the given starting
    /// `state_gas_reservoir`. `db`/`tx`/`crypto` are borrowed for the VM's lifetime but never
    /// read (the frame is built directly, so no account/storage/code loads occur).
    pub fn new_state_gas_harness(
        fork: Fork,
        db: &'a mut GeneralizedDatabase,
        tx: &'a Transaction,
        crypto: &'a dyn Crypto,
        state_gas_reservoir: u64,
    ) -> VM<'a> {
        let env = Environment {
            config: crate::environment::EVMConfig::new(
                fork,
                crate::environment::EVMConfig::canonical_values(fork),
            ),
            gas_limit: Self::STATE_GAS_HARNESS_FRAME_GAS,
            block_gas_limit: Self::STATE_GAS_HARNESS_FRAME_GAS,
            ..Default::default()
        };
        let current_call_frame = CallFrame::new(
            Address::default(),
            Address::default(),
            Address::default(),
            Code::default(),
            U256::zero(),
            CallData::default(),
            false,
            Self::STATE_GAS_HARNESS_FRAME_GAS,
            0,
            true,
            false,
            0,
            0,
            Stack::default(),
            Memory::default(),
        );
        let tx_epoch = db.begin_tx();
        VM {
            call_frames: Vec::new(),
            current_call_frame,
            env,
            validate_base_fee: true,
            substate: Substate::default(),
            state_journal: StateJournal::default(),
            db,
            tx_epoch,
            tx,
            hooks: VmHooks::Empty,
            cached_min_gas_used: None,
            tracer: LevmCallTracer::disabled(),
            opcode_tracer: LevmOpcodeTracer::disabled(),
            debug_mode: DebugMode::disabled(),
            stack_pool: Vec::new(),
            initcode_pool: Vec::new(),
            vm_type: VMType::L1,
            preserve_top_level_backup: false,
            root_revert_refunded_gas: None,
            state_gas_used: 0,
            state_gas_reservoir,
            state_gas_reservoir_initial: state_gas_reservoir,
            state_gas_spill: 0,
            cost_per_state_byte: 0,
            state_gas_new_account: 0,
            state_gas_storage_set: 0,
            state_gas_auth_base: 0,
            intrinsic_state_gas: 0,
            value_new_account_charged: false,
            prep_baseline_state_gas: 0,
            prep_baseline_reservoir: 0,
            prep_baseline_state_gas_spill: 0,
            prep_region_backup_marker: PrepareRegionBackupMarker::default(),
            pending_prep_oog: false,
            opcode_table: VM::build_opcode_table(fork),
            crypto,
            stateless_validator: None,
            validation_observer: ValidationObserver::disabled(),
            frame_tx_context: None,
            cancel_check: None,
            cancel_atomic: None,
            speculative: false,
            pre_floor_gas_used: None,
            #[cfg(all(
                feature = "nightly-tco",
                not(feature = "perf_opcode_timings"),
                not(target_os = "zkvm"),
                any(target_arch = "x86_64", target_arch = "aarch64")
            ))]
            tco_cache: TcoSlotCache::default(),
        }
    }

    /// Reverts the active substate backup checkpoint, rolling back tx-local warmth and
    /// tx-start original flags on unified [`crate::account::SlotEntry`] records in `self.db`
    /// as well as any fallback entries in `self.substate.accessed_storage_slots`.
    #[inline]
    pub fn revert_substate_backup(&mut self) {
        self.substate.revert_backup_with_db(self.db, self.tx_epoch);
    }

    /// Returns whether `(address, key)` is currently EIP-2929 warm in this transaction
    /// without mutating warmth (used by Amsterdam+ `SSTORE` pre-gate).
    #[inline]
    pub fn is_storage_slot_accessed(&self, address: &Address, key: &H256) -> bool {
        if let Some(acc) = self.db.current_accounts_state.get(address)
            && let Some(entry) = acc.storage.get_entry(key)
            && entry.is_warm(self.tx_epoch)
        {
            return true;
        }
        self.substate.has_access_list_slots && self.substate.is_slot_accessed(address, key)
    }

    /// Builds an EIP-2930 access list of every address and storage slot this tx accessed:
    /// the `Substate` entries (see [`Substate::make_access_list`]) and the storage slots warmed
    /// in unified [`crate::account::SlotEntry`] records. Accesses a revert undid, those to an
    /// address warm from the start of the tx and those that failed are listed only after
    /// [`Self::keep_accesses_for_access_list`]. A key-less address is left out when it is the
    /// sender, the recipient or created contract, or one of this VM's precompiles, as
    /// `address_is_precompile` holds them: for its VM type and fork, and with the state
    /// override's relocations and removals. Before the tx runs, this is its own access list
    /// with those left out.
    pub fn make_access_list(&self) -> Vec<AccessListEntry> {
        let mut entries = BTreeMap::<Address, BTreeSet<H256>>::new();
        let tx_epoch = self.tx_epoch;
        for (&address, account) in &self.db.current_accounts_state {
            for (&key, entry) in &account.storage.entries {
                if entry.is_warm(tx_epoch) {
                    entries.entry(address).or_default().insert(key);
                }
            }
        }
        self.substate
            .access_list_with(entries, |address| self.address_is_precompile(address))
    }

    /// Keeps, for [`Self::make_access_list`], every account and storage slot the execution
    /// names, those the accessed set does not hold at its end included: a revert made them cold
    /// again, inside the transaction or of all of it, they were warm from its start, or the
    /// opcode failed before the access. An access list built from the execution needs them,
    /// while no other execution does, so they are kept only from this call on, apart from the
    /// warmth that gas depends on and from the block access list, by an execution that takes
    /// the canonical dispatch loop.
    pub fn keep_accesses_for_access_list(&mut self) {
        self.substate.clean_in_pool = false;
        self.substate.kept_accesses = Some(Box::default());
    }

    /// Returns true if an optional cooperative cancellation callback or atomic flag has fired.
    /// On the atomic path, also updates the optional progress heartbeat periodically so long
    /// non-bytecode work (such as EIP-7702 authorization loops) never looks stalled.
    #[inline(always)]
    pub(crate) fn is_cancelled(&self) -> bool {
        self.cancel_atomic.is_some_and(|a| a.poll_with_progress())
            || self.cancel_check.is_some_and(|check| check())
    }

    pub fn state_gas_reservoir(&self) -> u64 {
        self.state_gas_reservoir
    }
    pub fn state_gas_used(&self) -> i64 {
        self.state_gas_used
    }
    pub fn state_gas_spill(&self) -> u64 {
        self.state_gas_spill
    }
    pub fn state_gas_new_account(&self) -> u64 {
        self.state_gas_new_account
    }
    pub fn set_state_gas_new_account(&mut self, v: u64) {
        self.state_gas_new_account = v;
    }
    /// Seeds the post-intrinsic baseline (mirrors `add_intrinsic_gas`): both the VM-level
    /// `state_gas_used` and the top frame's entry snapshot.
    pub fn seed_state_gas_baseline(&mut self, used: i64) {
        self.state_gas_used = used;
        self.current_call_frame.state_gas_used_at_entry = used;
    }
    pub fn frame_state_gas_used_at_entry(&self) -> i64 {
        self.current_call_frame.state_gas_used_at_entry
    }
    pub fn frame_gas_remaining(&self) -> i64 {
        self.current_call_frame.gas_remaining
    }
    pub fn set_frame_gas_remaining(&mut self, v: i64) {
        self.current_call_frame.gas_remaining = v;
    }
    pub fn frame_state_gas_spilled(&self) -> u64 {
        self.current_call_frame.frame_state_gas_spilled
    }
}

#[cfg(test)]
mod substate_pool_tests {
    use super::*;
    use ethrex_common::types::{EIP2930Transaction, TxKind};

    #[test]
    fn substate_reset_for_reuse_matches_fresh_initialize() -> Result<(), VMError> {
        let env = Environment {
            origin: Address::from_low_u64_be(0x1111),
            coinbase: Address::from_low_u64_be(0x2222),
            config: crate::EVMConfig {
                fork: Fork::Osaka,
                ..Default::default()
            },
            ..Default::default()
        };

        let access_addr_empty = Address::from_low_u64_be(0x3333);
        let access_addr_slots = Address::from_low_u64_be(0x4444);
        let slot1 = H256::from_low_u64_be(0xAA);
        let slot2 = H256::from_low_u64_be(0xBB);

        let tx = Transaction::EIP2930Transaction(EIP2930Transaction {
            to: TxKind::Call(Address::from_low_u64_be(0x5555)),
            access_list: vec![
                (access_addr_empty, vec![]),
                (access_addr_slots, vec![slot1, slot2]),
            ],
            ..Default::default()
        });

        let fresh = Substate::initialize(&env, &tx)?;

        // Dirty an existing substate with every kind of mutation before resetting.
        let mut pooled = Substate::initialize(&env, &tx)?;
        pooled.push_backup();
        pooled.add_selfdestruct(Address::from_low_u64_be(0x9999));
        pooled.add_accessed_address(Address::from_low_u64_be(0x8888));
        pooled.add_accessed_slot(
            Address::from_low_u64_be(0x8888),
            H256::from_low_u64_be(0x77),
        );
        pooled.add_created_account(Address::from_low_u64_be(0x7777));
        pooled.transient_storage.insert(
            (Address::from_low_u64_be(0x8888), U256::from(1u64)),
            U256::from(42u64),
        );
        pooled.add_log(Log {
            address: Address::from_low_u64_be(0x8888),
            topics: vec![],
            data: Bytes::from_static(b"dirty"),
        });
        pooled.refunded_gas = 123_456;

        pooled.reset_for_reuse(&env, &tx);

        assert_eq!(pooled.fork, fresh.fork);
        assert_eq!(pooled.warm_tx_addresses, fresh.warm_tx_addresses);
        assert_eq!(pooled.refunded_gas, 0);
        assert!(pooled.journal.is_empty());
        assert!(pooled.checkpoints.is_empty());
        assert!(pooled.selfdestruct_set.is_empty());
        assert!(pooled.created_accounts.is_empty());
        assert!(pooled.transient_storage.is_empty());
        assert!(pooled.logs.is_empty());
        assert_eq!(
            pooled.initial_access_list_addresses,
            fresh.initial_access_list_addresses
        );
        assert_eq!(
            pooled.accessed_addresses.len(),
            fresh.accessed_addresses.len()
        );
        for a in &fresh.accessed_addresses {
            assert!(pooled.accessed_addresses.contains(a));
        }
        assert_eq!(
            pooled.accessed_storage_slots.len(),
            fresh.accessed_storage_slots.len()
        );
        for (k, v) in &fresh.accessed_storage_slots {
            assert_eq!(
                pooled
                    .accessed_storage_slots
                    .get(k)
                    .map(|pv| (pv.warm, pv.original)),
                Some((v.warm, v.original))
            );
        }
        Ok(())
    }

    #[test]
    #[allow(clippy::arithmetic_side_effects)]
    fn identity_owned_calldata_is_zero_copy_and_preserves_oog() -> Result<(), VMError> {
        use crate::db::gen_db::GeneralizedDatabase;
        use crate::errors::{DatabaseError, PrecompileError};
        use crate::memory::CallData;
        use ethrex_common::types::{ChainConfig, CodeMetadata, Transaction};
        use std::sync::Arc;

        struct EmptyDb;
        impl crate::db::Database for EmptyDb {
            fn get_account_state(
                &self,
                _address: Address,
            ) -> Result<ethrex_common::types::AccountState, DatabaseError> {
                Ok(Default::default())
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
            fn get_chain_config(&self) -> Result<ChainConfig, DatabaseError> {
                Ok(ChainConfig::default())
            }
            fn get_account_code(
                &self,
                _code_hash: H256,
            ) -> Result<ethrex_common::types::Code, DatabaseError> {
                Ok(Default::default())
            }
            fn get_code_metadata(&self, _code_hash: H256) -> Result<CodeMetadata, DatabaseError> {
                Ok(CodeMetadata { length: 0 })
            }
        }

        let mut db = GeneralizedDatabase::new(Arc::new(EmptyDb));
        let env = Environment {
            config: crate::EVMConfig {
                fork: Fork::Osaka,
                ..Default::default()
            },
            ..Default::default()
        };
        let tx = Transaction::EIP2930Transaction(EIP2930Transaction::default());
        let mut vm = VM::new(
            env,
            &mut db,
            &tx,
            LevmCallTracer::disabled(),
            VMType::L1,
            ethrex_crypto::native_crypto(),
            None,
        )?;

        let payload = Bytes::from(vec![0x42u8; 128]);
        let expected_ptr = payload.as_ptr();
        let expected_gas = crate::gas_cost::identity(payload.len())?;

        // Borrowed dispatcher (`execute_precompile`): clones Bytes without copying buffer.
        let mut gas_rem = 10_000u64;
        let borrowed_cd = CallData::Owned(payload.clone());
        let res = vm.execute_precompile(
            precompiles::IDENTITY.address,
            &borrowed_cd,
            10_000,
            &mut gas_rem,
        )?;
        assert!(res.is_success());
        assert_eq!(res.gas_used, expected_gas);
        assert_eq!(gas_rem, 10_000 - expected_gas);
        assert_eq!(res.output.as_slice(), payload.as_ref());
        assert_eq!(res.output.as_slice().as_ptr(), expected_ptr);

        // Exclusive dispatcher (`execute_precompile_exclusive`): moves Bytes directly.
        let mut gas_rem = 10_000u64;
        let owned_cd = CallData::Owned(payload.clone());
        let res = vm.execute_precompile_exclusive(
            precompiles::IDENTITY.address,
            owned_cd,
            10_000,
            &mut gas_rem,
        )?;
        assert!(res.is_success());
        assert_eq!(res.gas_used, expected_gas);
        assert_eq!(gas_rem, 10_000 - expected_gas);
        assert_eq!(res.output.as_slice(), payload.as_ref());
        assert_eq!(res.output.as_slice().as_ptr(), expected_ptr);

        // OOG preserves gas_remaining and returns NotEnoughGas revert with empty output.
        let insufficient = expected_gas - 1;
        let mut gas_rem = insufficient;
        let res = vm.execute_precompile(
            precompiles::IDENTITY.address,
            &borrowed_cd,
            insufficient,
            &mut gas_rem,
        )?;
        assert!(matches!(
            res.result,
            TxResult::Revert(VMError::ExceptionalHalt(ExceptionalHalt::Precompile(
                PrecompileError::NotEnoughGas
            )))
        ));
        assert_eq!(res.gas_used, insufficient);
        assert_eq!(gas_rem, insufficient);
        assert!(res.output.is_empty());

        let mut gas_rem = insufficient;
        let res = vm.execute_precompile_exclusive(
            precompiles::IDENTITY.address,
            CallData::Owned(payload),
            insufficient,
            &mut gas_rem,
        )?;
        assert!(matches!(
            res.result,
            TxResult::Revert(VMError::ExceptionalHalt(ExceptionalHalt::Precompile(
                PrecompileError::NotEnoughGas
            )))
        ));
        assert_eq!(res.gas_used, insufficient);
        assert_eq!(gas_rem, insufficient);
        assert!(res.output.is_empty());

        Ok(())
    }

    #[test]
    fn transient_journal_rollback_across_nested_checkpoints() {
        let addr = Address::from_low_u64_be(0x1234);
        let key1 = U256::from(1u64);
        let key2 = U256::from(2u64);

        let mut sub = Substate::from_accesses(
            Fork::Osaka,
            AccessedAddresses::default(),
            AccessedStorageSlots::default(),
        );

        sub.push_backup();
        sub.set_transient(&addr, &key1, U256::from(100u64));
        assert_eq!(sub.get_transient(&addr, &key1), U256::from(100u64));

        sub.push_backup();
        sub.set_transient(&addr, &key1, U256::from(200u64));
        sub.set_transient(&addr, &key2, U256::from(300u64));
        assert_eq!(sub.get_transient(&addr, &key1), U256::from(200u64));
        assert_eq!(sub.get_transient(&addr, &key2), U256::from(300u64));

        sub.revert_backup();
        assert_eq!(sub.get_transient(&addr, &key1), U256::from(100u64));
        assert_eq!(sub.get_transient(&addr, &key2), U256::zero());

        sub.commit_backup();
        assert!(sub.transient_journal.is_empty());
        assert_eq!(sub.get_transient(&addr, &key1), U256::from(100u64));
    }

    #[test]
    fn transient_journal_clear_transient_storage_reverts() {
        let addr = Address::from_low_u64_be(0xABCD);
        let key = U256::from(42u64);

        let mut sub = Substate::from_accesses(
            Fork::Osaka,
            AccessedAddresses::default(),
            AccessedStorageSlots::default(),
        );
        sub.set_transient(&addr, &key, U256::from(999u64));

        sub.push_backup();
        sub.clear_transient_storage();
        assert_eq!(sub.get_transient(&addr, &key), U256::zero());

        sub.revert_backup();
        assert_eq!(sub.get_transient(&addr, &key), U256::from(999u64));
    }

    #[test]
    fn clear_for_pool_shrinks_oversized_accessed_storage_slots() {
        let mut sub = Substate::from_accesses(
            Fork::Osaka,
            AccessedAddresses::default(),
            AccessedStorageSlots::default(),
        );
        for i in 0..300u64 {
            sub.accessed_storage_slots.insert(
                (Address::from_low_u64_be(i), H256::from_low_u64_be(i)),
                SlotAccess {
                    warm: true,
                    original: None,
                },
            );
        }
        assert!(sub.accessed_storage_slots.capacity() > 256);

        sub.clear_for_pool();
        assert!(sub.accessed_storage_slots.is_empty());
        assert!(sub.accessed_storage_slots.capacity() < 300);
    }

    #[test]
    fn trim_scratch_for_block_pool_drops_oversized_keccak_scratch() {
        let mut sub = Substate::from_accesses(
            Fork::Osaka,
            AccessedAddresses::default(),
            AccessedStorageSlots::default(),
        );
        sub.keccak_scratch
            .get_mut()
            .unwrap_or_else(|e| e.into_inner())
            .reserve(256 * 1024);
        assert!(
            sub.keccak_scratch
                .get_mut()
                .unwrap_or_else(|e| e.into_inner())
                .capacity()
                >= 256 * 1024
        );

        sub.trim_scratch_for_block_pool(64 * 1024);
        assert_eq!(
            sub.keccak_scratch
                .get_mut()
                .unwrap_or_else(|e| e.into_inner())
                .capacity(),
            0
        );

        // Delete-to-empty rollback tables with tombstones must also be shrunk cleanly.
        for i in 0..512u64 {
            sub.transient_storage
                .insert((Address::from_low_u64_be(i), U256::from(i)), U256::one());
            sub.accessed_addresses.insert(Address::from_low_u64_be(i));
        }
        for i in 0..512u64 {
            sub.transient_storage
                .remove(&(Address::from_low_u64_be(i), U256::from(i)));
            sub.accessed_addresses.remove(&Address::from_low_u64_be(i));
        }
        assert!(sub.transient_storage.is_empty());
        assert!(sub.accessed_addresses.is_empty());
        sub.trim_scratch_for_block_pool(64 * 1024);
        assert_eq!(sub.transient_storage.capacity(), 0);
        assert!(sub.accessed_addresses.capacity() < 512);
    }

    #[test]
    fn clear_for_pool_always_clears_subsequent_mutations() {
        let mut sub = Substate::from_accesses(
            Fork::Osaka,
            AccessedAddresses::default(),
            AccessedStorageSlots::default(),
        );
        sub.refunded_gas = 42;
        sub.clear_for_pool();
        assert_eq!(sub.refunded_gas, 0);

        sub.refunded_gas = 99;
        sub.clear_for_pool();
        assert_eq!(sub.refunded_gas, 0);
    }

    #[test]
    fn reset_for_reuse_clears_transient_journal() -> Result<(), VMError> {
        let env = Environment {
            origin: Address::from_low_u64_be(0x1111),
            config: crate::EVMConfig {
                fork: Fork::Osaka,
                ..Default::default()
            },
            ..Default::default()
        };
        let tx = Transaction::EIP2930Transaction(EIP2930Transaction {
            to: TxKind::Call(Address::from_low_u64_be(0x5555)),
            ..Default::default()
        });

        let mut sub = Substate::initialize(&env, &tx)?;
        sub.transient_journal.push((
            (Address::from_low_u64_be(1), U256::from(1u64)),
            Some(U256::from(2u64)),
        ));
        sub.refunded_gas = 42;
        sub.clear_for_pool();
        assert!(sub.transient_journal.is_empty());

        sub.reset_for_reuse(&env, &tx);
        assert!(sub.transient_journal.is_empty());
        assert_eq!(sub.refunded_gas, 0);
        Ok(())
    }
}

/// Transaction-entry warmth kept out of the accessed set, the pooled `call_frames` buffer, and
/// the warm/cold accounting of the CALL family.
#[cfg(test)]
#[allow(
    clippy::as_conversions,
    clippy::indexing_slicing,
    clippy::expect_used,
    clippy::panic
)]
mod tx_entry_warmth_and_call_frame_pool_tests {
    use super::*;
    use crate::call_frame::{MAX_POOLED_CALL_FRAMES, take_pooled_call_frames};
    use crate::constants::SET_CODE_DELEGATION_BYTES;
    use crate::errors::DatabaseError;
    use crate::gas_cost::{
        CALL_POSITIVE_VALUE_STIPEND, CALLCODE_POSITIVE_VALUE_STIPEND, WARM_ADDRESS_ACCESS_COST,
        call_positive_value_cost, cold_account_access_cost,
    };
    use crate::opcode_handlers::{
        OpcodeHandler,
        system::{OpCallCodeHandler, OpCallHandler, OpDelegateCallHandler, OpStaticCallHandler},
    };
    use crate::utils::address_to_word;
    use ethrex_common::evm::calculate_create_address;
    use ethrex_common::types::{Account, ChainConfig, CodeMetadata, EIP2930Transaction, TxKind};
    use std::sync::Arc;

    const ORIGIN: u64 = 0x1100;
    const RECIPIENT: u64 = 0x2200;
    const COINBASE: u64 = 0x3300;
    const OTHER: u64 = 0x4400;
    const LISTED: u64 = 0x5500;
    /// An account whose code is an EIP-7702 delegation to `DELEGATE`.
    const DELEGATED: u64 = 0x6600;
    const DELEGATE: u64 = 0x7700;
    const NEXT_ORIGIN: u64 = 0x8800;
    const NEXT_COINBASE: u64 = 0x9900;
    const GAS: i64 = 1_000_000;

    fn addr(n: u64) -> Address {
        Address::from_low_u64_be(n)
    }

    struct EmptyDb;
    impl crate::db::Database for EmptyDb {
        fn get_account_state(
            &self,
            _address: Address,
        ) -> Result<ethrex_common::types::AccountState, DatabaseError> {
            Ok(Default::default())
        }
        fn get_storage_value(&self, _address: Address, _key: H256) -> Result<U256, DatabaseError> {
            Ok(U256::zero())
        }
        fn get_block_hash(&self, _block_number: u64) -> Result<H256, DatabaseError> {
            Ok(H256::zero())
        }
        fn get_chain_config(&self) -> Result<ChainConfig, DatabaseError> {
            Ok(ChainConfig::default())
        }
        fn get_account_code(&self, _code_hash: H256) -> Result<Code, DatabaseError> {
            Ok(Default::default())
        }
        fn get_code_metadata(&self, _code_hash: H256) -> Result<CodeMetadata, DatabaseError> {
            Ok(CodeMetadata { length: 0 })
        }
    }

    fn environment(fork: Fork) -> Environment {
        Environment {
            origin: addr(ORIGIN),
            coinbase: addr(COINBASE),
            gas_limit: 1_000_000,
            config: crate::environment::EVMConfig::new(
                fork,
                crate::environment::EVMConfig::canonical_values(fork),
            ),
            ..Default::default()
        }
    }

    /// The sender and the recipient hold a balance; `DELEGATED` holds a delegation to
    /// `DELEGATE`, which does not exist. Every other address does not exist either.
    fn database() -> GeneralizedDatabase {
        let one_ether = U256::from(10u64).pow(U256::from(18));
        let delegation: Vec<u8> = SET_CODE_DELEGATION_BYTES
            .into_iter()
            .chain(addr(DELEGATE).0)
            .collect();
        let delegated_code =
            Code::from_bytecode(Bytes::from(delegation), ethrex_crypto::native_crypto());
        let accounts: FxHashMap<Address, Account> = [
            (
                addr(ORIGIN),
                Account::new(one_ether, Code::default(), 0, FxHashMap::default()),
            ),
            (
                addr(RECIPIENT),
                Account::new(one_ether, Code::default(), 0, FxHashMap::default()),
            ),
            (
                addr(DELEGATED),
                Account::new(U256::zero(), delegated_code, 0, FxHashMap::default()),
            ),
        ]
        .into_iter()
        .collect();
        GeneralizedDatabase::new_with_account_state(Arc::new(EmptyDb), accounts)
    }

    fn transaction(to: TxKind, access_list: Vec<(Address, Vec<H256>)>) -> Transaction {
        Transaction::EIP2930Transaction(EIP2930Transaction {
            to,
            access_list,
            gas_limit: 1_000_000,
            ..Default::default()
        })
    }

    fn call_to_recipient() -> Transaction {
        transaction(TxKind::Call(addr(RECIPIENT)), Vec::new())
    }

    fn new_vm<'a>(
        fork: Fork,
        db: &'a mut GeneralizedDatabase,
        tx: &'a Transaction,
    ) -> Result<VM<'a>, VMError> {
        VM::new(
            environment(fork),
            db,
            tx,
            LevmCallTracer::disabled(),
            VMType::L1,
            ethrex_crypto::native_crypto(),
            None,
        )
    }

    /// The buffers a block executor carries from one transaction to the next.
    #[derive(Default)]
    struct Pools {
        stacks: Vec<Stack>,
        memories: Vec<Memory>,
        initcode: Vec<InitcodeBuffer>,
        substate: Option<Substate>,
    }

    impl Pools {
        fn new_vm<'a>(
            &mut self,
            db: &'a mut GeneralizedDatabase,
            tx: &'a Transaction,
        ) -> Result<VM<'a>, VMError> {
            VM::new_pooled_with_substate(
                environment(Fork::Osaka),
                db,
                tx,
                LevmCallTracer::disabled(),
                VMType::L1,
                ethrex_crypto::native_crypto(),
                None,
                &mut self.stacks,
                &mut self.memories,
                &mut self.initcode,
                Some(&mut self.substate),
            )
        }

        fn reclaim(&mut self, vm: VM<'_>) {
            vm.reclaim_into_with_substate(
                &mut self.stacks,
                &mut self.memories,
                &mut self.initcode,
                Some(&mut self.substate),
            );
        }
    }

    /// A sub-call frame of the current frame, sharing its memory buffer and taking its
    /// arguments as a view of that buffer, as `generic_call` builds them.
    fn sub_call_frame(vm: &mut VM<'_>) -> Result<CallFrame, VMError> {
        let calldata = vm.current_call_frame.memory.calldata_view(0, 32)?;
        let memory = vm.current_call_frame.memory.next_memory();
        let depth = vm.call_frames.len().saturating_add(1);
        Ok(CallFrame::new(
            addr(RECIPIENT),
            addr(OTHER),
            addr(OTHER),
            Code::default(),
            U256::zero(),
            calldata,
            false,
            0,
            depth,
            false,
            false,
            0,
            0,
            Stack::default(),
            memory,
        ))
    }

    /// Empties this thread's `call_frames` pool so a test starts from a known state.
    fn drain_call_frames_pool() {
        drop(take_pooled_call_frames());
    }

    #[derive(Clone, Copy, Debug)]
    enum CallKind {
        Call,
        CallCode,
        DelegateCall,
        StaticCall,
    }

    const CALL_KINDS: [CallKind; 4] = [
        CallKind::Call,
        CallKind::CallCode,
        CallKind::DelegateCall,
        CallKind::StaticCall,
    ];

    /// Runs one CALL-family opcode from the current frame with no arguments, no return area
    /// and no requested gas, starting from `gas`. Returns the opcode's result and the gas it
    /// took from the calling frame (the parent of the new frame when the call entered one).
    fn run_call(
        vm: &mut VM<'_>,
        kind: CallKind,
        target: Address,
        value: U256,
        gas: i64,
    ) -> Result<(Result<OpcodeResult, VMError>, u64), VMError> {
        let stack = &mut vm.current_call_frame.stack;
        stack.clear();
        // From the top: gas, target, value (CALL and CALLCODE only), arguments offset and
        // size, return offset and size.
        for _ in 0..4 {
            stack.push(U256::zero())?;
        }
        if matches!(kind, CallKind::Call | CallKind::CallCode) {
            stack.push(value)?;
        }
        stack.push(address_to_word(target))?;
        stack.push(U256::zero())?;
        vm.current_call_frame.gas_remaining = gas;
        let depth = vm.call_frames.len();
        let result = match kind {
            CallKind::Call => OpCallHandler::eval(vm),
            CallKind::CallCode => OpCallCodeHandler::eval(vm),
            CallKind::DelegateCall => OpDelegateCallHandler::eval(vm),
            CallKind::StaticCall => OpStaticCallHandler::eval(vm),
        };
        let caller = if vm.call_frames.len() > depth {
            vm.call_frames.last().ok_or(InternalError::CallFrame)?
        } else {
            &vm.current_call_frame
        };
        let used = gas
            .checked_sub(caller.gas_remaining)
            .ok_or(InternalError::Underflow)?;
        let used = u64::try_from(used).map_err(|_| InternalError::TypeConversion)?;
        Ok((result, used))
    }

    fn is_out_of_gas(result: &Result<OpcodeResult, VMError>) -> bool {
        matches!(
            result,
            Err(VMError::ExceptionalHalt(ExceptionalHalt::OutOfGas))
        )
    }

    fn gas(cost: u64) -> Result<i64, VMError> {
        i64::try_from(cost).map_err(|_| InternalError::TypeConversion.into())
    }

    /// The sender, the recipient and (from Shanghai on, EIP-3651) the coinbase are warm from
    /// the start of the transaction without taking a slot in the accessed set.
    #[test]
    fn tx_entry_addresses_are_warm_without_entering_the_accessed_set() -> Result<(), VMError> {
        for fork in [Fork::Paris, Fork::Shanghai, Fork::Osaka] {
            let mut db = database();
            let tx = call_to_recipient();
            let vm = new_vm(fork, &mut db, &tx)?;
            let substate = &vm.substate;
            assert!(substate.accessed_addresses.is_empty(), "{fork:?}");
            assert!(substate.is_address_accessed(&addr(ORIGIN)), "{fork:?}");
            assert!(substate.is_address_accessed(&addr(RECIPIENT)), "{fork:?}");
            assert_eq!(
                substate.is_address_accessed(&addr(COINBASE)),
                fork >= Fork::Shanghai,
                "{fork:?}"
            );
            assert!(!substate.is_address_accessed(&addr(OTHER)), "{fork:?}");
        }
        Ok(())
    }

    /// A creation transaction warms the address it deploys to, outside the accessed set,
    /// and still records it as created.
    #[test]
    fn a_creation_tx_warms_the_created_address_outside_the_accessed_set() -> Result<(), VMError> {
        let mut db = database();
        let tx = transaction(TxKind::Create, Vec::new());
        let vm = new_vm(Fork::Osaka, &mut db, &tx)?;
        let created = calculate_create_address(addr(ORIGIN), 0);
        assert!(vm.substate.accessed_addresses.is_empty());
        assert!(vm.substate.is_address_accessed(&created));
        assert!(vm.substate.is_account_created(&created));
        assert!(!vm.substate.is_address_accessed(&addr(RECIPIENT)));
        Ok(())
    }

    /// Inside a checkpoint, accessing a transaction-entry address reports it warm and leaves
    /// both the accessed set and the journal untouched, so reverting the checkpoint cannot
    /// make it cold. A cold address accessed in the same checkpoint is reverted as before.
    #[test]
    fn accessing_a_tx_entry_address_in_a_checkpoint_neither_inserts_nor_journals()
    -> Result<(), VMError> {
        let mut db = database();
        let tx = call_to_recipient();
        let mut vm = new_vm(Fork::Osaka, &mut db, &tx)?;
        let substate = &mut vm.substate;
        substate.push_backup();
        for address in [ORIGIN, RECIPIENT, COINBASE] {
            assert!(!substate.add_accessed_address(addr(address)));
        }
        assert!(substate.accessed_addresses.is_empty());
        assert!(substate.journal.is_empty());

        assert!(substate.add_accessed_address(addr(OTHER)));
        assert_eq!(
            substate.journal,
            vec![SubstateJournalEntry::AccessedAddress(addr(OTHER))]
        );
        substate.revert_backup();
        assert!(!substate.is_address_accessed(&addr(OTHER)));
        for address in [ORIGIN, RECIPIENT, COINBASE] {
            assert!(substate.is_address_accessed(&addr(address)));
        }
        Ok(())
    }

    /// Before Shanghai the coinbase is an ordinary address: cold at the start, journaled when
    /// accessed in a checkpoint, and cold again once the checkpoint reverts.
    #[test]
    fn before_shanghai_the_coinbase_is_cold_and_its_access_reverts() -> Result<(), VMError> {
        let mut db = database();
        let tx = call_to_recipient();
        let mut vm = new_vm(Fork::Paris, &mut db, &tx)?;
        let substate = &mut vm.substate;
        substate.push_backup();
        assert!(substate.add_accessed_address(addr(COINBASE)));
        assert_eq!(
            substate.journal,
            vec![SubstateJournalEntry::AccessedAddress(addr(COINBASE))]
        );
        substate.revert_backup();
        assert!(!substate.is_address_accessed(&addr(COINBASE)));
        Ok(())
    }

    /// No unset slot may match the zero address: not on a default `Substate`, not on one
    /// built from an accessed set, not before Shanghai (where the coinbase slot is unused),
    /// and not after `clear_for_pool`.
    #[test]
    fn the_zero_address_stays_cold_without_tx_entry_addresses() -> Result<(), VMError> {
        let zero = Address::zero();
        let tx = call_to_recipient();

        let mut defaulted = Substate::default();
        assert!(!defaulted.is_address_accessed(&zero));
        let from_accesses = Substate::from_accesses(
            Fork::Osaka,
            AccessedAddresses::default(),
            AccessedStorageSlots::default(),
        );
        assert!(!from_accesses.is_address_accessed(&zero));
        let pre_shanghai = Substate::initialize(&environment(Fork::Paris), &tx)?;
        assert!(!pre_shanghai.is_address_accessed(&zero));
        let mut cleared = Substate::initialize(&environment(Fork::Osaka), &tx)?;
        cleared.clear_for_pool();
        assert!(!cleared.is_address_accessed(&zero));
        assert!(!cleared.is_address_accessed(&addr(ORIGIN)));

        // Without transaction-entry slots, the recipient goes to the accessed set.
        defaulted.warm_tx_recipient(addr(RECIPIENT));
        assert!(defaulted.accessed_addresses.contains(&addr(RECIPIENT)));
        assert!(defaulted.add_accessed_address(zero));
        Ok(())
    }

    /// A recipient set while a checkpoint is open goes to the accessed set with a journal
    /// entry, so reverting the checkpoint undoes it.
    #[test]
    fn a_recipient_warmed_inside_a_checkpoint_can_be_reverted() -> Result<(), VMError> {
        let tx = call_to_recipient();
        let mut substate = Substate::initialize(&environment(Fork::Osaka), &tx)?;
        substate.push_backup();
        substate.warm_tx_recipient(addr(RECIPIENT));
        assert_eq!(
            substate.journal,
            vec![SubstateJournalEntry::AccessedAddress(addr(RECIPIENT))]
        );
        substate.revert_backup();
        assert!(!substate.is_address_accessed(&addr(RECIPIENT)));
        Ok(())
    }

    /// A pooled `Substate` reused for the next transaction warms that transaction's sender
    /// and coinbase only, never the previous transaction's entry addresses.
    #[test]
    fn a_reused_substate_forgets_the_previous_tx_entry_addresses() -> Result<(), VMError> {
        let tx = call_to_recipient();
        let mut substate = Substate::initialize(&environment(Fork::Osaka), &tx)?;
        substate.warm_tx_recipient(addr(RECIPIENT));
        let next_env = Environment {
            origin: addr(NEXT_ORIGIN),
            coinbase: addr(NEXT_COINBASE),
            ..environment(Fork::Osaka)
        };

        substate.clear_for_pool();
        substate.reset_for_reuse(&next_env, &tx);
        for address in [ORIGIN, COINBASE, RECIPIENT] {
            assert!(!substate.is_address_accessed(&addr(address)));
        }
        for address in [NEXT_ORIGIN, NEXT_COINBASE] {
            assert!(substate.is_address_accessed(&addr(address)));
        }
        let fresh = Substate::initialize(&next_env, &tx)?;
        assert_eq!(substate.warm_tx_addresses, fresh.warm_tx_addresses);
        Ok(())
    }

    /// `make_access_list` lists the transaction's access-list addresses and the addresses of
    /// warm slots, leaving out a key-less sender or recipient: the sender is left out even
    /// though the access list names it, while the recipient stays for its slot. Touching the
    /// coinbase adds nothing unless accesses are kept.
    #[test]
    fn make_access_list_leaves_out_a_keyless_sender_and_recipient() -> Result<(), VMError> {
        let slot = H256::from_low_u64_be(7);
        let mut db = database();
        let tx = transaction(
            TxKind::Call(addr(RECIPIENT)),
            vec![
                (addr(OTHER), Vec::new()),
                (addr(ORIGIN), Vec::new()),
                (addr(LISTED), vec![slot]),
            ],
        );
        let mut vm = new_vm(Fork::Osaka, &mut db, &tx)?;
        assert!(!vm.substate.add_accessed_address(addr(COINBASE)));
        assert!(vm.substate.add_accessed_slot(addr(RECIPIENT), slot));

        let entry = |address: u64, storage_keys: Vec<H256>| AccessListEntry {
            address: addr(address),
            storage_keys,
        };
        assert_eq!(
            vm.substate.make_access_list(),
            vec![
                entry(RECIPIENT, vec![slot]),
                entry(OTHER, Vec::new()),
                entry(LISTED, vec![slot]),
            ]
        );
        Ok(())
    }

    /// An address a reverted checkpoint accessed stays in the access list once accesses are
    /// kept, and leaves it with the revert otherwise; returning the substate to the pool stops
    /// keeping them.
    #[test]
    fn reverted_accesses_are_listed_only_when_kept() -> Result<(), VMError> {
        let tx = call_to_recipient();
        for keep in [false, true] {
            let mut substate = Substate::initialize(&environment(Fork::Osaka), &tx)?;
            if keep {
                substate.kept_accesses = Some(Box::default());
            }
            substate.push_backup();
            assert!(substate.add_accessed_address(addr(OTHER)));
            substate.revert_backup();
            assert!(!substate.is_address_accessed(&addr(OTHER)));
            let expected = if keep {
                vec![AccessListEntry {
                    address: addr(OTHER),
                    storage_keys: Vec::new(),
                }]
            } else {
                Vec::new()
            };
            assert_eq!(substate.make_access_list(), expected, "keep {keep}");
            substate.clear_for_pool();
            assert!(substate.kept_accesses.is_none());
        }
        Ok(())
    }

    /// `VM::make_access_list` leaves out a key-less precompile of the VM's own set, which
    /// `Substate::is_warm_precompile` does not fully hold: `0x0101` is a precompile on L1 from
    /// LStar, so it is left out there, and listed like any other account before LStar or on
    /// L2.
    #[test]
    fn vm_make_access_list_leaves_out_the_vms_own_keyless_precompiles() -> Result<(), VMError> {
        let execute = Address::from_low_u64_be(0x0101);
        let tx = call_to_recipient();
        for (fork, vm_type, listed) in [
            (Fork::Osaka, VMType::L1, true),
            (Fork::LStar, VMType::L1, false),
            (Fork::LStar, VMType::L2(Default::default()), true),
        ] {
            let mut db = database();
            let mut vm = VM::new(
                environment(fork),
                &mut db,
                &tx,
                LevmCallTracer::disabled(),
                vm_type,
                ethrex_crypto::native_crypto(),
                None,
            )?;
            vm.substate.add_accessed_address(execute);
            let expected = if listed {
                vec![AccessListEntry {
                    address: execute,
                    storage_keys: Vec::new(),
                }]
            } else {
                Vec::new()
            };
            assert_eq!(vm.make_access_list(), expected, "{fork:?} {vm_type:?}");
        }
        Ok(())
    }

    /// The coinbase is listed when the execution accessed it, on every fork, though it is
    /// warm from the start from Shanghai on (EIP-3651); not accessed, or also the sender or
    /// the recipient, it is left out.
    #[test]
    fn make_access_list_lists_an_accessed_coinbase() -> Result<(), VMError> {
        let tx = call_to_recipient();
        for fork in [Fork::Paris, Fork::Shanghai, Fork::Osaka, Fork::Amsterdam] {
            for (coinbase, accessed, listed) in [
                (COINBASE, true, true),
                (COINBASE, false, false),
                (ORIGIN, true, false),
                (RECIPIENT, true, false),
            ] {
                let mut env = environment(fork);
                env.coinbase = addr(coinbase);
                let mut substate = Substate::initialize(&env, &tx)?;
                substate.warm_tx_recipient(addr(RECIPIENT));
                substate.kept_accesses = Some(Box::default());
                if accessed {
                    let cold = substate.add_accessed_address(addr(coinbase));
                    assert_eq!(
                        cold,
                        coinbase == COINBASE && fork < Fork::Shanghai,
                        "{fork:?} {coinbase:#x}"
                    );
                }
                let expected = if listed {
                    vec![AccessListEntry {
                        address: addr(coinbase),
                        storage_keys: Vec::new(),
                    }]
                } else {
                    Vec::new()
                };
                assert_eq!(
                    substate.make_access_list(),
                    expected,
                    "{fork:?} {coinbase:#x} accessed {accessed}"
                );
            }
        }
        Ok(())
    }

    /// The `call_frames` buffer a transaction grew on its first sub-call goes to the next
    /// transaction on the thread, empty and with the same allocation.
    #[test]
    fn the_call_frames_buffer_is_reused_by_the_next_transaction() -> Result<(), VMError> {
        drain_call_frames_pool();
        let mut pools = Pools::default();
        let mut db = database();
        let tx = call_to_recipient();

        let mut vm = pools.new_vm(&mut db, &tx)?;
        assert_eq!(vm.call_frames.capacity(), 0);
        let frame = sub_call_frame(&mut vm)?;
        vm.add_callframe(frame);
        vm.pop_call_frame()?;
        let (buffer, capacity) = (vm.call_frames.as_ptr(), vm.call_frames.capacity());
        assert!(capacity >= 8);
        pools.reclaim(vm);

        let vm = pools.new_vm(&mut db, &tx)?;
        assert!(vm.call_frames.is_empty());
        assert_eq!(vm.call_frames.capacity(), capacity);
        assert_eq!(vm.call_frames.as_ptr(), buffer);
        pools.reclaim(vm);
        Ok(())
    }

    /// A transaction deeper than `MAX_POOLED_CALL_FRAMES` grows the buffer past it; the pool
    /// keeps the buffer shrunk back to that size.
    #[test]
    fn a_deep_transaction_does_not_pin_a_large_call_frames_buffer() -> Result<(), VMError> {
        drain_call_frames_pool();
        let mut pools = Pools::default();
        let mut db = database();
        let tx = call_to_recipient();

        let mut vm = pools.new_vm(&mut db, &tx)?;
        for _ in 0..=MAX_POOLED_CALL_FRAMES {
            let frame = sub_call_frame(&mut vm)?;
            vm.add_callframe(frame);
        }
        assert!(vm.call_frames.capacity() > MAX_POOLED_CALL_FRAMES);
        while !vm.call_frames.is_empty() {
            vm.pop_call_frame()?;
        }
        pools.reclaim(vm);

        let pooled = take_pooled_call_frames();
        assert!(pooled.is_empty());
        assert!(pooled.capacity() <= MAX_POOLED_CALL_FRAMES);
        Ok(())
    }

    /// When execution ends in an error, the frames left in `call_frames` and the current
    /// frame's arguments all share the root memory buffer. Reclaiming drops them before it
    /// clears the buffer, so the buffer is cleared in place rather than replaced, and the
    /// emptied frame buffer still reaches the pool.
    #[test]
    fn reclaiming_after_an_error_reuses_the_memory_buffer_and_pools_the_frames()
    -> Result<(), VMError> {
        drain_call_frames_pool();
        let mut pools = Pools::default();
        let mut db = database();
        let tx = call_to_recipient();

        let mut vm = pools.new_vm(&mut db, &tx)?;
        vm.current_call_frame.memory.resize(1024)?;
        for _ in 0..2 {
            let frame = sub_call_frame(&mut vm)?;
            vm.add_callframe(frame);
        }
        assert_eq!(vm.call_frames.len(), 2);
        let buffer = vm.current_call_frame.memory.buffer_addr();
        pools.reclaim(vm);

        let [memory] = pools.memories.as_slice() else {
            return Err(InternalError::Custom("one pooled memory expected".to_string()).into());
        };
        assert_eq!(memory.len(), 0);
        assert_eq!(memory.buffer_addr(), buffer);
        let frames = take_pooled_call_frames();
        assert!(frames.is_empty());
        assert!(frames.capacity() >= 2);
        Ok(())
    }

    /// Each CALL-family opcode charges the cold cost for a cold target and marks it, with one
    /// journal entry; a second call charges the warm cost and changes neither the set nor the
    /// journal. The transaction-entry addresses cost the warm price from the first call and
    /// never reach the set.
    #[test]
    fn call_family_charges_cold_once_then_warm() -> Result<(), VMError> {
        let cold = cold_account_access_cost(Fork::Osaka);
        for kind in CALL_KINDS {
            let mut db = database();
            let tx = call_to_recipient();
            let mut vm = new_vm(Fork::Osaka, &mut db, &tx)?;
            vm.substate.push_backup();

            let (result, used) = run_call(&mut vm, kind, addr(OTHER), U256::zero(), GAS)?;
            assert!(result.is_ok(), "{kind:?}: {result:?}");
            assert_eq!(used, cold, "{kind:?}");
            assert_eq!(
                vm.substate.journal,
                vec![SubstateJournalEntry::AccessedAddress(addr(OTHER))],
                "{kind:?}"
            );

            let (result, used) = run_call(&mut vm, kind, addr(OTHER), U256::zero(), GAS)?;
            assert!(result.is_ok(), "{kind:?}: {result:?}");
            assert_eq!(used, WARM_ADDRESS_ACCESS_COST, "{kind:?}");
            for address in [ORIGIN, RECIPIENT, COINBASE] {
                let (result, used) = run_call(&mut vm, kind, addr(address), U256::zero(), GAS)?;
                assert!(result.is_ok(), "{kind:?}: {result:?}");
                assert_eq!(used, WARM_ADDRESS_ACCESS_COST, "{kind:?} {address:#x}");
            }
            assert_eq!(vm.substate.accessed_addresses.len(), 1, "{kind:?}");
            assert_eq!(vm.substate.journal.len(), 1, "{kind:?}");
        }
        Ok(())
    }

    /// EIP-3651: a call to the coinbase costs the warm price from Shanghai on and the cold
    /// price before it.
    #[test]
    fn calling_the_coinbase_is_warm_from_shanghai_on() -> Result<(), VMError> {
        for (fork, expected) in [
            (Fork::Paris, cold_account_access_cost(Fork::Paris)),
            (Fork::Shanghai, WARM_ADDRESS_ACCESS_COST),
        ] {
            for kind in CALL_KINDS {
                let mut db = database();
                let tx = call_to_recipient();
                let mut vm = new_vm(fork, &mut db, &tx)?;
                let (result, used) = run_call(&mut vm, kind, addr(COINBASE), U256::zero(), GAS)?;
                assert!(result.is_ok(), "{fork:?} {kind:?}: {result:?}");
                assert_eq!(used, expected, "{fork:?} {kind:?}");
            }
        }
        Ok(())
    }

    /// A CALL-family opcode that runs out of gas on its static cost leaves a cold target cold,
    /// with the accessed set and the journal unchanged, and a warm target warm. With exactly
    /// the cold cost the call goes through and marks the target.
    #[test]
    fn call_family_out_of_gas_leaves_the_target_as_it_was() -> Result<(), VMError> {
        let cold = cold_account_access_cost(Fork::Osaka);
        for kind in CALL_KINDS {
            let mut db = database();
            let tx = call_to_recipient();
            let mut vm = new_vm(Fork::Osaka, &mut db, &tx)?;
            vm.substate.push_backup();

            let (result, _) = run_call(&mut vm, kind, addr(OTHER), U256::zero(), gas(cold - 1)?)?;
            assert!(is_out_of_gas(&result), "{kind:?}: {result:?}");
            assert!(!vm.substate.is_address_accessed(&addr(OTHER)), "{kind:?}");
            assert!(vm.substate.accessed_addresses.is_empty(), "{kind:?}");
            assert!(vm.substate.journal.is_empty(), "{kind:?}");

            let warm_minus_one = gas(WARM_ADDRESS_ACCESS_COST - 1)?;
            let (result, _) = run_call(&mut vm, kind, addr(ORIGIN), U256::zero(), warm_minus_one)?;
            assert!(is_out_of_gas(&result), "{kind:?}: {result:?}");
            assert!(vm.substate.is_address_accessed(&addr(ORIGIN)), "{kind:?}");

            let (result, used) = run_call(&mut vm, kind, addr(OTHER), U256::zero(), gas(cold)?)?;
            assert!(result.is_ok(), "{kind:?}: {result:?}");
            assert_eq!(used, cold, "{kind:?}");
            assert!(vm.substate.is_address_accessed(&addr(OTHER)), "{kind:?}");
        }
        Ok(())
    }

    /// EIP-7702: a call to a delegated account charges the delegate's access on top of the
    /// target's and marks the delegate, and the next call pays the warm price for both.
    /// Running out of gas on the delegate's access leaves the delegate cold.
    #[test]
    fn a_zero_value_call_to_a_delegated_account_resolves_the_delegate() -> Result<(), VMError> {
        let cold = cold_account_access_cost(Fork::Osaka);
        for kind in CALL_KINDS {
            let mut db = database();
            let tx = call_to_recipient();
            let mut vm = new_vm(Fork::Osaka, &mut db, &tx)?;
            let (result, used) = run_call(&mut vm, kind, addr(DELEGATED), U256::zero(), GAS)?;
            assert!(result.is_ok(), "{kind:?}: {result:?}");
            assert_eq!(used, 2 * cold, "{kind:?}");
            assert!(vm.substate.is_address_accessed(&addr(DELEGATE)), "{kind:?}");
            let (result, used) = run_call(&mut vm, kind, addr(DELEGATED), U256::zero(), GAS)?;
            assert!(result.is_ok(), "{kind:?}: {result:?}");
            assert_eq!(used, 2 * WARM_ADDRESS_ACCESS_COST, "{kind:?}");

            let mut db = database();
            let mut vm = new_vm(Fork::Osaka, &mut db, &tx)?;
            vm.substate.push_backup();
            let short = gas(2 * cold - 1)?;
            let (result, _) = run_call(&mut vm, kind, addr(DELEGATED), U256::zero(), short)?;
            assert!(is_out_of_gas(&result), "{kind:?}: {result:?}");
            assert!(
                !vm.substate.is_address_accessed(&addr(DELEGATE)),
                "{kind:?}"
            );
            assert!(
                !vm.substate
                    .journal
                    .contains(&SubstateJournalEntry::AccessedAddress(addr(DELEGATE))),
                "{kind:?}"
            );
        }
        Ok(())
    }

    /// Force a real store miss for the delegate and compare against a preseeded
    /// code map. Both calls must observe the same result across frame returns.
    /// Only a ready delegate loaded by the CALL gets its own handle, and a failed
    /// load is reported without caching anything.
    #[test]
    fn delegated_code_miss_matches_seeded_return_revert_and_single_hop() -> Result<(), VMError> {
        struct DelegateStore {
            code: Code,
            fail: bool,
        }
        impl crate::db::Database for DelegateStore {
            fn get_account_state(
                &self,
                _: Address,
            ) -> Result<ethrex_common::types::AccountState, DatabaseError> {
                Ok(Default::default())
            }
            fn get_storage_value(&self, _: Address, _: H256) -> Result<U256, DatabaseError> {
                Ok(U256::zero())
            }
            fn get_block_hash(&self, _: u64) -> Result<H256, DatabaseError> {
                Ok(H256::zero())
            }
            fn get_chain_config(&self) -> Result<ChainConfig, DatabaseError> {
                Ok(ChainConfig::default())
            }
            fn get_account_code(&self, hash: H256) -> Result<Code, DatabaseError> {
                assert_eq!(hash, self.code.hash);
                if self.fail {
                    return Err(DatabaseError::Custom("delegate load".to_owned()));
                }
                Ok(self.code.clone())
            }
            fn get_code_metadata(&self, hash: H256) -> Result<CodeMetadata, DatabaseError> {
                assert_eq!(hash, self.code.hash);
                Ok(CodeMetadata {
                    length: self.code.code().len() as u64,
                })
            }
        }
        let code = |bytes: Vec<u8>| {
            Code::from_bytecode(Bytes::from(bytes), ethrex_crypto::native_crypto())
        };
        let indicator = |target| {
            code(
                SET_CODE_DELEGATION_BYTES
                    .into_iter()
                    .chain(addr(target).0)
                    .collect(),
            )
        };
        let answer = |op| code(vec![0x60, 42, 0x5f, 0x52, 0x60, 32, 0x5f, op]);
        // Jump over an INVALID, so the answer needs the delegate's bitmap.
        let jumping = || {
            code(vec![
                0x60, 4, 0x56, 0xfe, 0x5b, 0x60, 42, 0x5f, 0x52, 0x60, 32, 0x5f, 0xf3,
            ])
        };
        for op in [0xf1, 0xf2, 0xf4, 0xfa] {
            let mut parent = Vec::new();
            for offset in [0u8, 64] {
                // Two output words per invocation, success bit and returned data.
                parent.extend([0x60, 32, 0x60, offset + 32, 0x5f, 0x5f]);
                if matches!(op, 0xf1 | 0xf2) {
                    parent.push(0x5f);
                }
                parent.push(0x73);
                parent.extend(addr(DELEGATED).0);
                parent.extend([0x61, 0x7f, 0xff, op, 0x60, offset, 0x52]);
            }
            parent.extend([0x60, 128, 0x5f, 0xf3]);
            let mut ready_gas = None;
            for (target, ready, success, output) in [
                (answer(0xf3), true, 1, 42),
                (answer(0xfd), true, 0, 42),
                (indicator(OTHER), true, 0, 0),
                (jumping(), true, 1, 42),
                (jumping(), false, 1, 42),
            ] {
                // The ready-bitmap path includes the empty bitmap.
                if ready {
                    let _ = target.jumpdests();
                }
                let mut expected = [0u8; 128];
                for base in [0usize, 64] {
                    expected[base + 31] = success;
                    expected[base + 63] = output;
                }
                let mut gas = None;
                // Running the pending delegate scans it, so only its first pass differs.
                let passes = [(false, false), (true, false), (false, true)];
                for (seeded, fail) in passes.into_iter().take(if ready { 3 } else { 1 }) {
                    let mut accounts = FxHashMap::default();
                    for (who, bytecode) in [
                        (ORIGIN, Code::default()),
                        (RECIPIENT, code(parent.clone())),
                        (DELEGATED, indicator(DELEGATE)),
                        (DELEGATE, target.clone()),
                        // Unlike any target, so it cannot replace the seeded handle.
                        (
                            OTHER,
                            code(vec![0x60, 43, 0x5f, 0x52, 0x60, 32, 0x5f, 0xf3]),
                        ),
                    ] {
                        accounts.insert(
                            addr(who),
                            Account::new(U256::from(1_000_000), bytecode, 0, FxHashMap::default()),
                        );
                    }
                    let mut db = GeneralizedDatabase::new_with_account_state(
                        Arc::new(DelegateStore {
                            code: target.clone(),
                            fail,
                        }),
                        accounts,
                    );
                    if !seeded {
                        assert!(db.codes.remove(&target.hash).is_some());
                    }
                    let tx = call_to_recipient();
                    let mut env = environment(Fork::Osaka);
                    env.block_gas_limit = 30_000_000;
                    let mut vm = VM::new(
                        env,
                        &mut db,
                        &tx,
                        LevmCallTracer::disabled(),
                        VMType::L1,
                        ethrex_crypto::native_crypto(),
                        None,
                    )?;
                    let result = vm.execute();
                    drop(vm);
                    if fail {
                        assert!(
                            matches!(
                                &result,
                                Err(VMError::Internal(err))
                                    if matches!(**err, InternalError::Database(_))
                            ),
                            "{op:#x}: {result:?}"
                        );
                        assert!(!db.codes.contains_key(&target.hash));
                        continue;
                    }
                    let report = result?;
                    assert!(report.is_success(), "{op:#x}: {:?}", report.result);
                    assert_eq!(
                        report.output.as_ref(),
                        expected.as_slice(),
                        "{op:#x}, seeded={seeded}"
                    );
                    assert_eq!(*gas.get_or_insert(report.gas_used), report.gas_used);
                    assert_eq!(
                        db.codes[&target.hash].shares_handle(&target),
                        seeded || !ready,
                        "{op:#x}, seeded={seeded}, ready={ready}"
                    );
                }
                // The pending target follows the same code with a ready bitmap.
                if ready {
                    ready_gas = gas;
                } else {
                    assert_eq!(gas, ready_gas, "{op:#x}");
                }
            }
        }
        Ok(())
    }

    /// EIP-7702 with value: CALL and CALLCODE to a delegated account charge the value cost
    /// and both accesses, then enter a frame that runs the delegate's code, in the target's
    /// context for CALL and in the caller's for CALLCODE.
    #[test]
    fn a_value_call_to_a_delegated_account_runs_the_delegate_code() -> Result<(), VMError> {
        let fork = Fork::Osaka;
        let cold = cold_account_access_cost(fork);
        for (kind, context) in [(CallKind::Call, DELEGATED), (CallKind::CallCode, RECIPIENT)] {
            let mut db = database();
            let tx = call_to_recipient();
            let mut vm = new_vm(fork, &mut db, &tx)?;
            let (result, used) = run_call(&mut vm, kind, addr(DELEGATED), U256::one(), GAS)?;
            assert!(result.is_ok(), "{kind:?}: {result:?}");
            assert_eq!(used, 2 * cold + call_positive_value_cost(fork), "{kind:?}");
            assert_eq!(vm.call_frames.len(), 1, "{kind:?}");
            assert_eq!(
                vm.current_call_frame.code_address,
                addr(DELEGATE),
                "{kind:?}"
            );
            assert_eq!(vm.current_call_frame.to, addr(context), "{kind:?}");
            assert_eq!(vm.current_call_frame.msg_value, U256::one(), "{kind:?}");
            // The value stipend goes to the new frame without being charged to the caller.
            let stipend = match kind {
                CallKind::Call => CALL_POSITIVE_VALUE_STIPEND,
                _ => CALLCODE_POSITIVE_VALUE_STIPEND,
            };
            assert_eq!(
                vm.current_call_frame.gas_remaining,
                gas(stipend)?,
                "{kind:?}"
            );
            assert!(vm.substate.is_address_accessed(&addr(DELEGATE)), "{kind:?}");
        }
        Ok(())
    }

    #[test]
    fn unified_slot_entry_nested_revert_warmth_original_and_tx_reads() -> Result<(), VMError> {
        use crate::account::{
            SLOT_FLAG_DIRTY, SLOT_FLAG_HAS_ORIGINAL, SLOT_FLAG_READ_RECORDED, SLOT_FLAG_WARM,
        };
        use crate::db::gen_db::TxReads;
        use crate::opcode_handlers::OpcodeHandler;
        use crate::opcode_handlers::stack_memory_storage_flow::{OpSLoadHandler, OpSStoreHandler};
        use ethrex_common::utils::u256_to_h256;

        let key_u256 = U256::from(7u64);
        let key = u256_to_h256(key_u256);
        let target = addr(RECIPIENT);

        let mut db = database();
        db.get_account_mut(target)?
            .storage
            .insert(key, U256::from(10u64));
        db.tx_reads = Some(TxReads::default());

        let tx = call_to_recipient();
        let mut vm = new_vm(Fork::Osaka, &mut db, &tx)?;
        vm.current_call_frame.to = target;
        vm.current_call_frame.gas_remaining = 1_000_000;

        // Enter nested child checkpoint.
        let sj_cp = vm.state_journal.checkpoint(None);
        vm.substate.push_backup();

        // Child SLOAD(7) -> cold (2100 gas), sets WARM + READ_RECORDED.
        let gas_before = vm.current_call_frame.gas_remaining;
        vm.current_call_frame.stack.push(key_u256)?;
        OpSLoadHandler::eval(&mut vm)?;
        assert_eq!(vm.current_call_frame.stack.pop1()?, U256::from(10u64));
        assert_eq!(
            gas_before - vm.current_call_frame.gas_remaining,
            crate::gas_cost::SLOAD_COLD_DYNAMIC as i64
        );
        assert!(vm.is_storage_slot_accessed(&target, &key));

        // Child SSTORE(7, 99) -> captures original=10 in tx_originals[0], writes 99.
        vm.current_call_frame.stack.push(U256::from(99u64))?;
        vm.current_call_frame.stack.push(key_u256)?;
        OpSStoreHandler::eval(&mut vm)?;
        assert_eq!(vm.substate.tx_originals.len(), 1);
        assert_eq!(vm.substate.tx_originals[0], U256::from(10u64));
        assert_eq!(
            vm.db.current_accounts_state[&target].storage.get(&key),
            Some(&U256::from(99u64))
        );

        // Child REVERTs: warmth & original rolled back, value restored to 10, tx_reads retained!
        vm.revert_substate_backup();
        vm.state_journal.rollback(sj_cp, vm.db)?;

        assert!(!vm.is_storage_slot_accessed(&target, &key));
        assert!(vm.substate.tx_originals.is_empty());
        let entry = vm.db.current_accounts_state[&target]
            .storage
            .get_entry(&key)
            .unwrap();
        assert_eq!(entry.current, U256::from(10u64));
        assert_eq!(entry.flags & SLOT_FLAG_WARM, 0);
        assert_eq!(entry.flags & SLOT_FLAG_HAS_ORIGINAL, 0);
        assert_ne!(entry.flags & SLOT_FLAG_READ_RECORDED, 0);
        assert_eq!(
            vm.db.tx_reads.as_ref().unwrap().slots.get(&(target, key)),
            Some(&U256::from(10u64))
        );

        // Parent SLOAD(7) MUST pay cold gas (2100) because child reverted!
        let gas_before_parent = vm.current_call_frame.gas_remaining;
        vm.current_call_frame.stack.push(key_u256)?;
        OpSLoadHandler::eval(&mut vm)?;
        assert_eq!(vm.current_call_frame.stack.pop1()?, U256::from(10u64));
        assert_eq!(
            gas_before_parent - vm.current_call_frame.gas_remaining,
            crate::gas_cost::SLOAD_COLD_DYNAMIC as i64
        );

        // Parent SSTORE(7, 50) captures original=10, then nested child SSTORE(7, 77) + REVERT,
        // then parent SSTORE(7, 10) restores original and earns EIP-3529 2800 refund!
        vm.current_call_frame.stack.push(U256::from(50u64))?;
        vm.current_call_frame.stack.push(key_u256)?;
        OpSStoreHandler::eval(&mut vm)?;

        let sj_cp2 = vm.state_journal.checkpoint(None);
        vm.substate.push_backup();
        vm.current_call_frame.stack.push(U256::from(77u64))?;
        vm.current_call_frame.stack.push(key_u256)?;
        OpSStoreHandler::eval(&mut vm)?;
        vm.revert_substate_backup();
        vm.state_journal.rollback(sj_cp2, vm.db)?;

        assert_eq!(
            vm.db.current_accounts_state[&target].storage.get(&key),
            Some(&U256::from(50u64))
        );
        let refund_before = vm.substate.refunded_gas;
        vm.current_call_frame.stack.push(U256::from(10u64))?;
        vm.current_call_frame.stack.push(key_u256)?;
        OpSStoreHandler::eval(&mut vm)?;
        assert_eq!(vm.substate.refunded_gas - refund_before, 2800);
        assert_ne!(
            vm.db.current_accounts_state[&target]
                .storage
                .get_entry(&key)
                .unwrap()
                .flags
                & SLOT_FLAG_DIRTY,
            0
        );
        Ok(())
    }

    #[test]
    fn unified_slot_entry_access_list_survives_child_revert() -> Result<(), VMError> {
        use crate::account::SLOT_FLAG_HAS_ORIGINAL;
        use crate::opcode_handlers::OpcodeHandler;
        use crate::opcode_handlers::stack_memory_storage_flow::{OpSLoadHandler, OpSStoreHandler};
        use ethrex_common::types::EIP1559Transaction;
        use ethrex_common::utils::u256_to_h256;

        let key_u256 = U256::from(11u64);
        let key = u256_to_h256(key_u256);
        let target = addr(RECIPIENT);

        let mut db = database();
        db.get_account_mut(target)?
            .storage
            .insert(key, U256::from(5u64));

        let tx = Transaction::EIP1559Transaction(EIP1559Transaction {
            to: TxKind::Call(target),
            access_list: vec![(target, vec![key])],
            ..Default::default()
        });
        let mut vm = new_vm(Fork::Osaka, &mut db, &tx)?;
        vm.current_call_frame.to = target;
        vm.current_call_frame.gas_remaining = 1_000_000;
        assert!(vm.substate.has_access_list_slots);
        assert!(vm.is_storage_slot_accessed(&target, &key));

        // Child modifies pre-warmed slot then REVERTs.
        let sj_cp = vm.state_journal.checkpoint(None);
        vm.substate.push_backup();
        vm.current_call_frame.stack.push(U256::from(123u64))?;
        vm.current_call_frame.stack.push(key_u256)?;
        OpSStoreHandler::eval(&mut vm)?;
        vm.revert_substate_backup();
        vm.state_journal.rollback(sj_cp, vm.db)?;

        // Warmth MUST survive (from EIP-2930 access list), while HAS_ORIGINAL and value revert.
        assert!(vm.is_storage_slot_accessed(&target, &key));
        assert!(vm.substate.tx_originals.is_empty());
        let entry = vm.db.current_accounts_state[&target]
            .storage
            .get_entry(&key)
            .unwrap();
        assert_eq!(entry.current, U256::from(5u64));
        assert_eq!(entry.flags & SLOT_FLAG_HAS_ORIGINAL, 0);

        // Parent SLOAD pays WARM gas (100).
        let gas_before = vm.current_call_frame.gas_remaining;
        vm.current_call_frame.stack.push(key_u256)?;
        OpSLoadHandler::eval(&mut vm)?;
        assert_eq!(vm.current_call_frame.stack.pop1()?, U256::from(5u64));
        assert_eq!(
            gas_before - vm.current_call_frame.gas_remaining,
            crate::gas_cost::SLOAD_WARM_DYNAMIC as i64
        );
        Ok(())
    }

    #[test]
    fn unified_slot_entry_cross_tx_epoch_and_streaming_flush_no_evict() -> Result<(), VMError> {
        use crate::opcode_handlers::OpcodeHandler;
        use crate::opcode_handlers::stack_memory_storage_flow::{OpSLoadHandler, OpSStoreHandler};
        use ethrex_common::utils::u256_to_h256;

        let key_u256 = U256::from(3u64);
        let key = u256_to_h256(key_u256);
        let target = addr(RECIPIENT);

        let mut db = database();
        db.get_account_mut(target)?
            .storage
            .insert(key, U256::from(10u64));

        // Tx 1: write slot 3: 10 -> 42 and flush via streaming `get_state_transitions_tx`.
        let tx = call_to_recipient();
        {
            let mut vm = new_vm(Fork::Osaka, &mut db, &tx)?;
            vm.current_call_frame.to = target;
            vm.current_call_frame.gas_remaining = 1_000_000;
            vm.current_call_frame.stack.push(U256::from(42u64))?;
            vm.current_call_frame.stack.push(key_u256)?;
            OpSStoreHandler::eval(&mut vm)?;
        }
        let updates1 = db.get_state_transitions_tx()?;
        assert_eq!(updates1.len(), 1);
        assert_eq!(
            updates1[0].added_storage.get(&key),
            Some(&U256::from(42u64))
        );
        assert!(db.current_accounts_state.contains_key(&target));

        // Tx 2: touch account with `exists` flipped (zero net state transition) & flush.
        // Account MUST NOT be evicted from `current_accounts_state` (preserving committed 42).
        {
            let acc = db.get_account_mut(target)?;
            acc.mark_modified();
            acc.has_storage = !acc.has_storage;
            db.dirty_accounts.push(target);
        }
        let updates2 = db.get_state_transitions_tx()?;
        assert!(updates2.is_empty());
        assert!(db.current_accounts_state.contains_key(&target));
        assert_eq!(
            db.current_accounts_state[&target].storage.get(&key),
            Some(&U256::from(42u64))
        );

        // Tx 3: slot 3 MUST start cold (new tx_epoch) and read 42 (not backing-store 10).
        {
            let mut vm = new_vm(Fork::Osaka, &mut db, &tx)?;
            vm.current_call_frame.to = target;
            vm.current_call_frame.gas_remaining = 1_000_000;
            assert!(!vm.is_storage_slot_accessed(&target, &key));
            let gas_before = vm.current_call_frame.gas_remaining;
            vm.current_call_frame.stack.push(key_u256)?;
            OpSLoadHandler::eval(&mut vm)?;
            assert_eq!(vm.current_call_frame.stack.pop1()?, U256::from(42u64));
            assert_eq!(
                gas_before - vm.current_call_frame.gas_remaining,
                crate::gas_cost::SLOAD_COLD_DYNAMIC as i64
            );
        }
        Ok(())
    }

    #[test]
    fn unified_slot_entry_tx_epoch_u32_wrap_preserves_dirty_and_resets_warmth()
    -> Result<(), VMError> {
        use crate::account::{SLOT_FLAG_DIRTY, SLOT_FLAG_HAS_ORIGINAL, SLOT_FLAG_WARM};

        let key = ethrex_common::utils::u256_to_h256(U256::from(99u64));
        let target = addr(RECIPIENT);

        let mut db = database();
        db.tx_epoch = u32::MAX;
        db.get_account_mut(target)?
            .storage
            .write_slot(key, U256::from(777u64), U256::zero());
        {
            let entry = db
                .current_accounts_state
                .get_mut(&target)
                .unwrap()
                .storage
                .get_entry_mut(&key)
                .unwrap();
            entry.tx_epoch = 1;
            entry.flags |= SLOT_FLAG_WARM | SLOT_FLAG_HAS_ORIGINAL;
            entry.journal_epoch = 5;
        }

        // Wrapping `u32::MAX -> 1` MUST clear all entries' stale tx_epoch/flags/journal_epoch
        // so epoch 1 cannot alias an old entry, while preserving SLOT_FLAG_DIRTY and current!
        let next_epoch = db.begin_tx();
        assert_eq!(next_epoch, 1);
        let entry = db.current_accounts_state[&target]
            .storage
            .get_entry(&key)
            .unwrap();
        assert_eq!(entry.current, U256::from(777u64));
        assert_eq!(entry.tx_epoch, 0);
        assert_eq!(entry.journal_epoch, 0);
        assert_eq!(entry.flags, SLOT_FLAG_DIRTY);
        assert!(!entry.is_warm(next_epoch));
        assert!(!entry.has_original(next_epoch));
        assert!(entry.is_dirty());
        Ok(())
    }

    #[test]
    fn shared_base_system_seed_does_not_leak_tx_epoch_warmth_or_originals() -> Result<(), VMError> {
        use crate::opcode_handlers::OpcodeHandler;
        use crate::opcode_handlers::stack_memory_storage_flow::{OpSLoadHandler, OpSStoreHandler};
        use ethrex_common::utils::u256_to_h256;
        use std::sync::Arc;

        let key_u256 = U256::from(17u64);
        let key = u256_to_h256(key_u256);
        let target = addr(RECIPIENT);

        // Simulate `prepare_block` system call on main DB stamping epoch 2 + WARM + HAS_ORIGINAL.
        let mut main_db = database();
        main_db.get_account_mut(target)?;
        let tx = call_to_recipient();
        {
            let mut vm = new_vm(Fork::Osaka, &mut main_db, &tx)?;
            assert_eq!(vm.tx_epoch, 2);
            vm.current_call_frame.to = target;
            vm.current_call_frame.gas_remaining = 1_000_000;
            vm.current_call_frame.stack.push(U256::from(0xBEEFu64))?;
            vm.current_call_frame.stack.push(key_u256)?;
            OpSStoreHandler::eval(&mut vm)?;
        }
        main_db.get_state_transitions_tx()?;

        // Scrub and publish as `shared_base` (same pattern as `system_seed` in BAL parallel).
        let mut seed_map = std::mem::take(&mut main_db.current_accounts_state);
        for acc in seed_map.values_mut() {
            acc.storage.scrub_tx_metadata();
        }
        let shared_base = Arc::new(seed_map);

        // Fresh worker DB starts at epoch 1 -> VM advances to epoch 2 (same numeric epoch!).
        let mut worker_db =
            GeneralizedDatabase::new_with_shared_base(Arc::new(EmptyDb), shared_base);
        let mut worker_vm = new_vm(Fork::Osaka, &mut worker_db, &tx)?;
        assert_eq!(worker_vm.tx_epoch, 2);
        worker_vm.current_call_frame.to = target;
        worker_vm.current_call_frame.gas_remaining = 1_000_000;
        worker_vm.db.get_account(target)?;

        // Worker SLOAD MUST pay COLD gas (2100), NOT 100, and read seeded 0xBEEF!
        assert!(!worker_vm.is_storage_slot_accessed(&target, &key));
        let gas_before = worker_vm.current_call_frame.gas_remaining;
        worker_vm.current_call_frame.stack.push(key_u256)?;
        OpSLoadHandler::eval(&mut worker_vm)?;
        assert_eq!(
            worker_vm.current_call_frame.stack.pop1()?,
            U256::from(0xBEEFu64)
        );
        assert_eq!(
            gas_before - worker_vm.current_call_frame.gas_remaining,
            crate::gas_cost::SLOAD_COLD_DYNAMIC as i64
        );

        // Worker SSTORE MUST capture its own tx_originals[0] = 0xBEEF cleanly.
        worker_vm
            .current_call_frame
            .stack
            .push(U256::from(0xCAFEu64))?;
        worker_vm.current_call_frame.stack.push(key_u256)?;
        OpSStoreHandler::eval(&mut worker_vm)?;
        assert_eq!(worker_vm.substate.tx_originals, vec![U256::from(0xBEEFu64)]);
        Ok(())
    }

    #[test]
    fn undo_last_transaction_restores_storage_after_selfdestruct() -> Result<(), VMError> {
        use crate::hooks::default_hook::delete_self_destruct_accounts;
        use crate::opcode_handlers::OpcodeHandler;
        use crate::opcode_handlers::stack_memory_storage_flow::{OpSLoadHandler, OpSStoreHandler};
        use crate::utils::restore_cache_state;
        use ethrex_common::utils::u256_to_h256;

        let key_u256 = U256::from(5u64);
        let key = u256_to_h256(key_u256);
        let target = addr(RECIPIENT);

        for fork in [Fork::Shanghai, Fork::Amsterdam] {
            let mut db = database();
            let tx = call_to_recipient();

            // Tx A writes slot 5 = 7 and flushes via streaming `get_state_transitions_tx`
            // (so 7 lives ONLY in `current_accounts_state`, not `initial_accounts_state`).
            {
                let mut vm = new_vm(fork, &mut db, &tx)?;
                vm.current_call_frame.to = target;
                vm.current_call_frame.gas_remaining = 1_000_000;
                vm.current_call_frame.stack.push(U256::from(7u64))?;
                vm.current_call_frame.stack.push(key_u256)?;
                OpSStoreHandler::eval(&mut vm)?;
            }
            let updates = db.get_state_transitions_tx()?;
            assert_eq!(updates[0].added_storage.get(&key), Some(&U256::from(7u64)));

            // Tx B warms slot 5 via SLOAD, then marks `target` selfdestructed and finalizes.
            let tx_backup = {
                let mut vm = new_vm(fork, &mut db, &tx)?;
                vm.current_call_frame.to = target;
                vm.current_call_frame.gas_remaining = 1_000_000;
                vm.current_call_frame.stack.push(key_u256)?;
                OpSLoadHandler::eval(&mut vm)?;
                assert_eq!(vm.current_call_frame.stack.pop1()?, U256::from(7u64));
                vm.substate.add_selfdestruct(target);
                delete_self_destruct_accounts(&mut vm)?;
                // `make_access_list` MUST still include warmed slot 5 after destruction!
                let al = vm.make_access_list();
                assert!(
                    al.iter()
                        .any(|e| e.address == target && e.storage_keys.contains(&key)),
                    "{fork:?}: make_access_list lost warmed slot after selfdestruct"
                );
                vm.state_journal.to_call_frame_backup(None)
            };

            // Undo Tx B before flushing B -> slot 5 MUST still read 7 (not 0)!
            restore_cache_state(&mut db, tx_backup)?;
            assert_eq!(
                db.current_accounts_state[&target].storage.get(&key),
                Some(&U256::from(7u64)),
                "{fork:?}: undo_last_transaction lost committed storage after selfdestruct"
            );
        }
        Ok(())
    }

    #[test]
    fn vm_scratch_reuses_and_bounds_all_pools() -> Result<(), VMError> {
        let mut db = database();
        let tx = call_to_recipient();
        let mut scratch = VmScratch::new();

        let exec_env = |fork: Fork, nonce: u64| {
            let mut env = environment(fork);
            env.block_gas_limit = 30_000_000;
            env.gas_limit = 1_000_000;
            env.tx_nonce = nonce;
            env
        };

        // First tx populates scratch pools on reclaim.
        let mut vm1 = VM::new_with_scratch(
            exec_env(Fork::Osaka, 0),
            &mut db,
            &tx,
            LevmCallTracer::disabled(),
            VMType::L1,
            ethrex_crypto::native_crypto(),
            None,
            &mut scratch,
        )?;
        let rep1 = vm1.execute_fresh()?;
        assert!(rep1.is_success());
        vm1.reclaim_into_scratch(&mut scratch);

        assert!(!scratch.stack_pool.is_empty());
        assert!(!scratch.memory_pool.is_empty());
        assert!(scratch.substate_pool.is_some());
        assert!(scratch.state_journal_pool.is_some());
        assert!(
            scratch
                .substate_pool
                .as_ref()
                .is_some_and(|s| s.clean_in_pool)
        );

        // Mutating refunded_gas externally on a clean_in_pool substate must still be cleared on reuse.
        if let Some(sub) = scratch.substate_pool.as_mut() {
            sub.refunded_gas = 42_000;
        }
        let mut vm2 = VM::new_with_scratch(
            exec_env(Fork::Osaka, 1),
            &mut db,
            &tx,
            LevmCallTracer::disabled(),
            VMType::L1,
            ethrex_crypto::native_crypto(),
            None,
            &mut scratch,
        )?;
        assert_eq!(vm2.substate.refunded_gas, 0);
        let rep2 = vm2.execute_fresh()?;
        assert!(rep2.is_success());
        vm2.reclaim_into_scratch(&mut scratch);

        // Bounding must trim oversized call_frames_pool and stack_pool cleanly.
        scratch.call_frames_pool.reserve(256);
        for _ in 0..16 {
            scratch.stack_pool.push(Stack::default());
        }
        scratch.trim_for_block_pool(4, 128 * 1024, 1, 2, 64 * 1024, 64 * 1024);
        assert_eq!(scratch.stack_pool.len(), 4);
        assert!(scratch.call_frames_pool.capacity() <= 32);
        Ok(())
    }

    #[test]
    fn execute_fresh_matches_execute_across_reverts_subcalls_and_selfdestruct()
    -> Result<(), VMError> {
        let one_ether = U256::from(10u64).pow(U256::from(18));
        let contract = addr(RECIPIENT);
        let beneficiary = Address::from_low_u64_be(0xBEEF);

        // Contract: SSTORE(0, 0) [refund if nonzero -> 0], LOG0, SELFDESTRUCT(beneficiary),
        // then REVERT if calldata[0] == 1.
        // Bytecode:
        //   PUSH1 0x00; PUSH1 0x00; SSTORE        (clear slot 0 -> accrues gas refund)
        //   PUSH1 0x00; PUSH1 0x00; LOG0          (emit log)
        //   PUSH1 0x00; CALLDATALOAD; PUSH1 0x00; BYTE; ISZERO; PUSH1 0x1e; JUMPI
        //   PUSH1 0x00; PUSH1 0x00; REVERT
        //   JUMPDEST (0x1e): PUSH2 0xBEEF; SELFDESTRUCT
        let bytecode: Vec<u8> = vec![
            0x60, 0x00, 0x60, 0x00, 0x55, // SSTORE(0, 0)
            0x60, 0x00, 0x60, 0x00, 0xa0, // LOG0
            0x60, 0x00, 0x35, 0x60, 0x00, 0x1a, 0x15, 0x60, 0x1c,
            0x57, // if calldata[0]==0 -> 0x1c
            0x60, 0x00, 0x60, 0x00, 0xfd, // REVERT(0, 0)
            0x00, 0x00, 0x00, // padding to 0x1c
            0x5b, // JUMPDEST at 0x1c
            0x61, 0xbe, 0xef, 0xff, // PUSH2 0xBEEF; SELFDESTRUCT
        ];
        let code = Code::from_bytecode(Bytes::from(bytecode), ethrex_crypto::native_crypto());

        let make_db = || {
            let mut storage = FxHashMap::default();
            storage.insert(H256::zero(), U256::from(1u64));
            let accounts: FxHashMap<Address, Account> = [
                (
                    addr(ORIGIN),
                    Account::new(one_ether, Code::default(), 0, FxHashMap::default()),
                ),
                (
                    contract,
                    Account::new(U256::from(1000u64), code.clone(), 1, storage),
                ),
            ]
            .into_iter()
            .collect();
            GeneralizedDatabase::new_with_account_state(Arc::new(EmptyDb), accounts)
        };

        for fork in [Fork::Prague, Fork::Osaka, Fork::Amsterdam] {
            for revert_flag in [0u8, 1u8] {
                let tx = Transaction::EIP2930Transaction(EIP2930Transaction {
                    to: TxKind::Call(contract),
                    data: Bytes::from(vec![revert_flag]),
                    gas_limit: 1_000_000,
                    ..Default::default()
                });
                let mut db_ref = make_db();
                let mut db_fresh = make_db();

                let mut env_ref = environment(fork);
                env_ref.block_gas_limit = 30_000_000;
                env_ref.gas_limit = 1_000_000;
                let rep_ref = {
                    let mut vm = VM::new(
                        env_ref.clone(),
                        &mut db_ref,
                        &tx,
                        LevmCallTracer::disabled(),
                        VMType::L1,
                        ethrex_crypto::native_crypto(),
                        None,
                    )?;
                    vm.execute()?
                };
                let mut scratch = VmScratch::new();
                let rep_fresh = {
                    let mut vm = VM::new_with_scratch(
                        env_ref,
                        &mut db_fresh,
                        &tx,
                        LevmCallTracer::disabled(),
                        VMType::L1,
                        ethrex_crypto::native_crypto(),
                        None,
                        &mut scratch,
                    )?;
                    let r = vm.execute_fresh()?;
                    vm.reclaim_into_scratch(&mut scratch);
                    r
                };

                assert_eq!(
                    rep_fresh.result, rep_ref.result,
                    "{fork:?} revert={revert_flag}"
                );
                assert_eq!(
                    rep_fresh.gas_used, rep_ref.gas_used,
                    "{fork:?} revert={revert_flag}"
                );
                assert_eq!(
                    rep_fresh.gas_refunded, rep_ref.gas_refunded,
                    "{fork:?} revert={revert_flag}"
                );
                assert_eq!(
                    rep_fresh.logs, rep_ref.logs,
                    "{fork:?} revert={revert_flag}"
                );
                assert_eq!(
                    db_fresh.get_account(contract)?.info.balance,
                    db_ref.get_account(contract)?.info.balance,
                    "{fork:?} revert={revert_flag} contract balance"
                );
                assert_eq!(
                    db_fresh.get_account(beneficiary)?.info.balance,
                    db_ref.get_account(beneficiary)?.info.balance,
                    "{fork:?} revert={revert_flag} beneficiary balance"
                );
                if revert_flag == 1 {
                    assert!(!rep_fresh.is_success());
                    assert_eq!(rep_fresh.gas_refunded, 0);
                    assert!(rep_fresh.logs.is_empty());
                }
            }
        }
        Ok(())
    }

    #[test]
    fn call_positive_value_empty_account_elision_preserves_transfers_logs_and_revert()
    -> Result<(), VMError> {
        let one_ether = U256::from(10u64).pow(U256::from(18));
        let caller = addr(RECIPIENT);
        let empty_eoa = Address::from_low_u64_be(0xCAFE);

        // Contract calls `empty_eoa` with value = 777 wei (CALL), stores return flag in slot 0,
        // and reverts if calldata[0] == 1.
        //   PUSH1 0; PUSH1 0; PUSH1 0; PUSH1 0; PUSH2 0x0309; PUSH2 0xCAFE; GAS; CALL
        //   PUSH1 0; SSTORE
        //   PUSH1 0; CALLDATALOAD; PUSH1 0; BYTE; ISZERO; PUSH1 0x20; JUMPI
        //   PUSH1 0; PUSH1 0; REVERT
        //   JUMPDEST; STOP
        let bytecode: Vec<u8> = vec![
            0x60, 0x00, 0x60, 0x00, 0x60, 0x00, 0x60,
            0x00, // retSize, retOff, argsSize, argsOff
            0x61, 0x03, 0x09, // value = 777
            0x61, 0xca, 0xfe, // to = 0xCAFE
            0x5a, // GAS
            0xf1, // CALL
            0x60, 0x00, 0x55, // SSTORE(0, success)
            0x60, 0x00, 0x35, 0x60, 0x00, 0x1a, 0x15, 0x60, 0x22,
            0x57, // if calldata[0]==0 -> 0x22
            0x60, 0x00, 0x60, 0x00, 0xfd, // REVERT
            0x5b, 0x00, // JUMPDEST at 0x22; STOP
        ];
        let code = Code::from_bytecode(Bytes::from(bytecode), ethrex_crypto::native_crypto());

        for fork in [Fork::Prague, Fork::Amsterdam] {
            for revert_parent in [false, true] {
                let accounts: FxHashMap<Address, Account> = [
                    (
                        addr(ORIGIN),
                        Account::new(one_ether, Code::default(), 0, FxHashMap::default()),
                    ),
                    (
                        caller,
                        Account::new(U256::from(10_000u64), code.clone(), 1, FxHashMap::default()),
                    ),
                ]
                .into_iter()
                .collect();
                let mut db =
                    GeneralizedDatabase::new_with_account_state(Arc::new(EmptyDb), accounts);
                let tx = Transaction::EIP2930Transaction(EIP2930Transaction {
                    to: TxKind::Call(caller),
                    data: Bytes::from(vec![u8::from(revert_parent)]),
                    gas_limit: 1_000_000,
                    ..Default::default()
                });
                let mut env = environment(fork);
                env.block_gas_limit = 30_000_000;
                env.gas_limit = 1_000_000;
                let mut scratch = VmScratch::new();
                let mut vm = VM::new_with_scratch(
                    env,
                    &mut db,
                    &tx,
                    LevmCallTracer::disabled(),
                    VMType::L1,
                    ethrex_crypto::native_crypto(),
                    None,
                    &mut scratch,
                )?;
                let report = vm.execute_fresh()?;
                vm.reclaim_into_scratch(&mut scratch);

                if revert_parent {
                    assert!(!report.is_success(), "{fork:?}");
                    assert!(report.logs.is_empty(), "{fork:?} reverted tx emits no logs");
                    assert_eq!(
                        db.get_account(empty_eoa)?.info.balance,
                        U256::zero(),
                        "{fork:?} parent revert must roll back elided positive-value transfer"
                    );
                    assert_eq!(
                        db.get_account(caller)?.info.balance,
                        U256::from(10_000u64),
                        "{fork:?} parent revert must restore caller balance"
                    );
                } else {
                    assert!(report.is_success(), "{fork:?}");
                    assert_eq!(
                        db.get_account(empty_eoa)?.info.balance,
                        U256::from(777u64),
                        "{fork:?} elided positive-value CALL must credit empty recipient"
                    );
                    assert_eq!(
                        db.get_account(caller)?.info.balance,
                        U256::from(10_000u64 - 777u64),
                        "{fork:?} elided positive-value CALL must debit caller"
                    );
                    assert_eq!(
                        db.current_accounts_state[&caller]
                            .storage
                            .get(&H256::zero()),
                        Some(&U256::one()),
                        "{fork:?} elided CALL must push SUCCESS"
                    );
                    if fork >= Fork::Amsterdam {
                        assert_eq!(
                            report.logs.len(),
                            1,
                            "Amsterdam EIP-7708 must still emit Transfer log on elided positive-value CALL"
                        );
                    } else {
                        assert!(report.logs.is_empty(), "{fork:?}");
                    }
                }
            }
        }
        Ok(())
    }

    #[test]
    fn transient_storage_nested_checkpoints_dedup_inline_and_overflow() {
        let addr_a = Address::from_low_u64_be(0x1111);
        let addr_b = Address::from_low_u64_be(0x2222);

        // Test both inline (<= 8 keys) and overflow (> 8 keys, e.g. 16 keys).
        for num_keys in [4usize, 8usize, 16usize] {
            let mut sub = Substate::from_accesses(
                Fork::Osaka,
                AccessedAddresses::default(),
                AccessedStorageSlots::default(),
            );
            let keys: Vec<U256> = (1..=num_keys).map(|i| U256::from(i as u64)).collect();

            // Absent zero write is a no-op and must not dirty storage.
            sub.set_transient(&addr_a, &keys[0], U256::zero());
            assert!(sub.transient_storage.is_empty());

            // Root writes (depth 0, no checkpoint).
            for (i, k) in keys.iter().enumerate() {
                sub.set_transient(&addr_a, k, U256::from((i as u64) + 10));
            }
            assert_eq!(sub.transient_storage.is_inline(), num_keys <= 8);

            // Depth 1: overwrite each key multiple times (tests journal_epoch dedup & no-op skip).
            sub.push_backup();
            let j_before = sub.transient_journal.len();
            for (i, k) in keys.iter().enumerate() {
                let v1 = U256::from((i as u64) + 100);
                let v2 = U256::from((i as u64) + 200);
                sub.set_transient(&addr_a, k, v1);
                sub.set_transient(&addr_a, k, v1); // no-op
                sub.set_transient(&addr_a, k, v2); // same epoch -> deduped
            }
            // At most 1 journal entry per distinct key within depth 1!
            assert_eq!(
                sub.transient_journal.len() - j_before,
                num_keys,
                "num_keys={num_keys}: journal_epoch dedup must record at most 1 undo entry per key"
            );

            // Depth 2: overwrite again, insert new addr_b key, clear existing key to 0, then REVERT.
            sub.push_backup();
            sub.set_transient(&addr_a, &keys[0], U256::zero());
            sub.set_transient(&addr_a, &keys[0], U256::from(999u64));
            sub.set_transient(&addr_a, &keys[0], U256::zero());
            sub.set_transient(&addr_b, &U256::from(55u64), U256::from(555u64));
            assert_eq!(sub.get_transient(&addr_a, &keys[0]), U256::zero());
            assert_eq!(
                sub.get_transient(&addr_b, &U256::from(55u64)),
                U256::from(555u64)
            );
            sub.revert_backup();

            // After depth 2 revert, depth 1 values must be intact and addr_b key gone.
            assert_eq!(sub.get_transient(&addr_a, &keys[0]), U256::from(200u64));
            assert_eq!(sub.get_transient(&addr_b, &U256::from(55u64)), U256::zero());

            // Depth 2b: overwrite again AFTER depth 2 revert, then COMMIT into depth 1!
            sub.push_backup();
            sub.set_transient(&addr_a, &keys[0], U256::from(777u64));
            sub.set_transient(&addr_b, &U256::from(77u64), U256::from(888u64));
            sub.commit_backup();

            // Depth 1 re-overwrites keys[0] after child commit, then depth 1 REVERTS all the way!
            sub.set_transient(&addr_a, &keys[0], U256::from(1234u64));
            assert_eq!(sub.get_transient(&addr_a, &keys[0]), U256::from(1234u64));
            sub.revert_backup();

            // Everything must be restored to exact depth-0 values!
            for (i, k) in keys.iter().enumerate() {
                assert_eq!(
                    sub.get_transient(&addr_a, k),
                    U256::from((i as u64) + 10),
                    "num_keys={num_keys} key {i} after outer revert"
                );
            }
            assert_eq!(sub.get_transient(&addr_b, &U256::from(77u64)), U256::zero());

            // Test clear_transient_storage inside nested checkpoint then revert.
            sub.push_backup();
            sub.clear_transient_storage();
            for k in &keys {
                assert_eq!(sub.get_transient(&addr_a, k), U256::zero());
            }
            sub.set_transient(&addr_a, &keys[0], U256::from(42u64));
            sub.revert_backup();
            for (i, k) in keys.iter().enumerate() {
                assert_eq!(
                    sub.get_transient(&addr_a, k),
                    U256::from((i as u64) + 10),
                    "num_keys={num_keys} key {i} after clear_transient_storage revert"
                );
            }
        }

        // Spilling to overflow inside a child and reverting all entries transitions to
        // `TRANSIENT_SPILLED_EMPTY`: `TLOAD` returns zero directly without probing `overflow`
        // (or calling `op_tload_lookup`), while repeated spill-and-revert sibling frames write
        // directly into the already-allocated `overflow` map without repeating the 8-entry
        // inline migration.
        let mut spilled_empty = Substate::default();
        for _ in 0..3 {
            spilled_empty.push_backup();
            for i in 0..10u64 {
                spilled_empty.set_transient(&addr_a, &U256::from(i), U256::from(i + 1));
            }
            assert!(spilled_empty.transient_storage.is_spilled());
            assert!(!spilled_empty.transient_storage.is_spilled_empty());
            spilled_empty.revert_backup();
            assert!(spilled_empty.transient_storage.is_empty());
            assert!(
                spilled_empty.transient_storage.is_spilled_empty(),
                "reverting all spilled entries must enter TRANSIENT_SPILLED_EMPTY fast path"
            );
            assert_eq!(
                spilled_empty.get_transient(&addr_a, &U256::from(0u64)),
                U256::zero()
            );
        }
        // Writing a single key after `TRANSIENT_SPILLED_EMPTY` transitions cleanly back to
        // non-empty spilled mode and reads back accurately.
        spilled_empty.set_transient(&addr_a, &U256::from(1u64), U256::from(99u64));
        assert!(spilled_empty.transient_storage.is_spilled());
        assert!(!spilled_empty.transient_storage.is_spilled_empty());
        assert_eq!(
            spilled_empty.get_transient(&addr_a, &U256::from(1u64)),
            U256::from(99u64)
        );
        spilled_empty.clear_for_pool();
        assert!(
            !spilled_empty.transient_storage.is_spilled(),
            "clear_for_pool must reset spilled marker back to inline mode"
        );
    }

    #[test]
    fn deep_call_revert_64_state_gas_staticcall_warm_bal_and_tstore_soundness()
    -> Result<(), VMError> {
        use ethrex_common::types::block_access_list::BlockAccessListRecorder;

        let sender = Address::from_low_u64_be(0x1001);
        let root_addr = Address::from_low_u64_be(0x2001);
        let worker_addr = Address::from_low_u64_be(0x2002);
        let cold_target = Address::from_low_u64_be(0x2003);

        // Worker contract (recursive depth in calldata[0..32]):
        // 1. SSTORE(depth, depth + 1)
        // 2. TSTORE(0, depth + 10); TSTORE(0, depth + 20)
        // 3. If depth == 0: REVERT(0, 0)
        // 4. MSTORE(0, depth - 1); CALL(gas, ADDRESS, 0, 0, 32, 0, 0); POP
        // 5. SSTORE(0x100 + depth, TLOAD(0))  -- observes transient rollback after reverted child!
        // 6. If depth == 32: REVERT(0, 0)     -- reverts depths 1..=32 (storage + transient)!
        // 7. STOP
        let mut worker_code: Vec<u8> = vec![
            0x5f, 0x35, // PUSH0 CALLDATALOAD -> [depth]
            // SSTORE(depth, depth + 1)
            0x80, 0x60, 0x01, 0x01, 0x81, 0x55, // DUP1 PUSH1 1 ADD DUP2 SSTORE -> [depth]
            // TSTORE(0, depth + 10); TSTORE(0, depth + 20)
            0x80, 0x60, 0x0a, 0x01, 0x5f, 0x5d, // [depth]
            0x80, 0x60, 0x14, 0x01, 0x5f, 0x5d, // [depth]
            // if depth == 0 -> jump to revert
            0x80, 0x15, 0x60, 0x00, 0x57, // DUP1 ISZERO PUSH1 <rev> JUMPI (imm at idx 23)
            // MSTORE(0, depth - 1)
            0x60, 0x01, 0x81, 0x03, 0x5f, 0x52, // PUSH1 1 DUP2 SUB PUSH0 MSTORE -> [depth]
            // CALL(gas, ADDRESS, 0, 0, 32, 0, 0), POP
            0x5f, 0x5f, 0x60, 0x20, 0x5f, 0x5f, 0x30, 0x5a, 0xf1, 0x50,
            // if depth == 32 -> jump to revert (unwinds depths 1..=32 storage + transient)
            0x80, 0x60, 0x20, 0x14, 0x60, 0x00,
            0x57, // DUP1 PUSH1 32 EQ PUSH1 <rev> JUMPI (imm at idx 46)
            // if 32 > depth (i.e. depth < 32) -> jump to done (avoid redundant SSTORE before depth 32 reverts)
            0x80, 0x60, 0x20, 0x11, 0x60, 0x00,
            0x57, // DUP1 PUSH1 32 GT PUSH1 <done> JUMPI (imm at idx 53)
            // For depths 33..=64: SSTORE(0x100 + depth, TLOAD(0)) -> observes transient rollback after depth 32 reverted!
            0x5f, 0x5c, // PUSH0 TLOAD -> [tval, depth]
            0x61, 0x01, 0x00, 0x82,
            0x01, // PUSH2 0x0100 DUP3 ADD -> [0x100 + depth, tval, depth]
            0x55, // SSTORE -> [depth]
        ];
        let done_pc = u8::try_from(worker_code.len()).unwrap();
        worker_code.extend_from_slice(&[0x5b, 0x00]); // JUMPDEST STOP
        let rev_pc = u8::try_from(worker_code.len()).unwrap();
        worker_code[23] = rev_pc;
        worker_code[46] = rev_pc;
        worker_code[53] = done_pc;
        worker_code.extend_from_slice(&[0x5b, 0x5f, 0x5f, 0xfd]); // JUMPDEST PUSH0 PUSH0 REVERT
        assert_eq!(worker_code[usize::from(done_pc)], 0x5b);
        assert_eq!(worker_code[usize::from(rev_pc)], 0x5b);

        // Cold target: warms itself inside STATICCALL, then REVERTS so EIP-2929 warmth MUST roll back!
        // Also tests STATICCALL -> BALANCE(0x2004) -> REVERT.
        let inner_cold = Address::from_low_u64_be(0x2004);
        let cold_target_code: Vec<u8> = vec![
            0x61, 0x20, 0x04, 0x31, 0x50, // PUSH2 0x2004 BALANCE POP (warms 0x2004)
            0x5f, 0x5f, 0xfd, // REVERT
        ];

        // Root contract:
        // 1. STATICCALL(gas, 0x2003, 0, 0, 0, 0) -> reverts, so 0x2004 MUST remain cold!
        // 2. Measure gas of BALANCE(0x2004) (must cost COLD = 2600, not WARM = 100!) -> SSTORE(0x99, gas_delta)
        // 3. MSTORE(0, 64); CALL(gas, 0x2002, 0, 0, 32, 0, 0) -> POP
        // 4. SSTORE(0x98, TLOAD(0)) -> worker's TSTORE is in worker's address, root's TLOAD(0) == 0
        // 5. STOP
        let root_code: Vec<u8> = vec![
            0x5f, 0x5f, 0x5f, 0x5f, 0x61, 0x20, 0x03, 0x5a, 0xfa,
            0x50, // STATICCALL 0x2003, POP
            0x5a, // GAS (before)
            0x61, 0x20, 0x04, 0x31, 0x50, // PUSH2 0x2004 BALANCE POP
            0x5a, // GAS (after)
            0x90, 0x03, // SWAP1 SUB -> gas_before - gas_after
            0x60, 0x99, 0x55, // SSTORE(0x99, gas_delta)
            0x60, 0x40, 0x5f, 0x52, // MSTORE(0, 64)
            0x5f, 0x5f, 0x60, 0x20, 0x5f, 0x5f, 0x61, 0x20, 0x02, 0x5a, 0xf1,
            0x50, // CALL 0x2002
            0x5f, 0x5c, 0x60, 0x98, 0x55, // SSTORE(0x98, TLOAD(0))
            0x00, // STOP
        ];

        // Run under BOTH Amsterdam (with BAL recorder) and Prague (without BAL), and compare
        // TCO vs traced (non-TCO) execution!
        for fork in [Fork::Prague, Fork::Amsterdam] {
            let mut results = Vec::new();
            for enable_trace in [false, true] {
                let mut cache = FxHashMap::default();
                cache.insert(
                    sender,
                    ethrex_common::types::Account::new(
                        U256::from(10_u128.pow(24)),
                        Code::default(),
                        0,
                        FxHashMap::default(),
                    ),
                );
                cache.insert(
                    root_addr,
                    ethrex_common::types::Account::new(
                        U256::zero(),
                        Code::from_bytecode(
                            Bytes::from(root_code.clone()),
                            &ethrex_crypto::NativeCrypto,
                        ),
                        1,
                        FxHashMap::default(),
                    ),
                );
                cache.insert(
                    worker_addr,
                    ethrex_common::types::Account::new(
                        U256::zero(),
                        Code::from_bytecode(
                            Bytes::from(worker_code.clone()),
                            &ethrex_crypto::NativeCrypto,
                        ),
                        1,
                        FxHashMap::default(),
                    ),
                );
                cache.insert(
                    cold_target,
                    ethrex_common::types::Account::new(
                        U256::zero(),
                        Code::from_bytecode(
                            Bytes::from(cold_target_code.clone()),
                            &ethrex_crypto::NativeCrypto,
                        ),
                        1,
                        FxHashMap::default(),
                    ),
                );
                cache.insert(
                    inner_cold,
                    ethrex_common::types::Account::new(
                        U256::from(1234u64),
                        Code::default(),
                        1,
                        FxHashMap::default(),
                    ),
                );
                let mut db = GeneralizedDatabase::new_with_account_state(Arc::new(EmptyDb), cache);
                if fork >= Fork::Amsterdam {
                    db.bal_recorder = Some(BlockAccessListRecorder::new());
                }
                let tx = Transaction::EIP2930Transaction(EIP2930Transaction {
                    to: TxKind::Call(root_addr),
                    gas_limit: 16_000_000,
                    ..Default::default()
                });
                let env = Environment {
                    origin: sender,
                    gas_limit: 16_000_000,
                    block_gas_limit: 30_000_000,
                    config: crate::EVMConfig::new(fork, crate::EVMConfig::canonical_values(fork)),
                    disable_nonce_check: true,
                    disable_balance_check: true,
                    ..Default::default()
                };
                let mut vm = VM::new(
                    env,
                    &mut db,
                    &tx,
                    LevmCallTracer::disabled(),
                    VMType::L1,
                    &ethrex_crypto::NativeCrypto,
                    None,
                )?;
                if enable_trace {
                    vm.opcode_tracer.active = true;
                }
                let report = vm.execute()?;
                assert!(report.is_success(), "{fork:?} trace={enable_trace}");
                // All child BAL checkpoints must have been released on commit/revert (no leak).
                assert!(
                    vm.state_journal.bal_checkpoints_len() <= 1,
                    "{fork:?} trace={enable_trace}: child BAL checkpoints leaked: {}",
                    vm.state_journal.bal_checkpoints_len()
                );

                // 1. STATICCALL revert rolled back EIP-2929 warmth of `inner_cold`:
                // GAS(2) + PUSH2(3) + BALANCE(2600 cold) + POP(2) = 2607 (vs 107 if wrongly warm!).
                let gas_delta = db.current_accounts_state[&root_addr]
                    .storage
                    .get(&H256::from_low_u64_be(0x99))
                    .copied()
                    .unwrap_or_default();
                assert!(
                    gas_delta >= U256::from(2600u64),
                    "{fork:?} trace={enable_trace}: inner_cold must still be COLD after reverted STATICCALL, gas_delta={gas_delta}"
                );
                // Root's own TLOAD(0) MUST remain 0 (worker's TSTORE is isolated by address).
                let root_tload = db.current_accounts_state[&root_addr]
                    .storage
                    .get(&H256::from_low_u64_be(0x98))
                    .copied()
                    .unwrap_or_default();
                assert_eq!(
                    root_tload,
                    U256::zero(),
                    "{fork:?} trace={enable_trace}: root TLOAD(0) must be isolated from worker"
                );

                // 2. Depths 0..=32 reverted -> storage slots 0..=32 and 0x100+d on worker MUST be 0!
                for d in 0..=32u64 {
                    let v = db.current_accounts_state[&worker_addr]
                        .storage
                        .get(&H256::from_low_u64_be(d))
                        .copied()
                        .unwrap_or_default();
                    assert_eq!(
                        v,
                        U256::zero(),
                        "{fork:?} trace={enable_trace}: reverted depth {d} slot must be 0"
                    );
                    let tv = db.current_accounts_state[&worker_addr]
                        .storage
                        .get(&H256::from_low_u64_be(0x100 + d))
                        .copied()
                        .unwrap_or_default();
                    assert_eq!(
                        tv,
                        U256::zero(),
                        "{fork:?} trace={enable_trace}: reverted depth {d} tload-audit slot must be 0"
                    );
                }
                // 3. Depths 33..=64 committed -> storage slots 33..=64 MUST be d + 1,
                //    AND depth 33..=64 observed TLOAD(0) == 53 (33 + 20) after depth 32 reverted!
                for d in 33..=64u64 {
                    let v = db.current_accounts_state[&worker_addr]
                        .storage
                        .get(&H256::from_low_u64_be(d))
                        .copied()
                        .unwrap_or_default();
                    assert_eq!(
                        v,
                        U256::from(d + 1),
                        "{fork:?} trace={enable_trace}: committed depth {d} slot must be {}",
                        d + 1
                    );
                    let tv = db.current_accounts_state[&worker_addr]
                        .storage
                        .get(&H256::from_low_u64_be(0x100 + d))
                        .copied()
                        .unwrap_or_default();
                    assert_eq!(
                        tv,
                        U256::from(53u64),
                        "{fork:?} trace={enable_trace}: depth {d} must observe rolled-back TLOAD(0)==53"
                    );
                }
                // 4. On Amsterdam, explicitly inspect the built BAL:
                //    - `cold_target` and `inner_cold` MUST be present as touched addresses,
                //    - `worker_addr` MUST NOT have reverted slots (0..=32) in `storage_changes`,
                //    - `worker_addr` MUST have reverted slots (0..=32) in `storage_reads`,
                //    - `worker_addr` MUST have committed slots (33..=64 and 0x100+33..=0x100+64)
                //      in `storage_changes` with exact post-values.
                let bal_hash = if let Some(recorder) = db.bal_recorder.take() {
                    let bal = recorder.build();
                    let accounts = bal.accounts();
                    assert!(
                        accounts.iter().any(|a| a.address == cold_target),
                        "{fork:?} trace={enable_trace}: BAL missing touched cold_target"
                    );
                    assert!(
                        accounts.iter().any(|a| a.address == inner_cold),
                        "{fork:?} trace={enable_trace}: BAL missing touched inner_cold"
                    );
                    let worker_bal = accounts
                        .iter()
                        .find(|a| a.address == worker_addr)
                        .expect("BAL missing worker_addr");
                    for d in 0..=32u64 {
                        let slot = U256::from(d);
                        assert!(
                            !worker_bal.storage_changes.iter().any(|sc| sc.slot == slot),
                            "{fork:?} trace={enable_trace}: BAL must not record reverted write slot {d}"
                        );
                        assert!(
                            worker_bal.storage_reads.contains(&slot),
                            "{fork:?} trace={enable_trace}: BAL must retain reverted write slot {d} as read"
                        );
                    }
                    for d in 33..=64u64 {
                        let slot = U256::from(d);
                        let sc = worker_bal
                            .storage_changes
                            .iter()
                            .find(|sc| sc.slot == slot)
                            .unwrap_or_else(|| panic!("BAL missing committed slot {d}"));
                        assert_eq!(
                            sc.slot_changes.last().map(|c| c.post_value),
                            Some(U256::from(d + 1)),
                            "{fork:?} trace={enable_trace}: BAL post_value mismatch for slot {d}"
                        );
                        let tslot = U256::from(0x100 + d);
                        let tsc = worker_bal
                            .storage_changes
                            .iter()
                            .find(|sc| sc.slot == tslot)
                            .unwrap_or_else(|| panic!("BAL missing committed tload slot {tslot}"));
                        assert_eq!(
                            tsc.slot_changes.last().map(|c| c.post_value),
                            Some(U256::from(53u64)),
                            "{fork:?} trace={enable_trace}: BAL post_value mismatch for tload slot {tslot}"
                        );
                    }
                    Some(bal.compute_hash(&ethrex_crypto::NativeCrypto))
                } else {
                    None
                };
                results.push((report.gas_used, gas_delta, bal_hash));
            }
            // TCO and traced non-TCO must agree bit-for-bit on gas_used, gas_delta, and BAL hash!
            assert_eq!(
                results[0], results[1],
                "{fork:?}: TCO vs traced execution diverged"
            );
        }
        Ok(())
    }

    #[test]
    fn fused_prepare_execution_preserves_error_ordering_and_observers() -> Result<(), VMError> {
        use crate::db::Database;
        use crate::db::gen_db::{TxReads, TxTouched};
        use crate::errors::TxValidationError;
        use ethrex_common::types::block_access_list::BlockAccessListRecorder;
        use ethrex_common::types::{AccountState, EIP1559Transaction};

        let sender = addr(0x5501);
        let recipient = addr(0x5502);

        struct CustomDb {
            sender: Address,
            sender_state: AccountState,
            fail_sender_read: bool,
            recipient: Address,
            recipient_code: Code,
        }
        impl Database for CustomDb {
            fn get_account_state(&self, a: Address) -> Result<AccountState, DatabaseError> {
                if a == self.sender {
                    if self.fail_sender_read {
                        return Err(DatabaseError::Custom("sender read failed".to_owned()));
                    }
                    return Ok(self.sender_state);
                }
                if a == self.recipient {
                    return Ok(AccountState {
                        nonce: 1,
                        balance: U256::from(100u64),
                        storage_root: *ethrex_common::constants::EMPTY_TRIE_HASH,
                        code_hash: self.recipient_code.hash,
                    });
                }
                Ok(AccountState::default())
            }
            fn get_storage_value(&self, _: Address, _: H256) -> Result<U256, DatabaseError> {
                Ok(U256::zero())
            }
            fn get_block_hash(&self, _: u64) -> Result<H256, DatabaseError> {
                Ok(H256::zero())
            }
            fn get_chain_config(&self) -> Result<ChainConfig, DatabaseError> {
                Ok(ChainConfig::default())
            }
            fn get_account_code(&self, code_hash: H256) -> Result<Code, DatabaseError> {
                if code_hash == self.recipient_code.hash {
                    return Ok(self.recipient_code.clone());
                }
                Ok(Code::default())
            }
            fn get_code_metadata(&self, code_hash: H256) -> Result<CodeMetadata, DatabaseError> {
                if code_hash == self.recipient_code.hash {
                    return Ok(CodeMetadata {
                        length: u64::try_from(self.recipient_code.len()).unwrap_or(0),
                    });
                }
                Ok(CodeMetadata { length: 0 })
            }
        }

        // 1. NonceIsMax takes precedence over NonceMismatch (step 7), and because step 3
        //    already debited the sender in place, the abort guard rolls back both account
        //    balance and BAL while preserving exact `tx_touched` semantics.
        {
            let mut db = GeneralizedDatabase::new(Arc::new(CustomDb {
                sender,
                sender_state: AccountState {
                    nonce: u64::MAX,
                    balance: U256::from(10_000_000_000u64),
                    storage_root: *ethrex_common::constants::EMPTY_TRIE_HASH,
                    code_hash: *ethrex_common::constants::EMPTY_KECCAK_HASH,
                },
                fail_sender_read: false,
                recipient,
                recipient_code: Code::default(),
            }));
            db.tx_touched = Some(TxTouched::default());
            db.bal_recorder = Some(BlockAccessListRecorder::new());
            db.set_bal_index(1);
            let tx = Transaction::EIP1559Transaction(EIP1559Transaction {
                chain_id: 1,
                nonce: 0,
                max_priority_fee_per_gas: U256::from(1u64),
                max_fee_per_gas: U256::from(10u64),
                gas_limit: 21_000,
                to: TxKind::Call(recipient),
                value: U256::from(1u64),
                ..Default::default()
            });
            let mut env = environment(Fork::Osaka);
            env.origin = sender;
            env.gas_limit = 21_000;
            env.block_gas_limit = 30_000_000;
            env.gas_price = U256::from(10u64);
            env.base_fee_per_gas = U256::from(9u64);
            env.tx_max_fee_per_gas = Some(U256::from(10u64));
            env.tx_max_priority_fee_per_gas = Some(U256::from(1u64));
            env.tx_nonce = 0;
            let mut vm = VM::new(
                env,
                &mut db,
                &tx,
                LevmCallTracer::disabled(),
                VMType::L1,
                &ethrex_crypto::NativeCrypto,
                None,
            )?;
            let err = vm.execute().err();
            assert_eq!(err, Some(VMError::from(TxValidationError::NonceIsMax)));
            // Abort guard rolled back the step-3 sender balance deduction and BAL mutations.
            assert_eq!(
                db.get_account(sender)?.info.balance,
                U256::from(10_000_000_000u64)
            );
            assert_eq!(db.get_account(sender)?.info.nonce, u64::MAX);
            let touched = db
                .tx_touched
                .as_ref()
                .ok_or_else(|| InternalError::Custom("tx_touched missing".to_owned()))?;
            assert!(touched.accounts.contains(&sender));
            let recorder = db
                .bal_recorder
                .take()
                .ok_or_else(|| InternalError::Custom("bal_recorder missing".to_owned()))?;
            assert!(recorder.build().accounts().is_empty());
        }

        // 1b. A failing sender DB read propagates InternalError::Database BEFORE early gas
        //     rejection (IntrinsicGasTooLow), preserving exact base error ordering.
        {
            let mut db = GeneralizedDatabase::new(Arc::new(CustomDb {
                sender,
                sender_state: AccountState::default(),
                fail_sender_read: true,
                recipient,
                recipient_code: Code::default(),
            }));
            let tx = Transaction::EIP1559Transaction(EIP1559Transaction {
                chain_id: 1,
                nonce: 0,
                max_priority_fee_per_gas: U256::from(1u64),
                max_fee_per_gas: U256::from(10u64),
                gas_limit: 1_000, // below 21_000 intrinsic gas
                to: TxKind::Call(recipient),
                value: U256::zero(),
                ..Default::default()
            });
            let mut env = environment(Fork::Osaka);
            env.origin = sender;
            env.gas_limit = 1_000;
            env.block_gas_limit = 30_000_000;
            env.gas_price = U256::from(10u64);
            env.base_fee_per_gas = U256::from(9u64);
            env.tx_max_fee_per_gas = Some(U256::from(10u64));
            env.tx_max_priority_fee_per_gas = Some(U256::from(1u64));
            let mut vm = VM::new(
                env,
                &mut db,
                &tx,
                LevmCallTracer::disabled(),
                VMType::L1,
                &ethrex_crypto::NativeCrypto,
                None,
            )?;
            let err = vm.execute().err();
            assert_eq!(
                err,
                Some(VMError::from(DatabaseError::Custom(
                    "sender read failed".to_owned()
                ))),
                "sender DB error must not be masked by early gas validation"
            );
        }

        // 1c. Step (1) GasLimitPriceProductOverflow precedes affordability / max-blob overflow
        //     and leaves `tx_reads.min_balances` untouched.
        {
            let mut db = GeneralizedDatabase::new(Arc::new(CustomDb {
                sender,
                sender_state: AccountState {
                    nonce: 0,
                    balance: U256::MAX,
                    storage_root: *ethrex_common::constants::EMPTY_TRIE_HASH,
                    code_hash: *ethrex_common::constants::EMPTY_KECCAK_HASH,
                },
                fail_sender_read: false,
                recipient,
                recipient_code: Code::default(),
            }));
            db.tx_reads = Some(TxReads::default());
            let tx = Transaction::EIP1559Transaction(EIP1559Transaction {
                chain_id: 1,
                nonce: 0,
                max_priority_fee_per_gas: U256::from(1u64),
                max_fee_per_gas: U256::from(10u64),
                gas_limit: 21_000,
                to: TxKind::Call(recipient),
                value: U256::zero(),
                ..Default::default()
            });
            let mut env = environment(Fork::Osaka);
            env.origin = sender;
            env.gas_limit = 21_000;
            env.block_gas_limit = 30_000_000;
            env.gas_price = U256::MAX; // gas_price * gas_limit overflows at step (1)
            env.tx_blob_hashes = vec![H256::zero()];
            env.tx_max_fee_per_blob_gas = Some(U256::MAX); // would overflow get_max_blob_gas_price
            let mut vm = VM::new(
                env,
                &mut db,
                &tx,
                LevmCallTracer::disabled(),
                VMType::L1,
                &ethrex_crypto::NativeCrypto,
                None,
            )?;
            let err = vm.execute().err();
            assert_eq!(
                err,
                Some(VMError::from(
                    TxValidationError::GasLimitPriceProductOverflow
                ))
            );
            let reads = db
                .tx_reads
                .as_ref()
                .ok_or_else(|| InternalError::Custom("tx_reads missing".to_owned()))?;
            assert!(reads.accounts.contains_key(&sender));
            assert!(!reads.min_balances.contains_key(&sender));
        }

        // 1d. Step (4) InsufficientMaxFeePerGas fails AFTER step (3) debit and BEFORE step (7),
        //     pinning step-3 `tx_touched` recording and abort-guard balance/BAL rollback.
        {
            let mut db = GeneralizedDatabase::new(Arc::new(CustomDb {
                sender,
                sender_state: AccountState {
                    nonce: 0,
                    balance: U256::from(10_000_000_000u64),
                    storage_root: *ethrex_common::constants::EMPTY_TRIE_HASH,
                    code_hash: *ethrex_common::constants::EMPTY_KECCAK_HASH,
                },
                fail_sender_read: false,
                recipient,
                recipient_code: Code::default(),
            }));
            db.tx_touched = Some(TxTouched::default());
            db.bal_recorder = Some(BlockAccessListRecorder::new());
            db.set_bal_index(1);
            let tx = Transaction::EIP1559Transaction(EIP1559Transaction {
                chain_id: 1,
                nonce: 0,
                max_priority_fee_per_gas: U256::from(1u64),
                max_fee_per_gas: U256::from(5u64),
                gas_limit: 21_000,
                to: TxKind::Call(recipient),
                value: U256::from(1u64),
                ..Default::default()
            });
            let mut env = environment(Fork::Osaka);
            env.origin = sender;
            env.gas_limit = 21_000;
            env.block_gas_limit = 30_000_000;
            env.gas_price = U256::from(5u64);
            env.base_fee_per_gas = U256::from(10u64); // max_fee (5) < base_fee (10) -> step (4)
            env.tx_max_fee_per_gas = Some(U256::from(5u64));
            env.tx_max_priority_fee_per_gas = Some(U256::from(1u64));
            let mut vm = VM::new(
                env,
                &mut db,
                &tx,
                LevmCallTracer::disabled(),
                VMType::L1,
                &ethrex_crypto::NativeCrypto,
                None,
            )?;
            let err = vm.execute().err();
            assert_eq!(
                err,
                Some(VMError::from(TxValidationError::InsufficientMaxFeePerGas))
            );
            assert_eq!(
                db.get_account(sender)?.info.balance,
                U256::from(10_000_000_000u64)
            );
            let touched = db
                .tx_touched
                .as_ref()
                .ok_or_else(|| InternalError::Custom("tx_touched missing".to_owned()))?;
            assert!(touched.accounts.contains(&sender));
            let recorder = db
                .bal_recorder
                .take()
                .ok_or_else(|| InternalError::Custom("bal_recorder missing".to_owned()))?;
            assert!(recorder.build().accounts().is_empty());
        }

        // 2. Nonzero-value call to contract with tx_reads, tx_touched, and BAL recorder:
        //    verifies fused sender (3->1) and fused recipient (2->1) record exact pre-debit
        //    snapshots, max-fee affordability bounds, and post-execution balances.
        {
            // Contract returns 0x55 (32 bytes): PUSH1 0x55, PUSH0, MSTORE, PUSH1 32, PUSH0, RETURN
            let recipient_code = Code::from_bytecode(
                Bytes::from_static(&[0x60, 0x55, 0x5f, 0x52, 0x60, 0x20, 0x5f, 0xf3]),
                &ethrex_crypto::NativeCrypto,
            );
            let initial_sender_balance = U256::from(1_000_000_000u64);
            let mut db = GeneralizedDatabase::new(Arc::new(CustomDb {
                sender,
                sender_state: AccountState {
                    nonce: 7,
                    balance: initial_sender_balance,
                    storage_root: *ethrex_common::constants::EMPTY_TRIE_HASH,
                    code_hash: *ethrex_common::constants::EMPTY_KECCAK_HASH,
                },
                fail_sender_read: false,
                recipient,
                recipient_code,
            }));
            db.tx_reads = Some(TxReads::default());
            db.tx_touched = Some(TxTouched::default());
            db.bal_recorder = Some(BlockAccessListRecorder::new());
            db.set_bal_index(1);
            let tx = Transaction::EIP1559Transaction(EIP1559Transaction {
                chain_id: 1,
                nonce: 7,
                max_priority_fee_per_gas: U256::from(1u64),
                max_fee_per_gas: U256::from(20u64), // distinct from effective gas_price (10)
                gas_limit: 100_000,
                to: TxKind::Call(recipient),
                value: U256::from(500u64),
                ..Default::default()
            });
            let mut env = environment(Fork::Osaka);
            env.origin = sender;
            env.gas_limit = 100_000;
            env.block_gas_limit = 30_000_000;
            env.gas_price = U256::from(10u64);
            env.base_fee_per_gas = U256::from(9u64);
            env.tx_max_fee_per_gas = Some(U256::from(20u64));
            env.tx_max_priority_fee_per_gas = Some(U256::from(1u64));
            env.tx_nonce = 7;
            let mut vm = VM::new(
                env,
                &mut db,
                &tx,
                LevmCallTracer::disabled(),
                VMType::L1,
                &ethrex_crypto::NativeCrypto,
                None,
            )?;
            let report = vm.execute()?;
            assert!(report.is_success());
            assert_eq!(report.output.len(), 32);
            assert_eq!(U256::from_big_endian(&report.output), U256::from(0x55u64));

            let expected_sender_post_balance = initial_sender_balance
                .saturating_sub(U256::from(500u64))
                .saturating_sub(U256::from(report.gas_spent).saturating_mul(U256::from(10u64)));
            // Affordability bound uses max_fee_per_gas (20), not effective gas_price (10).
            let expected_min_balance = U256::from(100_000u64 * 20u64 + 500u64);

            let reads = db
                .tx_reads
                .as_ref()
                .ok_or_else(|| InternalError::Custom("tx_reads missing".to_owned()))?;
            let sender_snap = reads
                .accounts
                .get(&sender)
                .ok_or_else(|| InternalError::Custom("sender snapshot missing".to_owned()))?;
            assert_eq!(sender_snap.info.balance, initial_sender_balance);
            assert_eq!(sender_snap.info.nonce, 7);
            let recipient_snap = reads
                .accounts
                .get(&recipient)
                .ok_or_else(|| InternalError::Custom("recipient snapshot missing".to_owned()))?;
            assert_eq!(recipient_snap.info.balance, U256::from(100u64));
            assert_eq!(
                reads.min_balances.get(&sender).copied(),
                Some(expected_min_balance)
            );
            let touched = db
                .tx_touched
                .as_ref()
                .ok_or_else(|| InternalError::Custom("tx_touched missing".to_owned()))?;
            assert!(touched.accounts.contains(&sender));
            assert!(touched.accounts.contains(&recipient));
            assert_eq!(db.get_account(sender)?.info.nonce, 8);
            assert_eq!(
                db.get_account(sender)?.info.balance,
                expected_sender_post_balance
            );
            assert_eq!(db.get_account(recipient)?.info.balance, U256::from(600u64));
            let recorder = db
                .bal_recorder
                .take()
                .ok_or_else(|| InternalError::Custom("bal_recorder missing".to_owned()))?;
            let bal = recorder.build();
            let sender_bal = bal
                .accounts()
                .iter()
                .find(|a| a.address == sender)
                .ok_or_else(|| InternalError::Custom("sender missing from BAL".to_owned()))?;
            assert_eq!(
                sender_bal.nonce_changes.last().map(|c| c.post_nonce),
                Some(8)
            );
            assert_eq!(
                sender_bal.balance_changes.last().map(|c| c.post_balance),
                Some(expected_sender_post_balance)
            );
            let recipient_bal = bal
                .accounts()
                .iter()
                .find(|a| a.address == recipient)
                .ok_or_else(|| InternalError::Custom("recipient missing from BAL".to_owned()))?;
            assert_eq!(
                recipient_bal.balance_changes.last().map(|c| c.post_balance),
                Some(U256::from(600u64))
            );
        }

        // 3. clear_transient_storage -> spill -> revert transitions cleanly through
        //    TRANSIENT_SPILLED_EMPTY back to TRANSIENT_SPILLED when restoring pre-clear entries.
        {
            let mut sub = Substate::default();
            let a = addr(0x5510);
            sub.set_transient(&a, &U256::from(1u64), U256::from(11u64));
            sub.set_transient(&a, &U256::from(2u64), U256::from(22u64));
            assert!(!sub.transient_storage.is_spilled());
            sub.push_backup();
            sub.clear_transient_storage();
            for k in 10..20u64 {
                sub.set_transient(&a, &U256::from(k), U256::from(k.saturating_add(100)));
            }
            assert!(sub.transient_storage.is_spilled());
            sub.revert_backup();
            assert!(!sub.transient_storage.is_spilled_empty());
            assert_eq!(sub.get_transient(&a, &U256::from(1u64)), U256::from(11u64));
            assert_eq!(sub.get_transient(&a, &U256::from(2u64)), U256::from(22u64));
            assert_eq!(sub.get_transient(&a, &U256::from(10u64)), U256::zero());
        }

        Ok(())
    }

    #[test]
    fn create_24kb_data_contract_skips_jumpdest_and_later_call_validates_jumps()
    -> Result<(), VMError> {
        use ethrex_common::types::{EIP1559Transaction, TxKind};

        // Construct a 24 KiB runtime contract whose layout tests BOTH:
        // - Offset 0..4:   CALLDATALOAD(0) + JUMP (jumps to caller-provided target offset)
        // - Offset 4..37:  PUSH32 <32 bytes of 0x5b> (all 0x5b bytes at 5..=36 are INVALID jumpdests)
        // - Offset 37..24565: 0x00 data padding
        // - Offset 24565:  JUMPDEST (0x5b) -> PUSH1 0x42, PUSH0, MSTORE, PUSH1 32, PUSH0, RETURN
        const RUNTIME_LEN: usize = 24 * 1024;
        let mut runtime = vec![0x00u8; RUNTIME_LEN];
        runtime[0] = 0x5f; // PUSH0
        runtime[1] = 0x35; // CALLDATALOAD
        runtime[2] = 0x56; // JUMP
        runtime[3] = 0x00; // STOP
        runtime[4] = 0x7f; // PUSH32
        runtime[5..37].fill(0x5b); // 32 bytes of 0x5b inside PUSH32 immediate (invalid JUMPDESTs)
        let valid_target = RUNTIME_LEN - 11;
        runtime[valid_target] = 0x5b; // JUMPDEST
        runtime[valid_target + 1] = 0x60; // PUSH1
        runtime[valid_target + 2] = 0x42; // 0x42
        runtime[valid_target + 3] = 0x5f; // PUSH0
        runtime[valid_target + 4] = 0x52; // MSTORE
        runtime[valid_target + 5] = 0x60; // PUSH1
        runtime[valid_target + 6] = 0x20; // 32
        runtime[valid_target + 7] = 0x5f; // PUSH0
        runtime[valid_target + 8] = 0xf3; // RETURN

        // Minimal constructor initcode that copies the embedded 24 KiB runtime via CODECOPY and RETURNs it:
        // PUSH2 0x6000, DUP1, PUSH1 12, PUSH0, CODECOPY, PUSH0, RETURN, <runtime>
        let mut initcode = Vec::with_capacity(12 + RUNTIME_LEN);
        initcode.extend_from_slice(&[
            0x61, 0x60, 0x00, // PUSH2 24576
            0x80, // DUP1
            0x60, 0x0c, // PUSH1 12 (offset of runtime in initcode)
            0x5f, // PUSH0 (destOffset = 0)
            0x39, // CODECOPY
            0x5f, // PUSH0
            0xf3, // RETURN
            0x00, 0x00, // padding to offset 12
        ]);
        assert_eq!(initcode.len(), 12);
        initcode.extend_from_slice(&runtime);

        // Factory contract that deploys `initcode` (passed in calldata) via CREATE and returns
        // the deployed address:
        // CALLDATASIZE, PUSH0, PUSH0, CALLDATACOPY, CALLDATASIZE, PUSH0, PUSH0, CREATE,
        // PUSH0, MSTORE, PUSH1 32, PUSH0, RETURN
        let factory_addr = addr(0xfa01);
        let factory_code = Code::from_bytecode(
            Bytes::from_static(&[
                0x36, 0x5f, 0x5f, 0x37, // CALLDATASIZE PUSH0 PUSH0 CALLDATACOPY
                0x36, 0x5f, 0x5f, 0xf0, // CALLDATASIZE PUSH0 PUSH0 CREATE
                0x5f, 0x52, // PUSH0 MSTORE
                0x60, 0x20, 0x5f, 0xf3, // PUSH1 32 PUSH0 RETURN
            ]),
            &ethrex_crypto::NativeCrypto,
        );

        let sender = addr(0x5e01);
        let mut initial = FxHashMap::default();
        initial.insert(
            sender,
            Account {
                info: ethrex_common::types::AccountInfo {
                    balance: U256::from(10u64).pow(U256::from(18u64)),
                    nonce: 0,
                    code_hash: *ethrex_common::constants::EMPTY_KECCAK_HASH,
                },
                code: Code::default(),
                storage: FxHashMap::default(),
            },
        );
        initial.insert(
            factory_addr,
            Account {
                info: ethrex_common::types::AccountInfo {
                    balance: U256::zero(),
                    nonce: 1,
                    code_hash: factory_code.hash,
                },
                code: factory_code,
                storage: FxHashMap::default(),
            },
        );
        let mut db = GeneralizedDatabase::new_with_account_state(Arc::new(EmptyDb), initial);

        let make_env = |nonce: u64, gas_limit: u64| Environment {
            origin: sender,
            tx_nonce: nonce,
            gas_limit,
            block_gas_limit: 30_000_000,
            gas_price: U256::from(1u64),
            base_fee_per_gas: U256::from(1u64),
            config: crate::environment::EVMConfig::new(
                Fork::Prague,
                crate::environment::EVMConfig::canonical_values(Fork::Prague),
            ),
            ..Default::default()
        };

        // 1. Deploy the 24 KiB contract via CREATE (never CALLed yet).
        let deploy_tx = Transaction::EIP1559Transaction(EIP1559Transaction {
            chain_id: 1,
            nonce: 0,
            max_fee_per_gas: U256::from(1u64),
            max_priority_fee_per_gas: U256::from(0u64),
            gas_limit: 10_000_000,
            to: TxKind::Call(factory_addr),
            data: Bytes::from(initcode),
            ..Default::default()
        });
        let report = VM::new(
            make_env(0, 10_000_000),
            &mut db,
            &deploy_tx,
            LevmCallTracer::disabled(),
            VMType::L1,
            &ethrex_crypto::NativeCrypto,
            None,
        )?
        .execute()?;
        assert!(
            report.is_success(),
            "24 KiB CREATE must succeed: {report:?}"
        );
        assert_eq!(report.output.len(), 32);
        let deployed_addr = Address::from_slice(&report.output[12..32]);
        let deployed_hash = db.get_account(deployed_addr)?.info.code_hash;
        let deployed_code = db.codes.get(&deployed_hash).ok_or_else(|| {
            InternalError::Custom("deployed code missing from db.codes".to_owned())
        })?;
        assert_eq!(deployed_code.len(), RUNTIME_LEN);
        assert!(
            !deployed_code.has_computed_jumpdests(),
            "CREATE output must NOT eagerly compute JUMPDEST bitmap before first execution"
        );

        // 2. CALL deployed contract targeting the valid JUMPDEST near 24 KiB -> triggers lazy bitmap & returns 0x42.
        let valid_calldata = U256::from(valid_target).to_big_endian();
        let call_valid_tx = Transaction::EIP1559Transaction(EIP1559Transaction {
            chain_id: 1,
            nonce: 1,
            max_fee_per_gas: U256::from(1u64),
            max_priority_fee_per_gas: U256::from(0u64),
            gas_limit: 500_000,
            to: TxKind::Call(deployed_addr),
            data: Bytes::copy_from_slice(&valid_calldata),
            ..Default::default()
        });
        let valid_report = VM::new(
            make_env(1, 500_000),
            &mut db,
            &call_valid_tx,
            LevmCallTracer::disabled(),
            VMType::L1,
            &ethrex_crypto::NativeCrypto,
            None,
        )?
        .execute()?;
        assert!(
            valid_report.is_success(),
            "CALL to valid JUMPDEST must succeed: {valid_report:?}"
        );
        assert_eq!(
            U256::from_big_endian(&valid_report.output),
            U256::from(0x42u64)
        );
        assert!(
            db.codes
                .get(&deployed_hash)
                .is_some_and(Code::has_computed_jumpdests),
            "CALL execution must lazily populate the JUMPDEST bitmap"
        );

        // 3. CALL deployed contract targeting 0x5b inside PUSH32 immediate (offset 10) -> must halt InvalidJump.
        let invalid_calldata = U256::from(10u64).to_big_endian();
        let call_invalid_tx = Transaction::EIP1559Transaction(EIP1559Transaction {
            chain_id: 1,
            nonce: 2,
            max_fee_per_gas: U256::from(1u64),
            max_priority_fee_per_gas: U256::from(0u64),
            gas_limit: 500_000,
            to: TxKind::Call(deployed_addr),
            data: Bytes::copy_from_slice(&invalid_calldata),
            ..Default::default()
        });
        let invalid_report = VM::new(
            make_env(2, 500_000),
            &mut db,
            &call_invalid_tx,
            LevmCallTracer::disabled(),
            VMType::L1,
            &ethrex_crypto::NativeCrypto,
            None,
        )?
        .execute()?;
        assert_eq!(
            invalid_report.result,
            TxResult::Revert(VMError::ExceptionalHalt(ExceptionalHalt::InvalidJump)),
            "JUMP into PUSH32-masked 0x5b must fail with InvalidJump"
        );

        Ok(())
    }
}
