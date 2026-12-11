use crate::{
    TransientStorage,
    call_frame::{CallFrame, Stack, StateJournal, StateJournalCheckpoint},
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
        default_hook::DefaultHook,
        hook::{Hook, VmHooks},
    },
    memory::{CallData, Memory, ReturnData},
    opcode_tracer::{LevmOpcodeTracer, OpcodeTracerCheckpoint},
    opcodes::OpCodeFn,
    precompiles::{
        self, SIZE_PRECOMPILES_CANCUN, SIZE_PRECOMPILES_PRAGUE, SIZE_PRECOMPILES_PRE_CANCUN,
    },
    tracing::{CallTracerCheckpoint, LevmCallTracer},
    validation_observer::ValidationObserver,
};
use bytes::Bytes;
use ethrex_common::seeded_hash::{SeededHashMap, SeededHashSet};
use ethrex_common::{
    Address, BigEndianHash, H256, U256,
    tracing::CallType,
    types::{
        AccessListEntry, Code, Fork, Frame, FrameFeeBudget, FrameMode, InitcodeBuffer, Log,
        Transaction, TxType, block_access_list::TxCheckpoint, fee_config::FeeConfig,
    },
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

/// `keccak256(b"EIP-8151 vouch")`: the domain separator of the transient storage keys
/// under which an account vouches for a signature `ecrecover` recovers to it.
pub const ECRECOVER_VOUCH_PREFIX: [u8; 32] = [
    0x0a, 0x49, 0xdf, 0x07, 0x1b, 0x52, 0xad, 0x38, 0x5c, 0xf3, 0xb8, 0x68, 0xcf, 0xb9, 0xa2, 0x2d,
    0xcb, 0x15, 0xcf, 0x05, 0x31, 0x6e, 0xb1, 0x81, 0xa1, 0xc9, 0x4a, 0x3b, 0x7e, 0xf6, 0x8e, 0x19,
];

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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct SubstateCheckpoint {
    journal_len: usize,
    logs_len: usize,
    refunded_gas: u64,
    transient_journal_len: usize,
    pending_delegations_len: usize,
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
    /// Addresses accessed during execution (for EIP-2929 warm/cold gas costs).
    /// Precompiles are NOT stored here; they are warm by construction (see `is_warm_precompile`).
    accessed_addresses: AccessedAddresses,
    /// Storage slots accessed per address (for EIP-2929 warm/cold gas costs).
    pub(crate) accessed_storage_slots: AccessedStorageSlots,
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
    /// Event logs emitted during execution.
    logs: Vec<Log>,
    /// EIP-7851 delegations recorded by `SETSELFDELEGATE` as `(authority, delegate)`,
    /// in order; a later entry for an authority replaces an earlier one. Written when
    /// the top-level frame ends without reverting or halting, and dropped with the
    /// frame that recorded them otherwise, which restores each authority's earlier
    /// pending delegate.
    pending_delegations: Vec<(Address, Address)>,
    /// Reusable scratch buffer for large custom-`Crypto` `KECCAK256` (>128B) and precompile
    /// (>256B) snapshots. Lives on `Substate` so `VM::new_pooled_with_substate` /
    /// `reclaim_into_with_substate` reuses its capacity across transactions on bump-allocated
    /// zkVM guests, wrapped in `std::sync::Mutex` so `Substate` preserves `Send + Sync`.
    pub(crate) keccak_scratch: std::sync::Mutex<Vec<u8>>,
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
        Self {
            journal: Vec::new(),
            checkpoints: Vec::new(),
            fork,
            selfdestruct_set: FxHashSet::default(),
            accessed_addresses,
            accessed_storage_slots,
            initial_access_list_addresses,
            created_accounts: FxHashSet::default(),
            refunded_gas: 0,
            transient_storage: TransientStorage::default(),
            transient_journal: Vec::new(),
            logs: Vec::new(),
            pending_delegations: Vec::new(),
            keccak_scratch: std::sync::Mutex::new(Vec::new()),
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

    /// Number of active substate backup checkpoints.
    #[inline]
    pub(crate) fn backup_depth(&self) -> usize {
        self.checkpoints.len()
    }

    /// Push a checkpoint that can be either reverted or committed. All data up to this point is
    /// still accessible.
    #[inline]
    pub fn push_backup(&mut self) {
        self.checkpoints.push(SubstateCheckpoint {
            journal_len: self.journal.len(),
            logs_len: self.logs.len(),
            refunded_gas: self.refunded_gas,
            transient_journal_len: self.transient_journal.len(),
            pending_delegations_len: self.pending_delegations.len(),
        });
    }

    /// Pop and merge with the last backup.
    ///
    /// Does nothing if the substate has no backup.
    #[inline]
    pub fn commit_backup(&mut self) {
        if self.checkpoints.pop().is_some() && self.checkpoints.is_empty() {
            self.journal.clear();
            self.transient_journal.clear();
        }
    }

    /// Discard current changes and revert to last backup.
    ///
    /// Does nothing if the substate has no backup.
    pub fn revert_backup(&mut self) {
        if let Some(cp) = self.checkpoints.pop() {
            self.refunded_gas = cp.refunded_gas;
            self.logs.truncate(cp.logs_len);
            self.pending_delegations
                .truncate(cp.pending_delegations_len);
            while self.transient_journal.len() > cp.transient_journal_len {
                if let Some((key, prev)) = self.transient_journal.pop() {
                    match prev {
                        Some(val) => {
                            self.transient_storage.insert(key, val);
                        }
                        None => {
                            self.transient_storage.remove(&key);
                        }
                    }
                }
            }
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
                            if let Some(slot) = self.accessed_storage_slots.get_mut(&(addr, key)) {
                                slot.warm = false;
                            }
                        }
                        SubstateJournalEntry::SlotOriginal(addr, key) => {
                            if let Some(slot) = self.accessed_storage_slots.get_mut(&(addr, key)) {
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
    }

    /// Return an iterator over all selfdestruct addresses.
    #[inline]
    pub fn iter_selfdestruct(&self) -> impl Iterator<Item = &Address> {
        self.selfdestruct_set.iter()
    }

    /// Mark an address as selfdestructed and return whether is was already marked.
    #[inline]
    pub fn add_selfdestruct(&mut self, address: Address) -> bool {
        let inserted = self.selfdestruct_set.insert(address);
        if inserted && !self.checkpoints.is_empty() {
            self.journal
                .push(SubstateJournalEntry::Selfdestruct(address));
        }
        !inserted
    }

    /// Return whether an address is already marked as selfdestructed.
    #[inline]
    pub fn is_selfdestruct(&self, address: &Address) -> bool {
        self.selfdestruct_set.contains(address)
    }

    /// Build an access list from all accessed storage slots and initial access-list addresses.
    pub fn make_access_list(&self) -> Vec<AccessListEntry> {
        let mut entries = BTreeMap::<Address, BTreeSet<H256>>::new();
        for &address in &self.initial_access_list_addresses {
            entries.entry(address).or_default();
        }
        for (&(address, key), slot) in &self.accessed_storage_slots {
            if slot.warm {
                entries.entry(address).or_default().insert(key);
            }
        }
        entries
            .into_iter()
            .map(|(address, storage_keys)| AccessListEntry {
                address,
                storage_keys: storage_keys.into_iter().collect(),
            })
            .collect()
    }

    /// Mark a storage slot as accessed and return whether the slot was cold.
    #[inline]
    pub fn add_accessed_slot(&mut self, address: Address, key: H256) -> bool {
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
        if self.is_warm_precompile(&address) {
            return false;
        }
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
        self.is_warm_precompile(address) || self.accessed_addresses.contains(address)
    }

    /// Mark an address as a new account and return whether is was already marked.
    #[inline]
    pub fn add_created_account(&mut self, address: Address) -> bool {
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
    #[inline]
    pub fn get_transient(&self, to: &Address, key: &U256) -> U256 {
        self.transient_storage
            .get(&(*to, *key))
            .copied()
            .unwrap_or_default()
    }

    /// Set the data associated with a transient storage entry.
    #[inline]
    pub fn set_transient(&mut self, to: &Address, key: &U256, value: U256) {
        let prev = self.transient_storage.insert((*to, *key), value);
        if !self.checkpoints.is_empty() {
            self.transient_journal.push(((*to, *key), prev));
        }
    }

    /// Clear all transient storage (used between frames in frame transactions).
    pub fn clear_transient_storage(&mut self) {
        if self.checkpoints.is_empty() {
            self.transient_storage.clear();
        } else {
            for (key, val) in self.transient_storage.drain() {
                self.transient_journal.push((key, Some(val)));
            }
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
        self.logs.push(log);
    }

    /// Record an EIP-7851 `SETSELFDELEGATE` of `authority` to `delegate`.
    #[inline]
    pub(crate) fn add_pending_delegation(&mut self, authority: Address, delegate: Address) {
        self.pending_delegations.push((authority, delegate));
    }

    /// The delegate of `authority`'s pending EIP-7851 delegation: the one recorded
    /// last, if any.
    #[inline]
    pub(crate) fn pending_delegate(&self, authority: Address) -> Option<Address> {
        self.pending_delegations
            .iter()
            .rev()
            .find(|(pending_authority, _)| *pending_authority == authority)
            .map(|(_, delegate)| *delegate)
    }

    /// Take every pending EIP-7851 delegation, in the order recorded.
    #[inline]
    pub(crate) fn take_pending_delegations(&mut self) -> Vec<(Address, Address)> {
        std::mem::take(&mut self.pending_delegations)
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

/// A change to the frame transaction context, journaled so that a failing call,
/// frame or atomic batch can undo it (see [`VM::rollback_frame_context`]).
#[derive(Debug, Clone)]
pub enum FrameContextChange {
    /// An `APPROVE` changed the approval context. Holds `sender_approved` and
    /// `payer` as they were before it.
    Approvals(bool, Option<Address>),
    /// A slot's creation charge was recorded against a frame. Holds the slot and
    /// the owner the record replaced.
    ChargeOwnerRecorded((Address, H256), Option<usize>),
    /// A refill consumed a slot's charge record. Holds the slot and its owner.
    ChargeOwnerTaken((Address, H256), usize),
    /// A refill lowered an earlier frame's receipt `gas_used.state` from
    /// `previous`, and `state_gas_used` by `amount`.
    ReceiptRefilled {
        frame: usize,
        previous: u64,
        amount: u64,
    },
}

/// Context for frame transaction (EIP-8141) execution.
/// This is set when executing a frame transaction and is used by the frame
/// opcodes and the protocol default code.
#[derive(Debug, Clone)]
pub struct FrameTxContext {
    /// Whether the sender has approved (APPROVE scope `APPROVE_EXECUTION` or
    /// `APPROVE_EXECUTION_AND_PAYMENT`).
    pub sender_approved: bool,
    /// The account that approved payment, once one has: the transaction's payer.
    pub payer_address: Option<Address>,
    /// Per-frame results `(status, gas_used.execution, gas_used.state, logs)` of
    /// the completed frames. `status` is a `FRAME_RECEIPT_STATUS_*` code (0 =
    /// failure, 1 = success, 2 = skipped due to a failed atomic batch). A later
    /// frame's state-gas refill can still lower an entry's `gas_used.state`.
    pub frame_results: Vec<crate::errors::FrameResult>,
    /// Index of the currently executing frame
    pub current_frame_index: usize,
    /// For each storage slot whose creation charge is still outstanding, the
    /// index of the frame that paid it. A refill of the slot lowers the owner's
    /// attributed state gas: the executing frame's pool when it is the owner, its
    /// receipt otherwise.
    pub outstanding_charge_owners: FxHashMap<(Address, H256), usize>,
    /// The approval context, the state-gas ownership records and the changes
    /// refills make to earlier frames' receipts are journaled with the state
    /// changes that produced them: reverting a call, a frame or an atomic batch
    /// restores all of them to the corresponding checkpoint.
    pub journal: Vec<FrameContextChange>,
    /// The canonical signature hash of the frame transaction.
    pub sig_hash: H256,
    /// The full frame transaction (for TXPARAM access)
    pub tx: ethrex_common::types::FrameTransaction,
    /// Cached `FrameTransaction::max_gas()`, computed once at tx entry.
    pub max_gas: u64,
    /// EIP-8141 §Fee budget: the escrow `max_cost` a payment approval collects and
    /// the price `GASPRICE` reports, fixed at tx entry by the transaction's
    /// `max_fee` and the block's base fees.
    pub fee_budget: FrameFeeBudget,
}

impl FrameTxContext {
    /// The journal position a later `VM::rollback_frame_context` restores to.
    pub fn checkpoint(&self) -> usize {
        self.journal.len()
    }

    /// Logs the approval context ahead of an `APPROVE` that changes it.
    pub fn journal_approvals(&mut self) {
        self.journal.push(FrameContextChange::Approvals(
            self.sender_approved,
            self.payer_address,
        ));
    }

    /// Records `owner` as the frame that paid `slot`'s creation charge.
    pub fn record_charge_owner(&mut self, slot: (Address, H256), owner: usize) {
        let replaced = self.outstanding_charge_owners.insert(slot, owner);
        self.journal
            .push(FrameContextChange::ChargeOwnerRecorded(slot, replaced));
    }

    /// Consumes `slot`'s charge record, returning the frame that paid it.
    pub fn take_charge_owner(&mut self, slot: (Address, H256)) -> Option<usize> {
        let owner = self.outstanding_charge_owners.remove(&slot)?;
        self.journal
            .push(FrameContextChange::ChargeOwnerTaken(slot, owner));
        Some(owner)
    }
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

/// Per-TCO-chain hot caches invalidated immediately upon exiting TCO in `run_dispatch_tco`.
///
/// # Safety & Aliasing Invariants
/// 1. **Single-root DB provenance**: While `db_ptr` is non-null (for the duration of an
///    uninterrupted TCO handler chain), no TCO handler may read or reborrow `VM::db` directly.
///    All in-chain database reads/writes must project disjoint fields from `db_ptr` via
///    `addr_of!` / `addr_of_mut!` (flags such as `has_tx_reads` are captured in [`Self::enter_chain`]
///    before `db_ptr` is created).
/// 2. **Address & borrow stability**: Inside an uninterrupted TCO chain, neither
///    `db.current_accounts_state`, `account.storage`, nor `substate.accessed_storage_slots` ever
///    inserts, removes, or rehashes entries, and `current_call_frame.to` never changes. Whenever a
///    handler is about to call `get_mut` on `accessed_storage_slots` or `(*acc_ptr).storage` (or
///    take `&mut substate`), it must first clear the matching cached pointers via
///    [`Self::clear_last_slot`] so no stale raw pointer is dereferenced after a map reborrow.
/// 3. **Coupled slot-cache invariant**: `last_slot_ptr` is non-null if and only if
///    `last_access_ptr`, `cached_to_account`, and `db_ptr` are all non-null and mutually
///    consistent for `(current_call_frame.to, last_slot_u256)`. All updates must go through
///    [`Self::enter_chain`], [`Self::set_last_slot`], [`Self::clear_last_slot`],
///    [`Self::clear_slot_pointers`], and [`Self::clear_pointers`].
#[cfg(all(
    feature = "nightly-tco",
    not(feature = "perf_opcode_timings"),
    not(target_os = "zkvm"),
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
pub(crate) struct TcoSlotCache {
    pub(crate) last_slot_u256: U256,
    pub(crate) db_ptr: *mut GeneralizedDatabase,
    pub(crate) cached_to_account: *mut crate::account::LevmAccount,
    pub(crate) last_slot_ptr: *mut U256,
    pub(crate) last_access_ptr: *mut SlotAccess,
    pub(crate) progress_countdown: u32,
    pub(crate) is_native_keccak: bool,
    pub(crate) has_tx_reads: bool,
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
            last_slot_u256: U256::zero(),
            db_ptr: core::ptr::null_mut(),
            cached_to_account: core::ptr::null_mut(),
            last_slot_ptr: core::ptr::null_mut(),
            last_access_ptr: core::ptr::null_mut(),
            progress_countdown: 0,
            is_native_keccak: false,
            has_tx_reads: false,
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
    /// Initializes per-chain DB state before entering a TCO handler chain.
    /// Captures `has_tx_reads` before deriving `db_ptr` so in-chain env opcodes never touch
    /// `VM::db` directly while `db_ptr` is live.
    #[inline(always)]
    pub(crate) fn enter_chain(&mut self, db: &mut GeneralizedDatabase) {
        self.clear_slot_pointers();
        self.has_tx_reads = db.tx_reads.is_some();
        self.db_ptr = core::ptr::from_mut(db);
    }

    /// Installs a verified warm slot entry into the 1-entry cache atomically.
    #[inline(always)]
    pub(crate) fn set_last_slot(
        &mut self,
        slot_u256: U256,
        slot_ptr: *mut U256,
        access_ptr: *mut SlotAccess,
    ) {
        debug_assert!(!self.db_ptr.is_null());
        debug_assert!(!self.cached_to_account.is_null());
        debug_assert!(!slot_ptr.is_null());
        debug_assert!(!access_ptr.is_null());
        self.last_slot_u256 = slot_u256;
        self.last_slot_ptr = slot_ptr;
        self.last_access_ptr = access_ptr;
    }

    /// Invalidates the 1-entry slot pointers before re-borrowing `accessed_storage_slots`,
    /// `account.storage`, or `substate`.
    #[inline(always)]
    pub(crate) fn clear_last_slot(&mut self) {
        self.last_slot_ptr = core::ptr::null_mut();
        self.last_access_ptr = core::ptr::null_mut();
    }

    #[inline(always)]
    pub(crate) fn clear_slot_pointers(&mut self) {
        self.cached_to_account = core::ptr::null_mut();
        self.clear_last_slot();
    }

    #[inline(always)]
    pub(crate) fn clear_pointers(&mut self) {
        self.db_ptr = core::ptr::null_mut();
        self.clear_slot_pointers();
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

    /// Whether the top-level call-frame backup must be PRESERVED (deep-cloned) on the
    /// revert / invalid-tx paths because a `BackupHook` will read it in `finalize_execution`
    /// to build the tx-level undo snapshot. Derived from the installed `hooks` (via
    /// [`Hook::reads_top_level_backup`]) rather than from `vm_type`, so it stays correct if
    /// hook wiring changes; `add_hook` keeps it in sync for the `BackupHook` that
    /// `stateless_execute` installs after construction. False for normal L1 block execution
    /// (no `BackupHook`), where the backup is dead once the cache is restored and can be moved
    /// out instead of cloned.
    pub(crate) preserve_top_level_backup: bool,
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
    /// EIP-8141: inside a frame the state gas budget is its own dimension. While
    /// set, `state_gas_reservoir` holds the executing frame's state gas pool, and
    /// a charge that exceeds it is an out-of-gas instead of a spill into the
    /// execution budget.
    pub state_gas_isolated: bool,
    /// EIP-8141: whether the executing code runs in the pure context of a proof
    /// frame's verifier, which admits only the instructions that compute a
    /// function of the verifier's input and gas limit.
    pub pure_context: bool,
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

/// The calldata a proof frame's verifier receives (EIP-8141 `resolve_claim`): the
/// frame's data, `key || msg || proof`, with the canonical signature hash in
/// place of a zero `msg`.
pub fn proof_frame_input(frame: &Frame, sig_hash: H256) -> Bytes {
    let mut input = frame.data.to_vec();
    if frame.proof_msg().is_zero()
        && let Some(msg) = input.get_mut(32..ethrex_common::types::PROOF_CLAIM_LENGTH)
    {
        msg.copy_from_slice(sig_hash.as_bytes());
    }
    Bytes::from(input)
}

/// EIP-8141 §Acceptance Algorithm, step 5: verify, in frame order, the claim of
/// every proof frame whose verifier is a protocol verifier. Such a claim depends
/// on no state, so the mempool checks it once, before reading any state. Returns
/// false at the first claim that does not hold or whose verifier cost exceeds
/// its frame's limit.
pub fn validate_protocol_verifier_claims(
    frame_tx: &ethrex_common::types::FrameTransaction,
    crypto: &dyn Crypto,
) -> bool {
    let sig_hash = frame_tx.compute_sig_hash();
    frame_tx
        .frames
        .iter()
        .filter(|frame| frame.is_proof())
        .all(|frame| {
            let verifier = frame.target.unwrap_or(frame_tx.sender);
            let Some(verifier_gas) = crate::protocol_verifiers::protocol_verifier_gas(&verifier)
            else {
                return true;
            };
            // A protocol verifier is warm in the frame's own access sets.
            let cost = crate::gas_cost::WARM_ADDRESS_ACCESS_COST.saturating_add(verifier_gas);
            frame.gas_limit >= cost
                && crate::protocol_verifiers::verify_protocol_claim(
                    &verifier,
                    &proof_frame_input(frame, sig_hash),
                    crypto,
                )
        })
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
        )?;
        // Adopt the caller's pooled stacks for sub-frames; returned via `reclaim_into`.
        mem::swap(&mut vm.stack_pool, stack_pool);
        // Likewise the initcode buffers. A pool that started empty with every transaction would
        // make each one allocate its buffers afresh and drop them with its VM, which a zkVM
        // guest's bump allocator never reclaims.
        mem::swap(&mut vm.initcode_pool, initcode_pool);
        Ok(vm)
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
        // `BackupHook` (see `l1_hooks`), so the backup is dead once the cache is restored.
        let hooks = VmHooks::from_vm_type(&vm_type);
        let preserve_top_level_backup = hooks.reads_top_level_backup();

        let mut vm = Self {
            call_frames: Vec::new(),
            substate,
            state_journal: StateJournal::take_pooled(),
            db,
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
            preserve_top_level_backup,
            state_gas_used: 0,
            state_gas_reservoir: 0,
            state_gas_reservoir_initial: 0,
            state_gas_spill: 0,
            state_gas_isolated: false,
            pure_context: false,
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
                tx.data().clone().into(),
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
                &vm.tx.data().clone().into(),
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
        // Inside a frame the state budget is its own dimension: exhausting it is an
        // out-of-gas, not a spill into the execution budget.
        if self.state_gas_isolated && gas > self.state_gas_reservoir {
            return Err(ExceptionalHalt::OutOfGas.into());
        }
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

    /// EIP-8141 `credit_frame_state_gas_refund`: credit a refill of `amount` state
    /// gas to `owner`, the frame that paid the charge. The owner's attributed state
    /// gas drops: the executing frame's pool when it is the owner (a frame's refills
    /// never exceed its own charges, so the pool never exceeds its budget), or the
    /// owner's receipt otherwise, returning the amount to the payer at settlement
    /// without granting the executing frame budget it never declared.
    pub fn credit_frame_state_gas_refill(
        &mut self,
        owner: usize,
        amount: u64,
    ) -> Result<(), VMError> {
        // The refill undoes a charge, so the transaction's state-gas total drops by
        // the same amount whichever frame owns it.
        self.state_gas_used = self
            .state_gas_used
            .checked_sub(i64::try_from(amount).map_err(|_| InternalError::Overflow)?)
            .ok_or(InternalError::Underflow)?;

        let current = self
            .frame_tx_context
            .as_ref()
            .map(|ctx| ctx.current_frame_index);
        if current == Some(owner) {
            self.state_gas_reservoir = self
                .state_gas_reservoir
                .checked_add(amount)
                .ok_or(InternalError::Overflow)?;
            return Ok(());
        }
        if let Some(ctx) = self.frame_tx_context.as_mut() {
            // The owner is an earlier frame, so its receipt is already recorded.
            let result = ctx.frame_results.get_mut(owner).ok_or_else(|| {
                InternalError::msg("state-gas refill owned by a frame without a receipt")
            })?;
            let previous = result.2;
            result.2 = previous.saturating_sub(amount);
            ctx.journal.push(FrameContextChange::ReceiptRefilled {
                frame: owner,
                previous,
                amount,
            });
        }
        Ok(())
    }

    /// Undo every frame transaction context change journaled since `checkpoint`:
    /// approvals, state-gas ownership records and refills of earlier receipts. A
    /// failing call, frame or atomic batch takes them with it, as it takes the
    /// state changes that produced them. Undoing a receipt refill raises
    /// `state_gas_used` back by the refilled amount.
    pub fn rollback_frame_context(&mut self, checkpoint: usize) -> Result<(), VMError> {
        let Some(ctx) = self.frame_tx_context.as_mut() else {
            return Ok(());
        };
        if checkpoint >= ctx.journal.len() {
            return Ok(());
        }
        let undone = ctx.journal.split_off(checkpoint);
        let mut refilled: u64 = 0;
        for change in undone.into_iter().rev() {
            match change {
                FrameContextChange::Approvals(sender_approved, payer_address) => {
                    ctx.sender_approved = sender_approved;
                    ctx.payer_address = payer_address;
                }
                FrameContextChange::ChargeOwnerRecorded(slot, replaced) => match replaced {
                    Some(owner) => {
                        ctx.outstanding_charge_owners.insert(slot, owner);
                    }
                    None => {
                        ctx.outstanding_charge_owners.remove(&slot);
                    }
                },
                FrameContextChange::ChargeOwnerTaken(slot, owner) => {
                    ctx.outstanding_charge_owners.insert(slot, owner);
                }
                FrameContextChange::ReceiptRefilled {
                    frame,
                    previous,
                    amount,
                } => {
                    let result = ctx.frame_results.get_mut(frame).ok_or_else(|| {
                        InternalError::msg("journaled refill of a frame without a receipt")
                    })?;
                    result.2 = previous;
                    refilled = refilled
                        .checked_add(amount)
                        .ok_or(InternalError::Overflow)?;
                }
            }
        }
        self.state_gas_used = self
            .state_gas_used
            .checked_add(i64::try_from(refilled).map_err(|_| InternalError::Overflow)?)
            .ok_or(InternalError::Overflow)?;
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
                    self.vm.substate.revert_backup();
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
            self.current_call_frame
                .stack
                .values
                .get(self.current_call_frame.stack.offset..)
                .map(<[U256]>::to_vec)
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
        let saved_root_journal_checkpoint = self.current_call_frame.journal_checkpoint.clone();
        let saved_prep_region_backup_marker = self.prep_region_backup_marker.clone();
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
                    exec_guard.vm.substate.revert_backup();
                }
            }
            if context_result.is_success() {
                exec_guard.vm.commit_pending_delegations()?;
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

    /// EIP-7851: write the delegations `SETSELFDELEGATE` left pending, once the
    /// top-level frame (of a transaction, or of each EIP-8141 frame) ends without
    /// reverting or halting. A later delegation of an authority replaces an earlier
    /// one. The write charges no gas.
    pub(crate) fn commit_pending_delegations(&mut self) -> Result<(), VMError> {
        let pending = self.substate.take_pending_delegations();
        for (index, &(authority, delegate)) in pending.iter().enumerate() {
            if pending
                .get(index.saturating_add(1)..)
                .is_some_and(|later| later.iter().any(|(other, _)| *other == authority))
            {
                continue;
            }
            self.set_ecdsa_disabled_delegation(authority, delegate)?;
        }
        Ok(())
    }

    /// EIP-7851: set the code of `authority` to the ECDSA-disabled delegation
    /// indicator `0xef0101 || delegate`, a journaled write the block access list
    /// records as a code change.
    pub(crate) fn set_ecdsa_disabled_delegation(
        &mut self,
        authority: Address,
        delegate: Address,
    ) -> Result<(), VMError> {
        let code: Bytes = [
            &ethrex_common::types::ECDSA_DISABLED_DELEGATION_PREFIX[..],
            delegate.as_bytes(),
        ]
        .concat()
        .into();
        let code = self.db.build_deployed_code(&code, self.crypto);
        self.update_account_bytecode(authority, code)?;
        Ok(())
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
        // EIP-3607 does not apply to frame transactions (§Transaction origination):
        // the sender may have code, and SENDER frames then originate from it.
        let sender = frame_tx.sender;

        // EIP-8141 §Constraints: the statically determinable rules, with the
        // rules other EIPs define reported as their own.
        Self::validate_frame_tx_statically(&frame_tx)?;

        // EIP-8141 §Fee budget: `max_fee` must cover the worst case at this block's
        // base fees, before any frame executes. `max_cost <= max_fee`, so the escrow
        // is always representable.
        let fee_budget = frame_tx
            .fee_budget(self.env.base_fee_per_gas, self.env.base_blob_fee_per_gas)
            .ok_or_else(|| {
                VMError::from(crate::errors::TxValidationError::InsufficientMaxFeePerGas)
            })?;

        let sender_nonce = self.db.get_account(sender)?.info.nonce;
        if sender_nonce != frame_tx.nonce {
            return Err(VMError::from(
                crate::errors::TxValidationError::NonceMismatch {
                    expected: sender_nonce,
                    actual: frame_tx.nonce,
                },
            ));
        }

        self.frame_tx_context = Some(FrameTxContext {
            sender_approved: false,
            payer_address: None,
            frame_results: Vec::with_capacity(frame_tx.frames.len()),
            current_frame_index: 0,
            outstanding_charge_owners: FxHashMap::default(),
            journal: Vec::new(),
            sig_hash: frame_tx.compute_sig_hash(),
            tx: frame_tx.clone(),
            max_gas: frame_tx.max_gas(),
            fee_budget,
        });

        // Tx-level rollback accumulator: if the tx is later declared invalid
        // after frames committed, restore `db.current_accounts_state` so the
        // payload builder (which reuses the shared db across txs) sees no
        // residue — same Err contract as non-frame `execute()`. Substate is
        // per-VM and discarded on Err, so it needs no snapshot.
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
            saved_opcode_table: &'static [OpCodeFn; 256],
            committed: bool,
        }
        impl FrameTxRollbackGuard<'_, '_> {
            fn rollback_inner(&mut self) -> Result<(), VMError> {
                while self.vm.substate.backup_depth() > self.substate_backups_before {
                    self.vm.substate.revert_backup();
                }
                self.vm.state_gas_used = self.state_gas_used_at_tx_entry;
                self.vm.state_gas_reservoir = self.state_gas_reservoir_at_tx_entry;
                self.vm.state_gas_spill = self.state_gas_spill_at_tx_entry;
                self.vm.state_gas_isolated = false;
                self.vm.pure_context = false;
                self.vm.opcode_table = self.saved_opcode_table;
                self.vm.env.origin = self.saved_origin;
                self.vm.frame_tx_context = None;
                let rollback_res = if let Some(mut cp) = self.tx_level_checkpoint.take() {
                    // Use `tx_restore` below rather than call-level `restore` so a rejected or
                    // aborted frame tx leaves no touched addresses or storage reads in BAL.
                    cp.bal_checkpoint = None;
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
        let saved_opcode_table = self.opcode_table;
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
            saved_opcode_table,
            committed: false,
        };

        let tx_result = tx_guard.vm.execute_frame_tx_body(&frame_tx);

        match tx_result {
            Ok(report) => {
                // Frame txs short-circuit the hook/finalize path, so the BackupHook never
                // runs and `db.tx_backup` stays None on the success path. Populate it on
                // success so a block builder rejecting the tx post-execution (`undo_last_tx`)
                // can roll back every committed frame's originals.
                let prev_backup = if tx_guard.vm.preserve_top_level_backup {
                    let bal_cp = tx_guard
                        .tx_level_checkpoint
                        .as_ref()
                        .and_then(|cp| cp.bal_checkpoint.clone());
                    let new_backup = tx_guard.vm.state_journal.to_call_frame_backup(bal_cp);
                    tx_guard.vm.db.tx_backup.replace(new_backup)
                } else {
                    None
                };
                while tx_guard.vm.substate.backup_depth() > substate_backups_before {
                    tx_guard.vm.substate.commit_backup();
                }
                tx_guard.vm.state_gas_isolated = false;
                tx_guard.vm.pure_context = false;
                tx_guard.vm.opcode_table = saved_opcode_table;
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

    /// EIP-8141 static validity, in the order the execution specs check it: the
    /// nonce bound (EIP-2681), the blob count (EIP-7594) and the blob hash version
    /// (EIP-4844) are reported as those rules, every other frame rule as a format
    /// error, and the gas cap last, as the EIP-7825 rule.
    fn validate_frame_tx_statically(
        frame_tx: &ethrex_common::types::FrameTransaction,
    ) -> Result<(), VMError> {
        use crate::errors::TxValidationError;
        if !frame_tx.nonce_keys.is_empty() {
            return Err(TxValidationError::InvalidFrameTransactionFormat(
                "nonce_keys must be empty".to_string(),
            )
            .into());
        }
        if frame_tx.nonce == u64::MAX {
            return Err(TxValidationError::NonceIsMax.into());
        }
        let blob_count = frame_tx.blob_versioned_hashes.len();
        if blob_count > ethrex_common::types::FRAME_TX_MAX_BLOB_COUNT {
            return Err(TxValidationError::Type3TxBlobCountExceeded {
                max_blob_count: ethrex_common::types::FRAME_TX_MAX_BLOB_COUNT,
                actual_blob_count: blob_count,
            }
            .into());
        }
        if frame_tx
            .blob_versioned_hashes
            .iter()
            .any(|hash| !crate::constants::VALID_BLOB_PREFIXES.contains(&hash.0[0]))
        {
            return Err(TxValidationError::Type3TxInvalidBlobVersionedHash.into());
        }
        frame_tx
            .validate_frame_structure()
            .map_err(TxValidationError::InvalidFrameTransactionFormat)?;
        if frame_tx.validate_gas_cap().is_err() {
            return Err(TxValidationError::TxMaxGasLimitExceeded {
                tx_hash: frame_tx.compute_tx_hash(),
                tx_gas_limit: frame_tx.execution_reservation(),
            }
            .into());
        }
        Ok(())
    }

    /// The frame transaction context, which every frame transaction installs
    /// before its first frame.
    fn frame_ctx_mut(&mut self) -> Result<&mut FrameTxContext, VMError> {
        self.frame_tx_context.as_mut().ok_or_else(|| {
            VMError::from(InternalError::Custom(
                "missing frame tx context".to_string(),
            ))
        })
    }

    /// EIP-8141 `verify_claim`: evaluate the claim of the proof frame `frame`.
    ///
    /// The frame uses its own access sets, in which only the active precompiles and
    /// the protocol verifiers are warm, and its own execution budget: the verifier's
    /// entry access is charged against them, a protocol verifier is evaluated
    /// natively at its fixed cost, and a contract verifier runs in the pure
    /// context on `key || msg || proof`. Returns whether the claim holds.
    fn verify_proof_frame_claim(&mut self, frame: &Frame) -> Result<bool, VMError> {
        let ctx = self.frame_ctx_mut()?;
        let verifier = frame.target.unwrap_or(ctx.tx.sender);
        let input = proof_frame_input(frame, ctx.sig_hash);
        let protocol_gas = crate::protocol_verifiers::protocol_verifier_gas(&verifier);
        let is_precompile = self.address_is_precompile(&verifier);

        let access_cost = if is_precompile || protocol_gas.is_some() {
            crate::gas_cost::WARM_ADDRESS_ACCESS_COST
        } else {
            crate::gas_cost::COLD_ACCOUNT_ACCESS_AMSTERDAM
        };
        let Some(gas_left) = frame.gas_limit.checked_sub(access_cost) else {
            return Ok(false);
        };

        // A protocol verifier reads no state and is not recorded in the BAL.
        if let Some(verifier_gas) = protocol_gas {
            return Ok(gas_left >= verifier_gas
                && crate::protocol_verifiers::verify_protocol_claim(
                    &verifier,
                    &input,
                    self.crypto,
                ));
        }
        // An active precompile is not a verifier: none takes `key || msg || proof`.
        if is_precompile {
            return Ok(false);
        }

        if let Some(recorder) = self.db.bal_recorder.as_mut() {
            recorder.record_touched_address(verifier);
        }
        // The verifier's own code: a delegation designation is not followed, and a
        // verifier whose code is one halts, since that code can change.
        let code = self.db.get_account_code(verifier)?.clone();
        if code.is_empty()
            || ethrex_common::types::is_delegation_indicator(code.code(), self.env.config.fork)
        {
            return Ok(false);
        }

        let mut frame_stack = self.stack_pool.pop().unwrap_or_default();
        frame_stack.clear();
        let call_frame = CallFrame::new(
            ethrex_common::types::frame_tx_entry_point(),
            verifier,
            verifier,
            code,
            U256::zero(),
            input.into(),
            true,
            gas_left,
            0,
            false,
            false,
            0,
            0,
            frame_stack,
            Memory::default(),
        );
        let outcome = self.run_isolated_call(call_frame, true)?;
        Ok(outcome.is_some_and(|(success, _)| success))
    }

    /// Run `call_frame` as the top-level call of a frame, in place of the VM's
    /// current call frame, and roll back every change it made. Used for a proof
    /// frame's contract verifier, whose access sets are its own and discarded when
    /// it exits; `pure` selects the pure context. Returns `Some((success, gas_used))`,
    /// or `None` when a non-propagating error halted the call.
    fn run_isolated_call(
        &mut self,
        mut call_frame: CallFrame,
        pure: bool,
    ) -> Result<Option<(bool, u64)>, VMError> {
        let checkpoint = self
            .state_journal
            .checkpoint(self.db.bal_recorder.as_ref().map(|r| r.checkpoint()));
        call_frame.journal_checkpoint = checkpoint.clone();
        self.substate.push_backup();
        let backup_depth = self.substate.backup_depth();
        let saved_call_frame = mem::replace(&mut self.current_call_frame, call_frame);
        let saved_call_frames = mem::take(&mut self.call_frames);
        let saved_tracer_checkpoint = self.tracer.checkpoint();
        let saved_opcode_table = self.opcode_table;
        let saved_pure = self.pure_context;
        if pure {
            self.pure_context = true;
            self.opcode_table = VM::pure_opcode_table();
        }

        let result = self.run_execution();

        self.pure_context = saved_pure;
        self.opcode_table = saved_opcode_table;
        let mut finished_frame = mem::replace(&mut self.current_call_frame, saved_call_frame);
        finished_frame.stack.clear();
        self.stack_pool.push(finished_frame.stack);
        self.call_frames = saved_call_frames;
        self.tracer.rollback(saved_tracer_checkpoint);
        while self.substate.backup_depth() >= backup_depth {
            self.substate.revert_backup();
        }
        self.state_journal.rollback(checkpoint, self.db)?;

        match result {
            Ok(ctx_result) => Ok(Some((ctx_result.is_success(), ctx_result.gas_used))),
            Err(e) if e.should_propagate() => Err(e),
            Err(_) => Ok(None),
        }
    }

    fn execute_frame_tx_body(
        &mut self,
        frame_tx: &ethrex_common::types::FrameTransaction,
    ) -> Result<ExecutionReport, VMError> {
        use crate::errors::TxResult;
        use ethrex_common::types::{
            FRAME_RECEIPT_STATUS_FAILURE, FRAME_RECEIPT_STATUS_SKIPPED,
            FRAME_RECEIPT_STATUS_SUCCESS,
        };
        let sender = frame_tx.sender;
        let entry_point = ethrex_common::types::frame_tx_entry_point();
        let invalid = || VMError::from(crate::errors::TxValidationError::InvalidFrameTransaction);

        // EIP-8141 atomic batch: the state, the substate, the BAL, the tracer and
        // the frame context are checkpointed where a batch begins, so a failing
        // frame unrolls every frame of its batch.
        struct OpenBatch {
            first_frame_index: usize,
            journal_checkpoint: crate::call_frame::StateJournalCheckpoint,
            tracer_checkpoint: CallTracerCheckpoint,
            frame_context_checkpoint: usize,
            frame_results_len: usize,
            state_gas_used: i64,
        }
        let mut open_batch: Option<OpenBatch> = None;
        let mut skip_batch = false;
        // Execution and state gas left unspent in the frames' budgets, the
        // `tx_unused_gas` of EIP-8141 §Transaction settlement, are derived from the
        // final receipts once every frame has run.
        self.state_gas_isolated = true;

        for (frame_idx, frame) in frame_tx.frames.iter().enumerate() {
            self.frame_ctx_mut()?.current_frame_index = frame_idx;
            let has_batch_flag = frame.is_atomic_batch();

            if has_batch_flag && open_batch.is_none() {
                self.substate.push_backup();
                let frame_context_checkpoint = self.frame_ctx_mut()?.checkpoint();
                open_batch = Some(OpenBatch {
                    first_frame_index: frame_idx,
                    journal_checkpoint: self
                        .state_journal
                        .checkpoint(self.db.bal_recorder.as_ref().map(|r| r.checkpoint())),
                    tracer_checkpoint: self.tracer.checkpoint(),
                    frame_context_checkpoint,
                    frame_results_len: frame_idx,
                    state_gas_used: self.state_gas_used,
                });
            }

            if skip_batch {
                // A frame of a failed atomic batch never executes; its zero-usage
                // receipt makes its allotted gas, in both dimensions, count as unused.
                self.frame_ctx_mut()?.frame_results.push((
                    FRAME_RECEIPT_STATUS_SKIPPED,
                    0,
                    0,
                    Vec::new(),
                ));
                if !has_batch_flag {
                    open_batch = None;
                    skip_batch = false;
                }
                continue;
            }

            let mode = frame.execution_mode();
            if mode == FrameMode::Sender && !self.frame_ctx_mut()?.sender_approved {
                return Err(invalid());
            }

            // Transient storage is discarded between frames.
            self.substate.clear_transient_storage();
            // ORIGIN returns the frame's caller at every call depth.
            let caller = if mode == FrameMode::Sender {
                sender
            } else {
                entry_point
            };
            self.env.origin = caller;
            // Seed the frame's state gas pool from its declared budget.
            self.state_gas_reservoir = frame.state_gas_limit;

            if mode == FrameMode::Proof {
                if !self.verify_proof_frame_claim(frame)? {
                    return Err(VMError::from(
                        crate::errors::TxValidationError::InvalidFrameProof,
                    ));
                }
                // A proof frame is charged its full execution budget, so its usage
                // does not depend on the proof.
                self.frame_ctx_mut()?.frame_results.push((
                    FRAME_RECEIPT_STATUS_SUCCESS,
                    frame.gas_limit,
                    0,
                    Vec::new(),
                ));
                continue;
            }

            let (success, execution_gas_used, logs) = self.execute_frame(frame, caller)?;
            let state_gas_used = if success {
                frame
                    .state_gas_limit
                    .saturating_sub(self.state_gas_reservoir)
            } else {
                0
            };

            if mode == FrameMode::Verify && !success {
                return Err(invalid());
            }

            let status = if success {
                FRAME_RECEIPT_STATUS_SUCCESS
            } else {
                FRAME_RECEIPT_STATUS_FAILURE
            };
            self.frame_ctx_mut()?.frame_results.push((
                status,
                execution_gas_used,
                state_gas_used,
                logs,
            ));

            let terminates_batch = open_batch.is_some() && !has_batch_flag;
            if !success && let Some(batch) = open_batch.take() {
                // Unroll the batch: its state, substate, BAL changes and frame
                // context changes go, and its executed frames keep their status and
                // execution gas with empty logs and zero state gas.
                self.substate.revert_backup();
                self.state_journal
                    .rollback(batch.journal_checkpoint, self.db)?;
                self.tracer.rollback(batch.tracer_checkpoint);
                self.rollback_frame_context(batch.frame_context_checkpoint)?;
                self.state_gas_used = batch.state_gas_used;
                let ctx = self.frame_ctx_mut()?;
                for result in ctx
                    .frame_results
                    .get_mut(batch.frame_results_len..)
                    .into_iter()
                    .flatten()
                {
                    result.2 = 0;
                    result.3 = Vec::new();
                }
                debug_assert_eq!(batch.first_frame_index, batch.frame_results_len);
                if !terminates_batch {
                    skip_batch = true;
                }
            } else if terminates_batch {
                open_batch = None;
                self.substate.commit_backup();
            }
        }
        self.state_gas_isolated = false;

        let ctx = self.frame_tx_context.take().ok_or_else(|| {
            VMError::from(InternalError::Custom(
                "missing frame tx context".to_string(),
            ))
        })?;
        let Some(payer) = ctx.payer_address else {
            return Err(invalid());
        };

        // EIP-8141 §Transaction settlement.
        let mut unused_gas: u64 = 0;
        let mut tx_state_gas: u64 = 0;
        for (frame, result) in frame_tx.frames.iter().zip(ctx.frame_results.iter()) {
            unused_gas = unused_gas
                .saturating_add(frame.gas_limit.saturating_sub(result.1))
                .saturating_add(frame.state_gas_limit.saturating_sub(result.2));
            tx_state_gas = tx_state_gas.saturating_add(result.2);
        }
        let calldata_floor = frame_tx.calldata_floor_total();
        let gas_used_before_refund = frame_tx.standard_gas_limit().saturating_sub(unused_gas);
        let applied_refund = self
            .substate
            .refunded_gas
            .min(gas_used_before_refund / crate::hooks::default_hook::MAX_REFUND_QUOTIENT);
        let gas_used_after_refund = gas_used_before_refund.saturating_sub(applied_refund);
        let payer_execution_gas = gas_used_after_refund
            .saturating_sub(tx_state_gas)
            .max(calldata_floor);
        let block_execution_gas = gas_used_before_refund
            .saturating_sub(tx_state_gas)
            .max(calldata_floor);
        let gas_used = payer_execution_gas.saturating_add(tx_state_gas);

        let settlement = ctx.fee_budget.settle(
            frame_tx,
            gas_used,
            self.env.base_fee_per_gas,
            self.env.base_blob_fee_per_gas,
        );
        self.increase_account_balance(payer, settlement.payer_refund)?;
        // Mirror `pay_coinbase` on the normal-tx path: EIP-7928 requires the
        // coinbase in the BAL for any user tx even at a zero priority fee, and the
        // coinbase account is read even then.
        if !self.env.is_system_call
            && let Some(recorder) = self.db.bal_recorder.as_mut()
        {
            recorder.record_touched_address(self.env.coinbase);
        }
        if settlement.priority_fee_paid.is_zero() {
            self.db.get_account(self.env.coinbase)?;
        } else {
            self.increase_account_balance(self.env.coinbase, settlement.priority_fee_paid)?;
        }

        // Accounts self-destructed in the transaction they were created in are
        // deleted at its end, as for any other transaction.
        crate::hooks::default_hook::delete_self_destruct_accounts(self)?;

        // A frame transaction's logs are its frames' logs, in frame order.
        let logs: Vec<Log> = ctx
            .frame_results
            .iter()
            .flat_map(|result| result.3.iter().cloned())
            .collect();

        // The receipt carries no transaction-level status. The internal one is a
        // success only if every frame succeeded, which a decoded receipt re-derives
        // from the frame statuses alone.
        let any_frame_failed = ctx
            .frame_results
            .iter()
            .any(|result| result.0 != FRAME_RECEIPT_STATUS_SUCCESS);
        let result = if any_frame_failed {
            TxResult::Revert(VMError::RevertOpcode)
        } else {
            TxResult::Success
        };

        Ok(ExecutionReport {
            result,
            // Block accounting counts execution gas before the storage refund
            // (EIP-7778) and the net state gas.
            gas_used: block_execution_gas.saturating_add(tx_state_gas),
            gas_spent: gas_used,
            gas_refunded: applied_refund,
            state_gas_used: tx_state_gas,
            output: Bytes::new(),
            logs,
            payer_address: Some(payer),
            frame_results: Some(ctx.frame_results),
        })
    }

    /// EIP-8141 `execute_frame`: run one non-proof frame. Returns
    /// `(success, gas_used.execution, logs)`; the frame's state gas usage is its
    /// budget less the pool left in `state_gas_reservoir`.
    ///
    /// The frame charges its resolved target's access from its own execution
    /// budget, then either runs the default code of a `VERIFY` frame whose target
    /// has no code, or checks the value it sends and either runs the set-delegate
    /// operation of a `SENDER` frame at a sender without code whose data starts
    /// with `SET_DELEGATE_SELECTOR`, or charges the creation of a target that
    /// receives value and does not exist, resolves a delegation and runs the
    /// target's code. A failure undoes every state and frame context change the
    /// frame made, its state gas included.
    fn execute_frame(
        &mut self,
        frame: &Frame,
        caller: Address,
    ) -> Result<(bool, u64, Vec<Log>), VMError> {
        let sender = self.frame_ctx_mut()?.tx.sender;
        let target = frame.target.unwrap_or(sender);
        let budget = frame.gas_limit;
        let mode = frame.execution_mode();

        let frame_context_checkpoint = self.frame_ctx_mut()?.checkpoint();
        let frame_checkpoint = self
            .state_journal
            .checkpoint(self.db.bal_recorder.as_ref().map(|r| r.checkpoint()));
        let state_gas_used_at_entry = self.state_gas_used;
        let logs_before = self.substate.logs_len();
        self.substate.push_backup();
        let backup_depth = self.substate.backup_depth();

        // Undo everything the frame did: its state, substate, BAL writes, state gas
        // and frame context changes.
        macro_rules! fail_frame {
            ($vm:expr, $gas_used:expr) => {{
                while $vm.substate.backup_depth() >= backup_depth {
                    $vm.substate.revert_backup();
                }
                $vm.state_journal.rollback(frame_checkpoint, $vm.db)?;
                $vm.rollback_frame_context(frame_context_checkpoint)?;
                $vm.state_gas_used = state_gas_used_at_entry;
                $vm.state_gas_reservoir = frame.state_gas_limit;
                return Ok((false, $gas_used, Vec::new()));
            }};
        }

        // Charge the resolved target's access: resolving its code is how the frame
        // is dispatched, so the charge applies whatever the frame goes on to run.
        let target_was_cold = self.substate.add_accessed_address(target);
        let access_cost = if target_was_cold {
            crate::gas_cost::COLD_ACCOUNT_ACCESS_AMSTERDAM
        } else {
            crate::gas_cost::WARM_ADDRESS_ACCESS_COST
        };
        let Some(mut gas_left) = budget.checked_sub(access_cost) else {
            fail_frame!(self, budget);
        };
        if let Some(recorder) = self.db.bal_recorder.as_mut() {
            recorder.record_touched_address(target);
        }

        let is_protocol_verifier = ethrex_common::types::is_protocol_verifier(&target);
        let target_code_hash = self.db.get_account(target)?.info.code_hash;
        if mode == FrameMode::Verify
            && !is_protocol_verifier
            && !self.address_is_precompile(&target)
            && target_code_hash == *ethrex_common::constants::EMPTY_KECCAK_HASH
        {
            match crate::opcode_handlers::frame_tx::execute_default_verify(self, frame, target) {
                Ok(true) => {
                    while self.substate.backup_depth() >= backup_depth {
                        self.substate.commit_backup();
                    }
                    return Ok((true, access_cost, Vec::new()));
                }
                Ok(false) => fail_frame!(self, access_cost),
                Err(e) if e.should_propagate() => return Err(e),
                // The approval's sender creation exceeded the frame's state pool.
                Err(_) => fail_frame!(self, budget),
            }
        }

        // As with an ordinary CALL, a frame whose caller cannot cover its value
        // fails, having paid only the access charge.
        if !frame.value.is_zero() {
            self.db.observe_balance(caller);
            let caller_balance = self.db.get_account(caller)?.info.balance;
            if frame_value_exceeds_balance(caller_balance, frame.value) {
                fail_frame!(self, access_cost);
            }
        }
        // EIP-8141 set-delegate operation of the default code. Its value would go
        // from the sender to itself, which changes no balance, and a sender that
        // covers a non-zero value exists, so nothing is transferred or charged for it.
        if mode == FrameMode::Sender
            && target == sender
            && target_code_hash == *ethrex_common::constants::EMPTY_KECCAK_HASH
            && frame
                .data
                .starts_with(&ethrex_common::types::SET_DELEGATE_SELECTOR)
        {
            match crate::opcode_handlers::frame_tx::execute_default_set_delegate(
                self, frame, sender, gas_left,
            ) {
                Ok(true) => {
                    while self.substate.backup_depth() >= backup_depth {
                        self.substate.commit_backup();
                    }
                    return Ok((
                        true,
                        access_cost.saturating_add(crate::gas_cost::SETSELFDELEGATE_WRITE_GAS),
                        Vec::new(),
                    ));
                }
                Ok(false) => fail_frame!(self, access_cost),
                Err(e) if e.should_propagate() => return Err(e),
                // A charge its pool could not cover.
                Err(_) => fail_frame!(self, budget),
            }
        }
        // EIP-2780: a value-carrying frame to an account that does not exist pays
        // for its creation from the frame's state pool.
        if !frame.value.is_zero() && self.db.get_account(target)?.is_empty() {
            let new_account = self.state_gas_new_account;
            if let Err(e) = self.increase_state_gas(new_account) {
                if e.should_propagate() {
                    return Err(e);
                }
                fail_frame!(self, budget);
            }
        }
        // A protocol verifier is claim-only: any frame but a proof frame targeting
        // it halts, consuming its budget.
        if is_protocol_verifier {
            fail_frame!(self, budget);
        }

        let (is_delegation_7702, delegation_access_cost, code_address, bytecode) =
            crate::utils::eip7702_get_code(
                self.db,
                &mut self.substate,
                target,
                self.env.config.fork,
            )?;
        if is_delegation_7702 {
            let Some(left) = gas_left.checked_sub(delegation_access_cost) else {
                fail_frame!(self, budget);
            };
            gas_left = left;
            if let Some(recorder) = self.db.bal_recorder.as_mut() {
                recorder.record_touched_address(code_address);
            }
        }

        // The frame's top-level call. `msg_value` carries `frame.value` so the code
        // sees it as CALLVALUE; the transfer itself, with its EIP-7708 log, is made
        // here, inside the call's backup, so a failing frame takes it back.
        let mut frame_stack = self.stack_pool.pop().unwrap_or_default();
        frame_stack.clear();
        let mut call_frame = CallFrame::new(
            caller,
            target,
            code_address,
            bytecode,
            frame.value,
            frame.data.clone().into(),
            mode == FrameMode::Verify,
            gas_left,
            0,
            false,
            false,
            0,
            0,
            frame_stack,
            Memory::default(),
        );
        call_frame.journal_checkpoint = frame_checkpoint.clone();
        call_frame.frame_context_checkpoint = Some(frame_context_checkpoint);

        let saved_call_frame = mem::replace(&mut self.current_call_frame, call_frame);
        let saved_call_frames = mem::take(&mut self.call_frames);
        let saved_tracer_checkpoint = self.tracer.checkpoint();
        let outcome: Result<ContextResult, VMError> = (|| {
            if !frame.value.is_zero() {
                self.transfer(caller, target, frame.value)?;
                self.add_eth_transfer_logs(caller, target, frame.value);
            }
            self.run_execution()
        })();
        let mut finished_frame = mem::replace(&mut self.current_call_frame, saved_call_frame);
        finished_frame.stack.clear();
        self.stack_pool.push(finished_frame.stack);
        self.call_frames = saved_call_frames;

        // What the frame charged before its top-level call: the target's access
        // and the resolution of its delegation.
        let entry_charges = budget.saturating_sub(gas_left);
        match outcome {
            Ok(ctx_result) if ctx_result.is_success() => {
                // `run_execution` commits the frame's own backup; any left open by a
                // precompile target are committed here so logs reach this scope.
                while self.substate.backup_depth() >= backup_depth {
                    self.substate.commit_backup();
                }
                self.commit_pending_delegations()?;
                let mut merged_logs = self.substate.current_logs();
                let logs = merged_logs.split_off(logs_before.min(merged_logs.len()));
                Ok((
                    true,
                    ctx_result.gas_used.saturating_add(entry_charges),
                    logs,
                ))
            }
            // A reverting frame consumed what it used; an exceptional halt
            // consumed its whole call budget, which `gas_used` reports.
            Ok(ctx_result) => {
                self.tracer.rollback(saved_tracer_checkpoint);
                fail_frame!(self, ctx_result.gas_used.saturating_add(entry_charges));
            }
            Err(e) if e.should_propagate() => Err(e),
            Err(_) => {
                self.tracer.rollback(saved_tracer_checkpoint);
                fail_frame!(self, budget);
            }
        }
    }

    /// EIP-8141 mempool entry point: set up the frame-tx context and observer,
    /// then simulate the validation prefix.
    ///
    /// Performs the frame-tx preamble (static constraints, fee budget, nonce,
    /// `FrameTxContext` init) -- the same checks `execute_frame_tx` runs before any
    /// frame -- then activates the
    /// [`ValidationObserver`](crate::validation_observer::ValidationObserver) for
    /// `sender` with the prefix's `deploy_index`, runs the prefix via
    /// [`VM::simulate_validation_prefix`], and returns the raw simulation
    /// result. Does NOT charge or refund gas. `canonical_paymaster_pay_frame`
    /// is the index of a canonical paymaster's pay frame (always `None` today);
    /// when set, the access-restriction skip fires for that frame.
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

        Self::validate_frame_tx_statically(&frame_tx)?;
        let fee_budget = frame_tx
            .fee_budget(self.env.base_fee_per_gas, self.env.base_blob_fee_per_gas)
            .ok_or_else(|| {
                VMError::from(crate::errors::TxValidationError::InsufficientMaxFeePerGas)
            })?;
        let sender_nonce = self.db.get_account(sender)?.info.nonce;
        if sender_nonce != frame_tx.nonce {
            return Err(VMError::from(
                crate::errors::TxValidationError::NonceMismatch {
                    expected: sender_nonce,
                    actual: frame_tx.nonce,
                },
            ));
        }

        self.frame_tx_context = Some(FrameTxContext {
            sender_approved: false,
            payer_address: None,
            frame_results: Vec::with_capacity(frame_tx.frames.len()),
            current_frame_index: 0,
            outstanding_charge_owners: FxHashMap::default(),
            journal: Vec::new(),
            sig_hash: frame_tx.compute_sig_hash(),
            tx: frame_tx.clone(),
            max_gas: frame_tx.max_gas(),
            fee_budget,
        });

        let expiry_verifier = ethrex_common::types::frame_tx_expiry_verifier();
        let mut observer = ValidationObserver::new(sender, deploy_index, expiry_verifier);
        observer.canonical_paymaster_pay_frame = canonical_paymaster_pay_frame;
        self.validation_observer = observer;

        self.simulate_validation_prefix(frame_indices)
    }

    /// EIP-8141 mempool validation-prefix simulation (local peer policy).
    ///
    /// Runs the frames of a frame transaction in order, up to the last frame of
    /// its validation prefix, under an active
    /// [`ValidationObserver`](crate::validation_observer::ValidationObserver),
    /// and stops as soon as the payer has been set. It runs them through the same
    /// [`VM::execute_frame`] and proof frame evaluation that block execution uses.
    /// A proof frame whose verifier is a protocol verifier depends on no state, so
    /// the mempool verifies its claim once, before reading any state, and the
    /// simulation only counts its budget.
    ///
    /// The caller must have set `frame_tx_context` and activated the observer.
    /// Does NOT charge fees or refund gas (mempool simulation only); state changes
    /// accumulate in the shared `db` and are discarded by the caller (a fresh
    /// simulation database).
    pub fn simulate_validation_prefix(
        &mut self,
        frame_indices: &[usize],
    ) -> Result<PrefixSimResult, VMError> {
        use ethrex_common::types::{FRAME_RECEIPT_STATUS_FAILURE, FRAME_RECEIPT_STATUS_SUCCESS};
        let frame_tx = match &self.tx {
            Transaction::FrameTransaction(ft) => ft.clone(),
            _ => {
                return Err(VMError::from(InternalError::Custom(
                    "simulate_validation_prefix called on non-frame tx".to_string(),
                )));
            }
        };
        let entry_point = ethrex_common::types::frame_tx_entry_point();

        let mut total_gas_used: u64 = 0;
        let mut any_revert = false;
        let Some(last_prefix_idx) = frame_indices.iter().copied().max() else {
            return Err(VMError::from(InternalError::Custom(
                "empty validation prefix".to_string(),
            )));
        };

        self.state_gas_isolated = true;
        for (frame_idx, frame) in frame_tx.frames.iter().enumerate() {
            if frame_idx > last_prefix_idx {
                break;
            }
            self.frame_ctx_mut()?.current_frame_index = frame_idx;
            self.validation_observer.current_frame_index = frame_idx;
            self.validation_observer.current_frame_mode = frame.mode;
            self.substate.clear_transient_storage();
            let mode = frame.execution_mode();
            if mode == FrameMode::Sender {
                // Structural rules exclude SENDER frames from the prefix.
                self.state_gas_isolated = false;
                return Err(VMError::from(InternalError::Custom(
                    "SENDER frame in validation prefix".to_string(),
                )));
            }
            self.env.origin = entry_point;
            self.state_gas_reservoir = frame.state_gas_limit;

            let (success, gas_used, state_gas_used, logs) = if mode == FrameMode::Proof {
                let verifier = frame.target.unwrap_or(frame_tx.sender);
                let holds = ethrex_common::types::is_protocol_verifier(&verifier)
                    || self.verify_proof_frame_claim(frame)?;
                (holds, frame.gas_limit, 0, Vec::new())
            } else {
                let (success, gas_used, logs) = self.execute_frame(frame, entry_point)?;
                let state_gas_used = if success {
                    frame
                        .state_gas_limit
                        .saturating_sub(self.state_gas_reservoir)
                } else {
                    0
                };
                (success, gas_used, state_gas_used, logs)
            };
            total_gas_used = total_gas_used.saturating_add(gas_used);
            let status = if success {
                FRAME_RECEIPT_STATUS_SUCCESS
            } else {
                FRAME_RECEIPT_STATUS_FAILURE
            };
            self.frame_ctx_mut()?
                .frame_results
                .push((status, gas_used, state_gas_used, logs));

            // A failed prefix frame is fatal: the transaction can never reach a
            // valid payer through a reverted proof, verify, pay or deploy frame.
            if !success {
                any_revert = true;
                break;
            }
            // Stop as soon as the payer has been set (the prefix is complete).
            if self.frame_ctx_mut()?.payer_address.is_some() {
                break;
            }
        }
        self.state_gas_isolated = false;

        let ctx = self.frame_ctx_mut()?;
        Ok(PrefixSimResult {
            any_revert,
            payer_address: ctx.payer_address,
            sender_approved: ctx.sender_approved,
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
            // So do the protocol verifiers, whose top-level calls halt.
            && !ethrex_common::types::is_protocol_verifier(&self.current_call_frame.code_address)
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

        // EIP-8141: a protocol verifier is claim-only, so a transaction's top-level
        // call to one halts exceptionally, consuming all its gas; the value it sends
        // is rolled back with the failed call. The account the value would have
        // created never exists, so its creation charge is refilled first and then
        // burned with the rest, as execution gas. A call to an account that
        // delegates to one is not a call to it, and runs that account's empty code.
        if self.env.config.fork >= Fork::Hegota
            && !self.current_call_frame.is_create
            && self.current_call_frame.code_address == self.current_call_frame.to
            && ethrex_common::types::is_protocol_verifier(&self.current_call_frame.to)
        {
            self.refund_new_account_state_gas(top_frame_new_account_charged)?;
            self.current_call_frame.gas_remaining = 0;
            return Ok(ContextResult {
                result: TxResult::Revert(ExceptionalHalt::InvalidOpcode.into()),
                gas_used: self.current_call_frame.gas_limit,
                gas_spent: self.current_call_frame.gas_limit,
                output: ReturnData::default(),
            });
        }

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
            let code_address = self.current_call_frame.code_address;
            let input = self.ecrecover_input(code_address, &self.current_call_frame.calldata)?;
            let result = self
                .execute_precompile(
                    code_address,
                    &self.current_call_frame.calldata,
                    precompile_gas_limit,
                    &mut gas_remaining,
                )
                .and_then(|ctx_result| {
                    self.check_ecrecover_signer_code(
                        code_address,
                        input,
                        ctx_result,
                        precompile_gas_limit,
                        &mut gas_remaining,
                    )
                });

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
        // EIP-8141: a proof frame's verifier runs in the pure context, whose opcode
        // table halts every instruction the context does not admit. Only the table
        // driven loop consults it, so the pure context never takes the fused or
        // tail-call fast paths.
        if self.pure_context {
            return match (self.opcode_tracer.active, self.validation_observer.active) {
                (false, false) => self.run_dispatch::<false, false>(),
                (false, true) => self.run_dispatch::<false, true>(),
                (true, false) => self.run_dispatch::<true, false>(),
                (true, true) => self.run_dispatch::<true, true>(),
            };
        }
        match (self.opcode_tracer.active, self.validation_observer.active) {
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
        if has_push0 {
            self.ensure_current_frame_basic_blocks();
        }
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
                let bb_table = if has_push0 {
                    frame.basic_blocks.as_ref().map(|h| h.as_table())
                } else {
                    None
                };
                let dispatch_buf = bb_table.map_or(raw_buf, |t| t.quickened());
                let vals = &mut *frame.stack.values;
                let memory = &mut frame.memory;
                let to = &frame.to.0;
                let msg_sender = &frame.msg_sender.0;
                let msg_value = &frame.msg_value;
                let calldata = &frame.calldata;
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
                        // Quickened fused basic-block sentinel (0xEE): single gas + stack check
                        // for the entire block; returns updated `(pc, sp)` directly in registers.
                        crate::basic_block::FUSED_BLOCK_SENTINEL if has_push0 => {
                            if let Some(table) = bb_table
                                && let Some(bb) = table.get(pc_of_current_op)
                            {
                                let stack_len = STACK_LIMIT - sp;
                                if gas >= i64::from(bb.gas)
                                    && stack_len >= usize::from(bb.min_stack)
                                    && stack_len + usize::from(bb.max_growth) <= STACK_LIMIT
                                {
                                    gas -= i64::from(bb.gas);
                                    let fused_env = crate::basic_block::FusedBlockEnv {
                                        to,
                                        msg_sender,
                                        msg_value,
                                        calldata_len: calldata.len(),
                                        bytecode_len: bytecode.len(),
                                        sub_return_data_len: sub_return_data.len(),
                                        memory_len: memory.len(),
                                    };
                                    (pc, sp) = crate::basic_block::execute_fused_block_regs(
                                        vals,
                                        raw_buf,
                                        &fused_env,
                                        pc_of_current_op,
                                        bb.end_pc as usize,
                                        sp,
                                    );
                                    continue;
                                }
                                #[expect(
                                    unsafe_code,
                                    reason = "pc_of_current_op bounded by padded bytecode len"
                                )]
                                let raw_op = unsafe { *raw_buf.get_unchecked(pc_of_current_op) };
                                break InnerExit::SlowOp(raw_op);
                            }
                            break InnerExit::SlowOp(opcode);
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
                                store_u64(vals.get_unchecked_mut(sp), 0);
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
                                        reason = "imm + 32 <= memory.len() and sp < STACK_LIMIT checked"
                                    )]
                                    unsafe {
                                        *vals.get_unchecked_mut(sp) =
                                            memory.load_word_in_bounds(imm);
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
                                        reason = "sp < STACK_LIMIT and imm + 32 <= memory.len() checked"
                                    )]
                                    unsafe {
                                        let val = *vals.get_unchecked(sp);
                                        memory.store_word_in_bounds(imm, val);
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
                                    let cond_zero = unsafe { vals.get_unchecked(sp).is_zero() };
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
                                    store_u64(vals.get_unchecked_mut(sp), imm as u64);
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
                                    let cond_zero = unsafe { vals.get_unchecked(sp).is_zero() };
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
                                    store_u64(vals.get_unchecked_mut(sp), imm as u64);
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
                                store_u64(vals.get_unchecked_mut(sp), val);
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
                                store_u64(vals.get_unchecked_mut(sp), val);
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
                                        let cond_zero = unsafe { vals.get_unchecked(sp).is_zero() };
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
                                        let cond_zero = unsafe { vals.get_unchecked(sp).is_zero() };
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
                                let top = vals.get_unchecked_mut(sp);
                                store_u64(top, u64::from(top.is_zero()));
                            }
                            continue;
                        }
                        // ADD (0x01)
                        0x01 if gas >= 3 && sp + 1 < STACK_LIMIT => {
                            gas -= 3;
                            #[expect(unsafe_code, reason = "sp + 1 < STACK_LIMIT checked")]
                            unsafe {
                                let lhs = *vals.get_unchecked(sp);
                                sp += 1;
                                let rhs = vals.get_unchecked_mut(sp);
                                *rhs = lhs.overflowing_add(*rhs).0;
                            }
                            continue;
                        }
                        // SUB (0x03)
                        0x03 if gas >= 3 && sp + 1 < STACK_LIMIT => {
                            gas -= 3;
                            #[expect(unsafe_code, reason = "sp + 1 < STACK_LIMIT checked")]
                            unsafe {
                                let lhs = *vals.get_unchecked(sp);
                                sp += 1;
                                let rhs = vals.get_unchecked_mut(sp);
                                *rhs = lhs.overflowing_sub(*rhs).0;
                            }
                            continue;
                        }
                        // LT (0x10)
                        0x10 if gas >= 3 && sp + 1 < STACK_LIMIT => {
                            gas -= 3;
                            #[expect(unsafe_code, reason = "sp + 1 < STACK_LIMIT checked")]
                            unsafe {
                                let lhs = *vals.get_unchecked(sp);
                                sp += 1;
                                let rhs = vals.get_unchecked_mut(sp);
                                store_u64(rhs, u64::from(lhs < *rhs));
                            }
                            continue;
                        }
                        // GT (0x11)
                        0x11 if gas >= 3 && sp + 1 < STACK_LIMIT => {
                            gas -= 3;
                            #[expect(unsafe_code, reason = "sp + 1 < STACK_LIMIT checked")]
                            unsafe {
                                let lhs = *vals.get_unchecked(sp);
                                sp += 1;
                                let rhs = vals.get_unchecked_mut(sp);
                                store_u64(rhs, u64::from(lhs > *rhs));
                            }
                            continue;
                        }
                        // EQ (0x14)
                        0x14 if gas >= 3 && sp + 1 < STACK_LIMIT => {
                            gas -= 3;
                            #[expect(unsafe_code, reason = "sp + 1 < STACK_LIMIT checked")]
                            unsafe {
                                let lhs = *vals.get_unchecked(sp);
                                sp += 1;
                                let rhs = vals.get_unchecked_mut(sp);
                                store_u64(rhs, u64::from(lhs == *rhs));
                            }
                            continue;
                        }
                        // AND (0x16)
                        0x16 if gas >= 3 && sp + 1 < STACK_LIMIT => {
                            gas -= 3;
                            #[expect(unsafe_code, reason = "sp + 1 < STACK_LIMIT checked")]
                            unsafe {
                                let lhs = *vals.get_unchecked(sp);
                                sp += 1;
                                let rhs = vals.get_unchecked_mut(sp);
                                *rhs = lhs & *rhs;
                            }
                            continue;
                        }
                        // OR (0x17)
                        0x17 if gas >= 3 && sp + 1 < STACK_LIMIT => {
                            gas -= 3;
                            #[expect(unsafe_code, reason = "sp + 1 < STACK_LIMIT checked")]
                            unsafe {
                                let lhs = *vals.get_unchecked(sp);
                                sp += 1;
                                let rhs = vals.get_unchecked_mut(sp);
                                *rhs = lhs | *rhs;
                            }
                            continue;
                        }
                        // XOR (0x18)
                        0x18 if gas >= 3 && sp + 1 < STACK_LIMIT => {
                            gas -= 3;
                            #[expect(unsafe_code, reason = "sp + 1 < STACK_LIMIT checked")]
                            unsafe {
                                let lhs = *vals.get_unchecked(sp);
                                sp += 1;
                                let rhs = vals.get_unchecked_mut(sp);
                                *rhs = lhs ^ *rhs;
                            }
                            continue;
                        }
                        // NOT (0x19)
                        0x19 if gas >= 3 && sp < STACK_LIMIT => {
                            gas -= 3;
                            #[expect(unsafe_code, reason = "sp < STACK_LIMIT checked")]
                            unsafe {
                                let top = vals.get_unchecked_mut(sp);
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
                            let top = unsafe { vals.get_unchecked_mut(sp) };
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
                                        reason = "offset + 32 <= memory.len() checked"
                                    )]
                                    {
                                        *top = unsafe { memory.load_word_in_bounds(offset) };
                                    }
                                    continue;
                                }
                            }
                            break InnerExit::SlowOp(opcode);
                        }
                        // MSTORE (0x52) in-bounds fast path
                        0x52 if !debug_enabled && gas >= 3 && sp + 1 < STACK_LIMIT => {
                            #[expect(unsafe_code, reason = "sp + 1 < STACK_LIMIT checked")]
                            let offset_u256 = unsafe { *vals.get_unchecked(sp) };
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
                                        reason = "sp + 1 < STACK_LIMIT and offset + 32 <= memory.len() checked"
                                    )]
                                    unsafe {
                                        let value = *vals.get_unchecked(sp + 1);
                                        memory.store_word_in_bounds(offset, value);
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
                            let dest_u256 = unsafe { *vals.get_unchecked(sp) };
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
                            let cond_zero = unsafe { vals.get_unchecked(sp + 1).is_zero() };
                            if cond_zero {
                                gas -= 10;
                                sp += 2;
                                continue;
                            }
                            #[expect(unsafe_code, reason = "sp < STACK_LIMIT checked")]
                            let dest_u256 = unsafe { *vals.get_unchecked(sp) };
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
                        _ => break InnerExit::SlowOp(opcode),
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

            // Struct-log pre-step capture (compiled out entirely when !TRACED).
            let gas_before_op = if TRACED {
                self.trace_pre_step(opcode, pc_of_current_op)
            } else {
                0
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
                self.trace_post_step(gas_before_op, &error);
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
    /// Static bans: `GASPRICE`, `BLOCKHASH`, `COINBASE`, `TIMESTAMP` (except when
    /// the current frame's target is EXPIRY_VERIFIER), `NUMBER`, `PREVRANDAO`,
    /// `GASLIMIT`, `BASEFEE`, `BLOBBASEFEE`, `SLOTNUM`, `INVALID`, `SELFDESTRUCT`,
    /// `SETSELFDELEGATE` (EIP-7851), `BALANCE`, `SELFBALANCE`, and `CALLCODE`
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
        const GASPRICE: u8 = 0x3A;
        const BLOCKHASH: u8 = 0x40;
        const COINBASE: u8 = 0x41;
        const TIMESTAMP: u8 = 0x42;
        const NUMBER: u8 = 0x43;
        const PREVRANDAO: u8 = 0x44;
        const GASLIMIT: u8 = 0x45;
        const BASEFEE: u8 = 0x48;
        const BLOBBASEFEE: u8 = 0x4A;
        const SLOTNUM: u8 = 0x4B;
        const INVALID: u8 = 0xFE;
        const SELFDESTRUCT: u8 = 0xFF;
        const BALANCE: u8 = 0x31;
        const SELFBALANCE: u8 = 0x47;
        const SETSELFDELEGATE: u8 = 0xA7;
        const GAS: u8 = 0x5A;
        const CALL: u8 = 0xF1;
        const CALLCODE: u8 = 0xF2;
        const DELEGATECALL: u8 = 0xF4;
        const STATICCALL: u8 = 0xFA;

        let is_call_family = matches!(opcode, CALL | CALLCODE | DELEGATECALL | STATICCALL);

        // Sequential GAS rule: a `GAS` on the previous iteration is only legal if
        // THIS opcode is a `*CALL`, or in a proof frame, whose gas depends only on
        // the transaction. Evaluate before updating `last_opcode`.
        let in_proof_frame =
            self.validation_observer.current_frame_mode == u8::from(FrameMode::Proof);
        if self.validation_observer.last_opcode == GAS && !is_call_family && !in_proof_frame {
            self.validation_observer
                .record_violation(FrameSimViolation::BannedOpcode(GAS));
        }

        // Carry `GAS` forward for the next iteration's check; reset otherwise.
        self.validation_observer.last_opcode = if opcode == GAS { GAS } else { 0 };

        let banned = match opcode {
            GASPRICE | BLOCKHASH | COINBASE | NUMBER | PREVRANDAO | GASLIMIT | BASEFEE
            | BLOBBASEFEE | SLOTNUM | INVALID | SELFDESTRUCT | SETSELFDELEGATE | BALANCE
            | SELFBALANCE => true,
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
        use crate::validation_observer::FrameSimViolation;
        if self.validation_observer.in_canonical_pay_frame() {
            return;
        }
        if address == self.validation_observer.sender {
            self.validation_observer.touched_sender_slots.push(slot);
        } else {
            self.validation_observer
                .record_violation(FrameSimViolation::StorageReadNonSender);
        }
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

    /// Struct-log pre-step capture, split out of the interpreter loop and kept
    /// cold + non-inlined so the hot dispatch loop stays small (this code is
    /// only reached when a struct-log tracer is active). Returns `gas_before`.
    #[cold]
    #[inline(never)]
    fn trace_pre_step(&mut self, opcode: u8, pc_of_current_op: usize) -> u64 {
        #[expect(
            clippy::as_conversions,
            reason = "gas_remaining is i64; clamp to 0 before converting to u64"
        )]
        let gas_before = self.current_call_frame.gas_remaining.max(0) as u64;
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
        gas_before
    }

    /// Struct-log post-step: patch gas_cost, refund-after-op, and error into the
    /// buffered entry. Cold + non-inlined for the same reason as `trace_pre_step`.
    #[cold]
    #[inline(never)]
    fn trace_post_step(&mut self, gas_before_op: u64, error: &OnceCell<VMError>) {
        #[expect(
            clippy::as_conversions,
            reason = "gas_remaining is i64; clamp to 0 before converting to u64"
        )]
        let gas_after = self.current_call_frame.gas_remaining.max(0) as u64;
        // Prefer the explicit opcode-overhead cost written by CALL/CREATE handlers;
        // fall back to the gas diff for all other opcodes.
        let gas_cost = self
            .opcode_tracer
            .last_opcode_gas_cost
            .take()
            .unwrap_or_else(|| gas_before_op.saturating_sub(gas_after));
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

    /// EIP-8151 (Hegota+): a successful `ecrecover` also pays for an access to the
    /// recovered address and a read of its code (cold or warm from the warm set
    /// before the read, plus one warm access), then warms the address, records it as
    /// a block access list read and reads its raw code. It returns empty output, as a
    /// failed recovery does, unless that code is empty or exactly an EIP-7702
    /// designation. It runs on the precompile's result, so the precompile cache keeps
    /// holding only what the calldata determines. An unpaid check halts the call out
    /// of gas and accesses nothing.
    ///
    /// An account holding other code can still vouch for one signature: its address
    /// is returned while its own transient storage holds a non-zero value under
    /// `keccak256(ECRECOVER_VOUCH_PREFIX || input)`, where `input` is the call's four
    /// words as recovery read them (see [`Self::ecrecover_input`]). Only code running
    /// as the account can write there. Looking up the vouch costs no gas, warms
    /// nothing and is no storage access for the block access list.
    ///
    /// During mempool simulation the observer records the signer checked, with
    /// whether the first input word, the digest, is the transaction's signature hash.
    pub(crate) fn check_ecrecover_signer_code(
        &mut self,
        code_address: Address,
        input: Option<[u8; 128]>,
        ctx_result: ContextResult,
        gas_limit: u64,
        gas_remaining: &mut u64,
    ) -> Result<ContextResult, VMError> {
        if self.env.config.fork < Fork::Hegota
            || !ctx_result.is_success()
            || self.effective_precompile_address(code_address) != precompiles::ECRECOVER.address
        {
            return Ok(ctx_result);
        }
        // A failed recovery returns empty output and reads no state.
        let Some(signer) = ctx_result
            .output
            .as_slice()
            .get(12..32)
            .map(Address::from_slice)
        else {
            return Ok(ctx_result);
        };

        let access_cost = if self.substate.is_address_accessed(&signer) {
            crate::gas_cost::WARM_ADDRESS_ACCESS_COST
        } else {
            crate::gas_cost::cold_account_access_cost(self.env.config.fork)
        };
        let code_check_cost = access_cost
            .checked_add(crate::gas_cost::WARM_ADDRESS_ACCESS_COST)
            .ok_or(InternalError::Overflow)?;
        if let Err(out_of_gas) =
            precompiles::increase_precompile_consumed_gas(code_check_cost, gas_remaining)
        {
            return Self::handle_precompile_result(Err(out_of_gas), gas_limit, *gas_remaining);
        }

        self.substate.add_accessed_address(signer);
        if let Some(recorder) = self.db.bal_recorder.as_mut() {
            recorder.record_touched_address(signer);
        }
        if self.validation_observer.active {
            let over_sig_hash = input
                .and_then(|input| input.get(..32).map(H256::from_slice))
                .is_some_and(|digest| {
                    self.frame_tx_context
                        .as_ref()
                        .is_some_and(|ctx| ctx.sig_hash == digest)
                });
            self.validation_observer
                .record_recovered_signer(signer, over_sig_hash);
        }
        let code = self.db.get_account_code(signer)?.code();
        let permitted = code.is_empty() || ethrex_common::types::is_eip7702_delegation(code);
        let output = if permitted || self.ecrecover_vouched(signer, input)? {
            ctx_result.output.into_bytes()
        } else {
            Bytes::new()
        };
        Self::handle_precompile_result(Ok(output), gas_limit, *gas_remaining)
    }

    /// Whether `signer` vouches, in its own transient storage, for the signature in
    /// the 128-byte `input` (EIP-8151).
    fn ecrecover_vouched(
        &self,
        signer: Address,
        input: Option<[u8; 128]>,
    ) -> Result<bool, VMError> {
        let input = input
            .ok_or_else(|| InternalError::Custom("ecrecover input was not captured".to_string()))?;
        let mut preimage = [0u8; 160];
        let (prefix, words) = preimage.split_at_mut(32);
        prefix.copy_from_slice(&ECRECOVER_VOUCH_PREFIX);
        words.copy_from_slice(&input);
        let key = U256::from_big_endian(&self.crypto.keccak256(&preimage));
        Ok(!self.substate.get_transient(&signer, &key).is_zero())
    }

    /// The four words an EIP-8151 `ecrecover` call at `code_address` reads: its call
    /// data zero-padded or truncated to 128 bytes. Captured from Hegota for calls to
    /// `ecrecover` only, so every other call pays nothing for it.
    pub(crate) fn ecrecover_input(
        &self,
        code_address: Address,
        calldata: &CallData,
    ) -> Result<Option<[u8; 128]>, VMError> {
        if self.env.config.fork < Fork::Hegota
            || self.effective_precompile_address(code_address) != precompiles::ECRECOVER.address
        {
            return Ok(None);
        }
        calldata.with_slice(|data| {
            let mut words = [0u8; 128];
            let len = data.len().min(128);
            if let (Some(to), Some(from)) = (words.get_mut(..len), data.get(..len)) {
                to.copy_from_slice(from);
            }
            Some(words)
        })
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

        let report = ExecutionReport {
            result: ctx_result.result.clone(),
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
        if matches!(self.hooks, VmHooks::L1WithBackup(_) | VmHooks::L2(_)) {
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
        use crate::constants::STACK_LIMIT;
        if self.opcode_tracer.cfg.disable_stack {
            return Vec::new();
        }
        let s = &self.current_call_frame.stack;
        // offset <= STACK_LIMIT by stack invariant.
        s.values
            .get(s.offset..STACK_LIMIT)
            .map(|slice| slice.iter().rev().copied().collect())
            .unwrap_or_default()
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
        use crate::constants::STACK_LIMIT;
        let offset = self.current_call_frame.stack.offset;
        if offset >= STACK_LIMIT {
            return None; // stack empty
        }

        // SLOAD/SSTORE operate on the call's storage context (`to`), not the code's
        // address. Under DELEGATECALL/CALLCODE these differ.
        let addr = self.current_call_frame.to;

        let stack_values = &self.current_call_frame.stack.values;
        let key_u256 = *stack_values.get(offset)?;
        let key = BigEndianHash::from_uint(&key_u256);

        if opcode == SLOAD {
            // Omit the entry on any read failure (incl. account not yet cached);
            // a zero value would be indistinguishable from a legitimate never-written slot.
            let v = self.get_storage_value(addr, key).ok()?;
            let value = BigEndianHash::from_uint(&v);
            Some((key, value))
        } else {
            // SSTORE: need two stack elements.
            let next_offset = offset.checked_add(1)?;
            if next_offset >= STACK_LIMIT {
                return None;
            }
            // values[offset+1] is the new value being written (second from top = stack[top-1]).
            let value_u256 = *self.current_call_frame.stack.values.get(next_offset)?;
            let value = BigEndianHash::from_uint(&value_u256);
            Some((key, value))
        }
    }
}

impl Substate {
    /// Initializes the VM substate, mainly adding addresses to the "accessed_addresses" field and the same with storage slots
    pub fn initialize(env: &Environment, tx: &Transaction) -> Result<Substate, VMError> {
        let fork = env.config.fork;

        // Add sender and recipient to accessed accounts [https://www.evm.codes/about#access_list]
        // Precompiles are NO LONGER inserted here — they are warm by construction (see
        // `is_warm_precompile`), removing the ~20-entry floor that used to dominate this set. The
        // remaining working set is small (sender + coinbase + recipient + access-list/touched
        // addresses; real p99 ~7), so a capacity of 8 covers most txs with little waste.
        let mut initial_accessed_addresses =
            AccessedAddresses::with_capacity_and_hasher(8, Default::default());
        // Storage slots are ~98% empty (p95 0, p99 4), so `default()` (alloc-free until first
        // insert) beats pre-sizing, which would tax the common empty case.
        let mut initial_accessed_storage_slots = AccessedStorageSlots::default();

        // Add Tx sender to accessed accounts
        initial_accessed_addresses.insert(env.origin);

        // [EIP-3651] - Add coinbase to accessed accounts after Shanghai
        if fork >= Fork::Shanghai {
            initial_accessed_addresses.insert(env.coinbase);
        }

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

        let substate = Substate::from_accesses_with_list(
            fork,
            initial_accessed_addresses,
            initial_accessed_storage_slots,
            initial_access_list_addresses,
        );

        Ok(substate)
    }

    /// Clears all per-transaction entries while retaining bounded buffer capacities so the
    /// allocation can be parked in a per-block pool without retaining unbounded memory from
    /// unusually large transactions.
    pub(crate) fn clear_for_pool(&mut self) {
        self.journal.clear();
        if self.journal.capacity() > 1024 {
            self.journal.shrink_to(256);
        }
        self.checkpoints.clear();
        if self.checkpoints.capacity() > 64 {
            self.checkpoints.shrink_to(16);
        }
        if !self.selfdestruct_set.is_empty() {
            self.selfdestruct_set.clear();
        }
        if self.selfdestruct_set.capacity() > 64 {
            self.selfdestruct_set.shrink_to(0);
        }
        if !self.accessed_addresses.is_empty() {
            self.accessed_addresses.clear();
        }
        if self.accessed_addresses.capacity() > 256 {
            self.accessed_addresses.shrink_to(64);
        }
        if !self.accessed_storage_slots.is_empty() {
            self.accessed_storage_slots.clear();
        }
        if self.accessed_storage_slots.capacity() > 256 {
            self.accessed_storage_slots.shrink_to(64);
        }
        self.initial_access_list_addresses.clear();
        if self.initial_access_list_addresses.capacity() > 64 {
            self.initial_access_list_addresses.shrink_to(0);
        }
        if !self.created_accounts.is_empty() {
            self.created_accounts.clear();
        }
        if self.created_accounts.capacity() > 64 {
            self.created_accounts.shrink_to(0);
        }
        self.refunded_gas = 0;
        if !self.transient_storage.is_empty() {
            self.transient_storage.clear();
        }
        if self.transient_storage.capacity() > 64 {
            self.transient_storage.shrink_to(0);
        }
        self.transient_journal.clear();
        if self.transient_journal.capacity() > 64 {
            self.transient_journal.shrink_to(0);
        }
        self.logs.clear();
        if self.logs.capacity() > 64 {
            self.logs.shrink_to(0);
        }
        self.pending_delegations.clear();
        // Keep `keccak_scratch` capacity across transactions in the block so bump-allocated
        // zkVM guests reuse the single buffer instead of re-allocating per transaction.
        self.keccak_scratch.clear_poison();
        self.keccak_scratch
            .get_mut()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
    }

    /// Resets a pooled `Substate` to the exact initial state produced by [`Substate::initialize`].
    pub(crate) fn reset_for_reuse(&mut self, env: &Environment, tx: &Transaction) {
        self.clear_for_pool();
        let fork = env.config.fork;
        self.fork = fork;

        self.accessed_addresses.insert(env.origin);
        if fork >= Fork::Shanghai {
            self.accessed_addresses.insert(env.coinbase);
        }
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
        VM {
            call_frames: Vec::new(),
            current_call_frame,
            env,
            validate_base_fee: true,
            substate: Substate::default(),
            state_journal: StateJournal::default(),
            db,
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
            state_gas_used: 0,
            state_gas_reservoir,
            state_gas_reservoir_initial: state_gas_reservoir,
            state_gas_spill: 0,
            state_gas_isolated: false,
            pure_context: false,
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
            #[cfg(all(
                feature = "nightly-tco",
                not(feature = "perf_opcode_timings"),
                not(target_os = "zkvm"),
                any(target_arch = "x86_64", target_arch = "aarch64")
            ))]
            tco_cache: TcoSlotCache::default(),
        }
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
    fn the_ecrecover_vouch_prefix_is_the_hash_of_its_domain() {
        use ethrex_crypto::{Crypto, NativeCrypto};
        assert_eq!(
            NativeCrypto.keccak256(b"EIP-8151 vouch"),
            super::ECRECOVER_VOUCH_PREFIX
        );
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

/// EIP-8141 set-delegate operation: the check of the sender's secp256k1 claim.
/// Under the current rules a sender without code reaches a `SENDER` frame only
/// through the default code's approval, which requires the same claim, so no
/// transaction runs this branch; here `execute_frame` runs with execution approved
/// directly and no proof in the transaction.
#[cfg(test)]
mod set_delegate_tests {
    use super::*;
    use crate::{
        EVMConfig,
        db::Database,
        errors::DatabaseError,
        gas_cost::{COLD_ACCOUNT_ACCESS_AMSTERDAM, WARM_ADDRESS_ACCESS_COST},
    };
    use ethrex_common::types::{
        Account, AccountState, ChainConfig, CodeMetadata, FrameTransaction, SET_DELEGATE_SELECTOR,
    };
    use std::sync::Arc;

    struct EmptyDb;
    impl Database for EmptyDb {
        fn get_account_state(&self, _: Address) -> Result<AccountState, DatabaseError> {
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
        fn get_account_code(&self, _: H256) -> Result<Code, DatabaseError> {
            Ok(Default::default())
        }
        fn get_code_metadata(&self, _: H256) -> Result<CodeMetadata, DatabaseError> {
            Ok(CodeMetadata { length: 0 })
        }
    }

    #[test]
    fn set_delegate_reverts_without_the_senders_claim() -> Result<(), VMError> {
        let sender = Address::repeat_byte(0x10);
        let delegate = Address::repeat_byte(0x40);
        let frame = Frame {
            mode: u8::from(FrameMode::Sender),
            flags: 0,
            target: None,
            gas_limit: 100_000,
            state_gas_limit: 100_000,
            value: U256::zero(),
            data: [&SET_DELEGATE_SELECTOR[..], delegate.as_bytes()]
                .concat()
                .into(),
        };
        let tx = FrameTransaction {
            chain_id: 1,
            nonce_keys: Vec::new(),
            nonce: 0,
            sender,
            frames: vec![frame.clone()],
            max_fee: U256::from(10u64).pow(U256::from(18)),
            max_priority_fee_per_gas: U256::one(),
            blob_versioned_hashes: Vec::new(),
            inner_hash: Default::default(),
            cached_canonical: Default::default(),
        };
        let mut accounts = FxHashMap::default();
        accounts.insert(
            sender,
            Account::new(
                U256::from(10u64).pow(U256::from(18)),
                Code::default(),
                0,
                FxHashMap::default(),
            ),
        );
        let mut db = GeneralizedDatabase::new_with_account_state(Arc::new(EmptyDb), accounts);
        let env = Environment {
            origin: sender,
            gas_limit: tx.max_gas(),
            block_gas_limit: 30_000_000,
            config: EVMConfig::new(Fork::Hegota, EVMConfig::canonical_values(Fork::Hegota)),
            chain_id: U256::one(),
            ..Default::default()
        };
        let fee_budget = tx
            .fee_budget(env.base_fee_per_gas, env.base_blob_fee_per_gas)
            .ok_or(InternalError::Overflow)?;
        let transaction = Transaction::FrameTransaction(tx.clone());
        let (success, execution_gas, logs, access_cost, state_gas_left) = {
            let mut vm = VM::new(
                env,
                &mut db,
                &transaction,
                LevmCallTracer::disabled(),
                VMType::L1,
                ethrex_crypto::native_crypto(),
                None,
            )?;
            vm.frame_tx_context = Some(FrameTxContext {
                sender_approved: true,
                payer_address: None,
                frame_results: Vec::new(),
                current_frame_index: 0,
                outstanding_charge_owners: FxHashMap::default(),
                journal: Vec::new(),
                sig_hash: tx.compute_sig_hash(),
                tx: tx.clone(),
                max_gas: tx.max_gas(),
                fee_budget,
            });
            vm.state_gas_isolated = true;
            vm.state_gas_reservoir = frame.state_gas_limit;
            let access_cost = if vm.substate.is_address_accessed(&sender) {
                WARM_ADDRESS_ACCESS_COST
            } else {
                COLD_ACCOUNT_ACCESS_AMSTERDAM
            };
            let (success, execution_gas, logs) = vm.execute_frame(&frame, sender)?;
            (
                success,
                execution_gas,
                logs,
                access_cost,
                vm.state_gas_reservoir,
            )
        };

        assert!(!success, "the frame reverts");
        assert_eq!(execution_gas, access_cost, "only the target's access");
        assert!(logs.is_empty());
        assert_eq!(state_gas_left, frame.state_gas_limit, "no state gas");
        assert!(!db.get_account(sender)?.has_code(), "no delegation");
        Ok(())
    }
}
