#![forbid(unsafe_code)]

//! Instant Sync (`--syncmode witness`) Stage 1: Stateless witness validation, verified live head
//! state overlay, reorg-safe compact history ring, and verified atomic handoff to full local storage.
//!
//! # Architecture & Safety Invariants
//!
//! - **Fast-path disabled check:** [`crate::Blockchain`] holds `OnceLock<Arc<WitnessSyncCoordinator>>`.
//!   Under `--syncmode full` or `--syncmode snap`, `active_witness_sync()` is a single
//!   `OnceLock::get()` returning `None` (no allocations, no locks, no behavioral change).
//! - **Authoritative local `ChainConfig` & L1 consensus parity:** Every block ingested via
//!   [`WitnessSyncCoordinator::validate_and_apply_witness_block`] is verified strictly against the
//!   coordinator's authoritative local `ChainConfig` (not witness-supplied fork schedules):
//!   1. Caller-supplied `Block` is RLP-normalized and any populated cached header hash is checked
//!      against the freshly computed hash (preventing stale cached header or tx-sender bypasses).
//!   2. Embedded trie node hash caches on `ExecutionWitness` are recursively cleared so pre-state
//!      and storage-trie roots are freshly verified from node contents.
//!   3. `execution_witness.chain_config` must match the authoritative local `ChainConfig` exactly.
//!   4. Witness ancestor headers hash to their claimed hashes and parent header matches
//!      `block.header.parent_hash`; reconstructed pre-state MPT root equals `parent_header.state_root`.
//!   5. Shared L1 validation (`validate_block_body`, `validate_block_pre_execution`,
//!      `validate_l1_transaction_types_for_block`), shared L1 LEVM (`new_l1_evm_with_crypto` with
//!      `StatelessExecutor` attached for LStar `EXECUTE`), `validate_gas_used`,
//!      `validate_receipts_root_and_logs_bloom`, `validate_requests_hash`, `validate_burned_fees`,
//!      `validate_block_access_list_hash`, and bit-for-bit `post_state_root == block.header.state_root`.
//!   6. Any failure leaves the active head and overlay completely unchanged and never poisons local
//!      `Store` invalid-block caches.
//! - **Truly read-only, fail-closed read provenance:** [`WitnessOverlayVmDb`] serves reads
//!   (`eth_getBalance`, `eth_getStorageAt`, `eth_getCode`, `eth_getTransactionCount`, `eth_call`)
//!   strictly via read-only lookups on the head block's `GuestProgramStateWrapper` (zero write
//!   locks, zero cache growth on RPC lookups, and post-deletion storage invalidation checked via
//!   account existence first), falling back only to the cumulative verified post-state overlay.
//!   Unproven accounts/slots/codes ALWAYS fail closed (`Err`) rather than fabricating zeroes.
//! - **Strictly enforced coordinator byte budget:** Retained history stores compact post-state
//!   diffs (not full historical MPTs), trie memory is bounded via `NodeRef::estimated_in_memory_bytes_bounded`,
//!   and incoming blocks whose mandatory retained state exceeds `max_total_memory_bytes` are
//!   rejected before publication. Note: outstanding reader-held `Arc<WitnessHeadSnapshot>` clones
//!   remain live until those in-flight RPCs complete.
//! - **Coherent FCU-serialized verified handoff:** Handoff verifies persisted canonical hashes
//!   (`get_canonical_block_hash_no_cache`), `has_state_root`, `!is_fcu_state_indeterminate()`,
//!   `!is_canonical_wal_sync_pending()`, and `!is_snap_sync_active()`, arms `handoff_pending`
//!   atomically before probing + notifies the `SyncManager` watcher to prevent lost wakeups, and
//!   performs all DB I/O strictly outside `self.state`.

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock};

use ethrex_common::constants::{EMPTY_KECCAK_HASH, EMPTY_TRIE_HASH};
use ethrex_common::types::block_execution_witness::{
    ExecutionWitness, GuestProgramState, GuestProgramStateError,
};
use ethrex_common::types::{
    AccountState, AccountUpdate, Block, BlockHash, BlockHeader, BlockNumber, ChainConfig, Code,
    CodeMetadata, ELASTICITY_MULTIPLIER, Receipt, validate_block_body,
};
use ethrex_common::{
    Address, H256, U256, validate_block_access_list_hash, validate_block_pre_execution,
    validate_burned_fees, validate_gas_used, validate_receipts_root_and_logs_bloom,
    validate_requests_hash,
};
use ethrex_crypto::Crypto;
use ethrex_rlp::decode::RLPDecode;
use ethrex_rlp::encode::RLPEncode;
use ethrex_storage::{Store, error::StoreError};
use ethrex_trie::Trie;
use ethrex_vm::{
    EvmError, GuestProgramStateWrapper, VmDatabase, alloc_size_bound, bytes_heap_bytes,
    code_heap_bytes, hash_map_table_bytes,
};
use tokio::sync::Notify;

/// Bounded coordinator defaults limiting retained witness/overlay state during background Snap Sync.
pub const DEFAULT_WITNESS_MAX_RETAINED_BLOCKS: usize = 64;
pub const DEFAULT_WITNESS_MAX_OVERLAY_ACCOUNTS: usize = 65_536;
pub const DEFAULT_WITNESS_MAX_OVERLAY_STORAGE_SLOTS: usize = 262_144;
pub const DEFAULT_WITNESS_MAX_OVERLAY_CODE_BYTES: usize = 64 * 1024 * 1024;
pub const DEFAULT_WITNESS_MAX_TOTAL_MEMORY_BYTES: usize = 128 * 1024 * 1024;
/// EVM `BLOCKHASH` accesses the 256 ancestors `[head - 256 ..= head - 1]`. We also retain `head`
/// itself so the next block inherits it directly, yielding at most `BLOCKHASH_WINDOW + 1` (257)
/// entries in `block_hashes`.
const BLOCKHASH_WINDOW: usize = 256;
const MAX_COHERENT_HANDOFF_ATTEMPTS: usize = 8;
const MAX_OPTIMISTIC_COMMIT_ATTEMPTS: usize = 8;
const ARC_HEADER_BYTES: usize = 2 * std::mem::size_of::<usize>();

/// Policy controlling how [`WitnessSyncCoordinator::validate_and_apply_witness_block_with_policy`]
/// handles blocks previously displaced by an earlier reorg.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum WitnessIngressPolicy {
    /// Default policy: reject delayed resubmissions of recently displaced blocks with
    /// [`WitnessSyncError::BlockPreviouslyDisplaced`] so stale deliveries cannot silently rewind
    /// a newer head.
    #[default]
    RejectDisplaced,
    /// Explicit consensus-authorized branch reselection (e.g. LMD-GHOST reorg `A -> B -> A`):
    /// allows re-selecting a previously displaced block after full cryptographic L1 validation
    /// and removes it from the displaced-hash ring upon commit.
    AllowConsensusReselection,
}

/// Configuration bounds for [`WitnessSyncCoordinator`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WitnessSyncConfig {
    /// Maximum recent verified blocks retained for compact reorg rollback (`>= 1`).
    pub max_retained_blocks: usize,
    /// Maximum accounts retained in the cumulative verified post-state overlay (`>= 1`).
    pub max_overlay_accounts: usize,
    /// Maximum storage slots retained across all accounts in the cumulative overlay (`>= 1`).
    pub max_overlay_storage_slots: usize,
    /// Maximum bytecode bytes retained in the cumulative overlay (`>= 1`).
    pub max_overlay_code_bytes: usize,
    /// Strict aggregate coordinator byte budget covering the head witness database (state +
    /// storage tries, bytecodes, headers, caches), retained compact history records, block-hash
    /// window, and cumulative verified overlay allocations (`>= 4096`).
    pub max_total_memory_bytes: usize,
}

impl Default for WitnessSyncConfig {
    fn default() -> Self {
        Self {
            max_retained_blocks: DEFAULT_WITNESS_MAX_RETAINED_BLOCKS,
            max_overlay_accounts: DEFAULT_WITNESS_MAX_OVERLAY_ACCOUNTS,
            max_overlay_storage_slots: DEFAULT_WITNESS_MAX_OVERLAY_STORAGE_SLOTS,
            max_overlay_code_bytes: DEFAULT_WITNESS_MAX_OVERLAY_CODE_BYTES,
            max_total_memory_bytes: DEFAULT_WITNESS_MAX_TOTAL_MEMORY_BYTES,
        }
    }
}

impl WitnessSyncConfig {
    fn normalized(self) -> Self {
        Self {
            max_retained_blocks: self.max_retained_blocks.max(1),
            max_overlay_accounts: self.max_overlay_accounts.max(1),
            max_overlay_storage_slots: self.max_overlay_storage_slots.max(1),
            max_overlay_code_bytes: self.max_overlay_code_bytes.max(1),
            max_total_memory_bytes: self.max_total_memory_bytes.max(4096),
        }
    }
}

/// Lifecycle phase of [`WitnessSyncCoordinator`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WitnessSyncPhase {
    /// Validating live blocks statelessly from witnesses while background Snap Sync builds local DB.
    StatelessLive,
    /// Local storage verified & activated; witness overlay released and all reads use local DB.
    HandedOff {
        handoff_block_number: BlockNumber,
        handoff_block_hash: BlockHash,
        handoff_state_root: H256,
    },
}

/// Summary returned upon validating and applying a witness-backed block.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WitnessBlockOutcome {
    pub block_number: BlockNumber,
    pub block_hash: BlockHash,
    pub state_root: H256,
    pub receipts_count: usize,
    pub account_updates_count: usize,
    /// Number of prior witness head blocks rewound if this block forked from a retained ancestor.
    pub reorg_depth: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HandoffStateMismatchDetails {
    pub block_number: BlockNumber,
    pub local_hash: BlockHash,
    pub local_root: H256,
    pub witness_hash: BlockHash,
    pub witness_root: H256,
}

impl std::fmt::Display for HandoffStateMismatchDetails {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "local store head #{} diverges from witness head (local hash={:#x} root={:#x}, witness hash={:#x} root={:#x})",
            self.block_number,
            self.local_hash,
            self.local_root,
            self.witness_hash,
            self.witness_root
        )
    }
}

/// Errors produced by stateless witness validation or local-store handoff.
#[derive(Debug, thiserror::Error)]
pub enum WitnessSyncError {
    #[error("witness sync already handed off to local storage at block #{handoff_block_number}")]
    AlreadyHandedOff { handoff_block_number: BlockNumber },
    #[error("witness chain_id mismatch: expected {expected}, got {actual}")]
    ChainIdMismatch { expected: u64, actual: u64 },
    #[error("witness chain_config diverges from authoritative local ChainConfig")]
    ChainConfigMismatch,
    #[error("block RLP normalization failed: {0}")]
    BlockNormalization(String),
    #[error(
        "caller-cached block header hash {cached:#x} disagrees with computed hash {computed:#x} for block #{block_number}"
    )]
    InconsistentCachedHeaderHash {
        block_number: BlockNumber,
        cached: BlockHash,
        computed: BlockHash,
    },
    #[error(
        "initial witness block #{block_number} (parent={parent_hash:#x}) does not connect to configured trusted anchor #{anchor_number} ({anchor_hash:#x})"
    )]
    TrustedAnchorMismatch {
        block_number: BlockNumber,
        parent_hash: BlockHash,
        anchor_number: BlockNumber,
        anchor_hash: BlockHash,
    },
    #[error("witness state reconstruction failed: {0}")]
    WitnessState(#[from] GuestProgramStateError),
    #[error("invalid ancestor block hash in witness at block #{0}")]
    InvalidWitnessBlockHash(u64),
    #[error(
        "witness parent header hash mismatch for block #{block_number}: block parent={block_parent:#x}, witness parent={witness_parent:#x}"
    )]
    ParentHeaderHashMismatch {
        block_number: BlockNumber,
        block_parent: BlockHash,
        witness_parent: BlockHash,
    },
    #[error(
        "witness pre-state root mismatch for block #{block_number}: expected parent state_root={expected:#x}, computed={computed:#x}"
    )]
    PreStateRootMismatch {
        block_number: BlockNumber,
        expected: H256,
        computed: H256,
    },
    #[error(
        "block #{block_number} (parent={parent_hash:#x}) does not connect to witness head #{head_number} ({head_hash:#x}) or any retained verified ancestor"
    )]
    ParentNotConnected {
        block_number: BlockNumber,
        parent_hash: BlockHash,
        head_number: BlockNumber,
        head_hash: BlockHash,
    },
    #[error(
        "witness head moved concurrently during validation (started at {started_head:?}, now {current_head:?}); refusing stale rewind"
    )]
    StaleValidationHead {
        started_head: Option<BlockHash>,
        current_head: Option<BlockHash>,
    },
    #[error(
        "block #{block_number} ({block_hash:#x}) was previously displaced by a newer branch; refusing silent rewind"
    )]
    BlockPreviouslyDisplaced {
        block_number: BlockNumber,
        block_hash: BlockHash,
    },
    #[error("embedded witness trie failed structural validation: {0}")]
    MalformedWitnessTrie(String),
    #[error(
        "witness supplied unauthenticated pre-state storage trie for hashed account {hashed_address:#x}: {reason}"
    )]
    UnauthenticatedStorageTrie {
        hashed_address: H256,
        reason: String,
    },
    #[error(
        "witness block headers violate single-block ancestor window for block #{block_number}: {reason}"
    )]
    InvalidWitnessHeaderRange {
        block_number: BlockNumber,
        reason: String,
    },
    #[error("block body validation failed: {0}")]
    BlockBodyValidation(String),
    #[error("block header pre-execution validation failed: {0}")]
    PreExecutionValidation(String),
    #[error("unsupported L2-only transaction type {0:#x} in L1 witness block")]
    UnsupportedTransactionType(u8),
    #[error("stateless EVM execution failed: {0}")]
    EvmExecution(#[from] EvmError),
    #[error("gas used validation failed: {0}")]
    GasValidation(String),
    #[error("receipts root / logs bloom validation failed: {0}")]
    ReceiptsValidation(String),
    #[error("execution requests hash validation failed: {0}")]
    RequestsValidation(String),
    #[error("burned fees validation failed: {0}")]
    BurnedFeesValidation(String),
    #[error("block access list hash validation failed: {0}")]
    BlockAccessListValidation(String),
    #[error(
        "post-execution state root mismatch for block #{block_number}: header={expected:#x}, computed={computed:#x}"
    )]
    PostStateRootMismatch {
        block_number: BlockNumber,
        expected: H256,
        computed: H256,
    },
    #[error(
        "witness block mandatory state ({required_bytes} bytes) exceeds coordinator budget ({max_bytes} bytes)"
    )]
    MemoryBudgetExceeded {
        required_bytes: usize,
        max_bytes: usize,
    },
    #[error("concurrent witness head mutation prevented commit after retry limit")]
    ConcurrentMutationRetryExhausted,
    #[error("local store error during witness handoff: {0}")]
    Store(#[from] StoreError),
    #[error("local store canonical forkchoice state is indeterminate; refusing witness handoff")]
    LocalStoreIndeterminate,
    #[error(
        "local snap sync recovery or canonical WAL confirmation is still active; deferring handoff"
    )]
    LocalSyncStillActive,
    #[error(
        "local store does not hold state for canonical head #{block_number} ({state_root:#x}); refusing handoff"
    )]
    LocalStateUnavailable {
        block_number: BlockNumber,
        state_root: H256,
    },
    #[error(
        "local store head #{local_number} is behind active witness head #{witness_number}; refusing premature handoff"
    )]
    LocalStoreBehindWitnessHead {
        local_number: BlockNumber,
        witness_number: BlockNumber,
    },
    #[error("{0}")]
    HandoffStateMismatch(Box<HandoffStateMismatchDetails>),
    #[error(
        "local store canonical hash at witness block #{witness_number} ({local_hash:?}) does not match verified witness hash {witness_hash:#x}"
    )]
    HandoffCanonicalDivergence {
        witness_number: BlockNumber,
        local_hash: Option<BlockHash>,
        witness_hash: BlockHash,
    },
    #[error("local canonical head or witness head moved concurrently during handoff verification")]
    HandoffConcurrentChange,
}

#[inline]
fn vec_buffer_bytes<T>(cap: usize) -> usize {
    alloc_size_bound(cap.saturating_mul(std::mem::size_of::<T>()))
}

#[inline]
fn btree_map_bytes<K, V>(len: usize) -> usize {
    if len == 0 {
        return 0;
    }
    // Rust std `BTreeMap` uses B = 6 (CAPACITY = 11 entries per node, min 5 entries per non-root
    // leaf). Charge full 11-slot leaf nodes plus conservative internal node upper bound so even
    // sparse 1-entry maps never under-count their real allocator footprint.
    let leaf_nodes = len.div_ceil(5);
    let internal_nodes = if len > 11 { len.div_ceil(25) } else { 0 };
    let entry_span =
        11usize.saturating_mul(std::mem::size_of::<K>().saturating_add(std::mem::size_of::<V>()));
    let leaf_node_bytes = alloc_size_bound(entry_span.saturating_add(64));
    let internal_node_bytes = alloc_size_bound(
        entry_span
            .saturating_add(12 * std::mem::size_of::<usize>())
            .saturating_add(64),
    );
    leaf_nodes
        .saturating_mul(leaf_node_bytes)
        .saturating_add(internal_nodes.saturating_mul(internal_node_bytes))
}

#[inline]
fn estimate_code_resident_bytes(code: &Code) -> usize {
    std::mem::size_of::<Code>().saturating_add(code_heap_bytes(code))
}

#[inline]
fn estimate_block_hashes_bytes(map: &HashMap<BlockNumber, BlockHash>) -> usize {
    alloc_size_bound(
        ARC_HEADER_BYTES.saturating_add(std::mem::size_of::<HashMap<BlockNumber, BlockHash>>()),
    )
    .saturating_add(hash_map_table_bytes::<BlockNumber, BlockHash>(
        map.capacity(),
    ))
}

/// Compact per-account post-block diff extracted from a verified block's post-state MPT.
#[derive(Debug, Clone)]
enum CompactAccountTransition {
    /// Account was explicitly removed or pruned by EIP-161 after execution (proven absent).
    Deleted,
    /// Account exists at its verified post-block `AccountState`.
    Existing {
        state: AccountState,
        removed_storage: bool,
        added_storage: Vec<(H256, U256)>,
    },
    /// Unexpected MPT read failure after execution — evict stale overlay entry to fail closed.
    EvictStale,
}

#[derive(Debug, Clone)]
struct CompactAccountPostState {
    address: Address,
    transition: CompactAccountTransition,
    codes: Vec<Code>,
}

impl CompactAccountPostState {
    fn estimated_bytes(&self) -> usize {
        let base = std::mem::size_of::<Self>();
        let storage_bytes = match &self.transition {
            CompactAccountTransition::Existing { added_storage, .. } => {
                vec_buffer_bytes::<(H256, U256)>(added_storage.capacity())
            }
            CompactAccountTransition::Deleted | CompactAccountTransition::EvictStale => 0,
        };
        let codes_vec_bytes = vec_buffer_bytes::<Code>(self.codes.capacity());
        let code_heap: usize = self.codes.iter().map(code_heap_bytes).sum();
        base.saturating_add(storage_bytes)
            .saturating_add(codes_vec_bytes)
            .saturating_add(code_heap)
    }
}

#[derive(Debug, Clone)]
enum OverlayAccount {
    /// Proven deleted (selfdestructed / cleared) on this verified chain.
    Deleted { generation: u64 },
    /// Proven existing at its latest verified post-block `AccountState`.
    Existing {
        generation: u64,
        state: AccountState,
        storage: HashMap<H256, U256>,
        /// True iff the account's storage was freshly created or wiped (`removed_storage == true`)
        /// along this verified chain (or proven `EMPTY_TRIE_HASH`), so any slot absent from
        /// `storage` is mathematically proven zero.
        storage_complete: bool,
    },
}

impl OverlayAccount {
    #[inline]
    fn generation(&self) -> u64 {
        match self {
            OverlayAccount::Deleted { generation }
            | OverlayAccount::Existing { generation, .. } => *generation,
        }
    }

    fn estimated_storage_bytes(&self) -> usize {
        match self {
            OverlayAccount::Deleted { .. } => 0,
            OverlayAccount::Existing { storage, .. } => {
                hash_map_table_bytes::<H256, U256>(storage.capacity())
            }
        }
    }
}

#[derive(Debug, Clone, Default)]
struct VerifiedOverlayState {
    accounts: HashMap<Address, OverlayAccount>,
    /// Peak observed `accounts.capacity()` since last compaction/reset so hashbrown tombstones
    /// introduced by evictions never under-report the backing table allocation (P1-R5-02).
    accounts_peak_cap: usize,
    /// Generation-tagged FIFO eviction queue: stale entries whose generation no longer matches
    /// `self.accounts[addr].generation()` are skipped during eviction so refreshed hot accounts
    /// are never evicted early.
    account_order: VecDeque<(Address, u64)>,
    next_generation: u64,
    storage_slots_count: usize,
    storage_capacity_bytes: usize,
    codes: HashMap<H256, Code>,
    /// Peak observed `codes.capacity()` since last compaction/reset (P1-R5-02).
    codes_peak_cap: usize,
    code_order: VecDeque<H256>,
    code_bytes: usize,
}

impl VerifiedOverlayState {
    fn estimated_bytes(&self) -> usize {
        let self_arc =
            alloc_size_bound(ARC_HEADER_BYTES.saturating_add(std::mem::size_of::<Self>()));
        let accounts_map = hash_map_table_bytes::<Address, OverlayAccount>(
            self.accounts.capacity().max(self.accounts_peak_cap),
        );
        let order_queue = vec_buffer_bytes::<(Address, u64)>(self.account_order.capacity());
        let codes_map =
            hash_map_table_bytes::<H256, Code>(self.codes.capacity().max(self.codes_peak_cap));
        let code_queue = vec_buffer_bytes::<H256>(self.code_order.capacity());
        self_arc
            .saturating_add(accounts_map)
            .saturating_add(order_queue)
            .saturating_add(self.storage_capacity_bytes)
            .saturating_add(codes_map)
            .saturating_add(code_queue)
            .saturating_add(self.code_bytes)
    }

    fn next_gen(&mut self) -> u64 {
        let g = self.next_generation;
        self.next_generation = self.next_generation.wrapping_add(1);
        g
    }

    fn remove_account_accounting(&mut self, addr: &Address) -> Option<OverlayAccount> {
        let removed = self.accounts.remove(addr);
        if let Some(ref acc) = removed {
            if let OverlayAccount::Existing { storage, .. } = acc {
                self.storage_slots_count = self.storage_slots_count.saturating_sub(storage.len());
            }
            self.storage_capacity_bytes = self
                .storage_capacity_bytes
                .saturating_sub(acc.estimated_storage_bytes());
        }
        removed
    }

    fn insert_code(&mut self, code: Code, max_code_bytes: usize) {
        if code.hash == *EMPTY_KECCAK_HASH || self.codes.contains_key(&code.hash) {
            return;
        }
        let resident = estimate_code_resident_bytes(&code);
        if resident > max_code_bytes {
            return;
        }
        while self.code_bytes.saturating_add(resident) > max_code_bytes {
            if !self.evict_oldest_code() {
                break;
            }
        }
        self.code_bytes = self.code_bytes.saturating_add(resident);
        self.code_order.push_back(code.hash);
        self.codes.insert(code.hash, code);
        self.codes_peak_cap = self.codes_peak_cap.max(self.codes.capacity());
    }

    fn evict_oldest_code(&mut self) -> bool {
        while let Some(oldest) = self.code_order.pop_front() {
            if let Some(evicted) = self.codes.remove(&oldest) {
                self.code_bytes = self
                    .code_bytes
                    .saturating_sub(estimate_code_resident_bytes(&evicted));
                return true;
            }
        }
        false
    }

    fn evict_oldest_account(&mut self) -> bool {
        while let Some((oldest, queued_gen)) = self.account_order.pop_front() {
            let matches_current = self
                .accounts
                .get(&oldest)
                .is_some_and(|acc| acc.generation() == queued_gen);
            if matches_current {
                self.remove_account_accounting(&oldest);
                return true;
            }
        }
        false
    }

    fn compact_account_order_if_needed(&mut self, max_accounts: usize) {
        if self.account_order.len() > max_accounts.saturating_mul(2).max(64) {
            let mut compacted = VecDeque::with_capacity(self.accounts.len());
            while let Some((addr, queued_gen)) = self.account_order.pop_front() {
                if self
                    .accounts
                    .get(&addr)
                    .is_some_and(|acc| acc.generation() == queued_gen)
                {
                    compacted.push_back((addr, queued_gen));
                }
            }
            self.account_order = compacted;
        }
    }

    /// Applies verified compact post-block diffs from a single cryptographically validated block.
    fn apply_compact_block(
        &mut self,
        post_states: &[CompactAccountPostState],
        config: &WitnessSyncConfig,
    ) {
        for item in post_states {
            for code in &item.codes {
                self.insert_code(code.clone(), config.max_overlay_code_bytes);
            }

            match &item.transition {
                CompactAccountTransition::Deleted => {
                    self.remove_account_accounting(&item.address);
                    self.enforce_account_cap(config.max_overlay_accounts);
                    let generation = self.next_gen();
                    self.accounts
                        .insert(item.address, OverlayAccount::Deleted { generation });
                    self.accounts_peak_cap = self.accounts_peak_cap.max(self.accounts.capacity());
                    self.account_order.push_back((item.address, generation));
                }
                CompactAccountTransition::EvictStale => {
                    self.remove_account_accounting(&item.address);
                }
                CompactAccountTransition::Existing {
                    state: exact_post_state,
                    removed_storage,
                    added_storage,
                } => {
                    let prev_entry = self.remove_account_accounting(&item.address);
                    let (mut storage, mut storage_complete) = match prev_entry {
                        Some(OverlayAccount::Existing {
                            storage,
                            storage_complete,
                            ..
                        }) => {
                            if *removed_storage {
                                drop(storage);
                                (HashMap::new(), true)
                            } else {
                                (storage, storage_complete)
                            }
                        }
                        Some(OverlayAccount::Deleted { .. }) => (HashMap::new(), true),
                        None => (HashMap::new(), *removed_storage),
                    };

                    if exact_post_state.storage_root == *EMPTY_TRIE_HASH {
                        let _ = std::mem::take(&mut storage);
                        storage_complete = true;
                    } else {
                        for &(slot, val) in added_storage {
                            storage.insert(slot, val);
                        }
                    }

                    if storage.len() > config.max_overlay_storage_slots {
                        let _ = std::mem::take(&mut storage);
                        storage_complete = exact_post_state.storage_root == *EMPTY_TRIE_HASH;
                    } else {
                        while self.storage_slots_count.saturating_add(storage.len())
                            > config.max_overlay_storage_slots
                        {
                            if !self.evict_oldest_account() {
                                break;
                            }
                        }
                    }

                    self.enforce_account_cap(config.max_overlay_accounts);
                    let generation = self.next_gen();
                    let new_acc = OverlayAccount::Existing {
                        generation,
                        state: *exact_post_state,
                        storage,
                        storage_complete,
                    };
                    if let OverlayAccount::Existing { ref storage, .. } = new_acc {
                        self.storage_slots_count =
                            self.storage_slots_count.saturating_add(storage.len());
                    }
                    self.storage_capacity_bytes = self
                        .storage_capacity_bytes
                        .saturating_add(new_acc.estimated_storage_bytes());
                    self.accounts.insert(item.address, new_acc);
                    self.accounts_peak_cap = self.accounts_peak_cap.max(self.accounts.capacity());
                    self.account_order.push_back((item.address, generation));
                }
            }
        }

        self.compact_account_order_if_needed(config.max_overlay_accounts);
    }

    fn enforce_account_cap(&mut self, max_accounts: usize) {
        while self.accounts.len() >= max_accounts {
            if !self.evict_oldest_account() {
                break;
            }
        }
    }

    /// Evicts oldest overlay entries and bytecodes until `estimated_bytes() <= budget_bytes`
    /// (or until the overlay is empty), releasing excess map/queue capacities cleanly.
    fn enforce_byte_budget(&mut self, budget_bytes: usize) {
        let mut shrank = false;
        while self.estimated_bytes() > budget_bytes {
            let evicted = if self.code_bytes > 0 && self.code_bytes >= self.storage_capacity_bytes {
                if self.evict_oldest_code() {
                    true
                } else {
                    self.evict_oldest_account()
                }
            } else if self.evict_oldest_account() {
                true
            } else {
                self.evict_oldest_code()
            };
            if !evicted {
                if !shrank {
                    self.shrink_capacities();
                    shrank = true;
                    continue;
                }
                break;
            }
        }
        if self.estimated_bytes() > budget_bytes {
            self.shrink_capacities();
        }
        if self.accounts.is_empty() && (self.accounts.capacity() > 0 || self.accounts_peak_cap > 0)
        {
            self.accounts = HashMap::new();
            self.account_order = VecDeque::new();
            self.accounts_peak_cap = 0;
        }
        if self.codes.is_empty() && (self.codes.capacity() > 0 || self.codes_peak_cap > 0) {
            self.codes = HashMap::new();
            self.code_order = VecDeque::new();
            self.codes_peak_cap = 0;
        }
    }

    fn shrink_capacities(&mut self) {
        if self.accounts.is_empty() {
            self.accounts = HashMap::new();
            self.account_order = VecDeque::new();
            self.accounts_peak_cap = 0;
        } else {
            // Reallocate cleanly to drop accumulated hashbrown tombstones before resetting peak.
            let mut compacted = HashMap::with_capacity(self.accounts.len());
            for (addr, acc) in self.accounts.drain() {
                compacted.insert(addr, acc);
            }
            self.accounts = compacted;
            self.account_order.shrink_to_fit();
            self.accounts_peak_cap = self.accounts.capacity();
        }
        if self.codes.is_empty() {
            self.codes = HashMap::new();
            self.code_order = VecDeque::new();
            self.codes_peak_cap = 0;
        } else {
            let mut compacted = HashMap::with_capacity(self.codes.len());
            for (hash, code) in self.codes.drain() {
                compacted.insert(hash, code);
            }
            self.codes = compacted;
            self.code_order.shrink_to_fit();
            self.codes_peak_cap = self.codes.capacity();
        }
    }
}

/// Immutable verified head snapshot served lock-free to RPC readers (`eth_getBalance`,
/// `eth_getStorageAt`, `eth_getCode`, `eth_getTransactionCount`, `eth_call`).
#[derive(Clone)]
pub struct WitnessHeadSnapshot {
    header: Arc<BlockHeader>,
    block_hash: BlockHash,
    chain_config: ChainConfig,
    head_state_db: GuestProgramStateWrapper,
    head_witness_bytes: usize,
    overlay: Arc<VerifiedOverlayState>,
    block_hashes: Arc<HashMap<BlockNumber, BlockHash>>,
}

impl WitnessHeadSnapshot {
    pub fn header(&self) -> &Arc<BlockHeader> {
        &self.header
    }

    pub fn block_number(&self) -> BlockNumber {
        self.header.number
    }

    pub fn block_hash(&self) -> BlockHash {
        self.block_hash
    }

    pub fn state_root(&self) -> H256 {
        self.header.state_root
    }

    pub fn chain_config(&self) -> ChainConfig {
        self.chain_config
    }

    /// Returns a [`VmDatabase`] view pinned to this immutable verified witness head snapshot.
    pub fn vm_db(&self) -> WitnessOverlayVmDb {
        WitnessOverlayVmDb {
            snapshot: self.clone(),
        }
    }
}

/// Strictly read-only, fail-closed [`VmDatabase`] backed by a verified [`WitnessHeadSnapshot`].
///
/// Query resolution order guarantees cryptographic soundness and zero write-lock contention:
/// 1. First query the head block's post-execution `GuestProgramStateWrapper` strictly via
///    read-only lookups (`get_account_state_readonly` / `get_storage_slot_readonly`), which
///    never mutate `account_hashes_by_address` or `verified_storage_roots` and always check
///    account existence before consulting any storage trie.
/// 2. Only when a branch was pruned from the head witness (`Err`), consult the cumulative verified
///    post-state overlay populated strictly by consecutive verified `AccountUpdate`s on this chain.
/// 3. If neither proves the account/slot/code, return `Err(EvmError::DB(..))` — NEVER fabricate a
///    zero balance, zero nonce, empty bytecode, or zero storage slot.
#[derive(Clone)]
pub struct WitnessOverlayVmDb {
    snapshot: WitnessHeadSnapshot,
}

impl WitnessOverlayVmDb {
    pub fn header(&self) -> &Arc<BlockHeader> {
        &self.snapshot.header
    }
}

impl VmDatabase for WitnessOverlayVmDb {
    fn get_account_state(&self, address: Address) -> Result<Option<AccountState>, EvmError> {
        match self
            .snapshot
            .head_state_db
            .get_account_state_readonly(address)
        {
            Ok(state) => Ok(state),
            Err(_) => match self.snapshot.overlay.accounts.get(&address) {
                Some(OverlayAccount::Deleted { .. }) => Ok(None),
                Some(OverlayAccount::Existing { state, .. }) => Ok(Some(*state)),
                None => Err(EvmError::DB(format!(
                    "account {address:#x} is not present in active witness overlay at block #{} while node is syncing",
                    self.snapshot.header.number
                ))),
            },
        }
    }

    fn get_storage_slot(&self, address: Address, key: H256) -> Result<Option<U256>, EvmError> {
        match self
            .snapshot
            .head_state_db
            .get_storage_slot_readonly(address, key)
        {
            Ok(slot) => Ok(slot),
            Err(_) => match self.snapshot.overlay.accounts.get(&address) {
                Some(OverlayAccount::Deleted { .. }) => Ok(None),
                Some(OverlayAccount::Existing {
                    storage,
                    storage_complete,
                    ..
                }) => {
                    if let Some(&val) = storage.get(&key) {
                        Ok((!val.is_zero()).then_some(val))
                    } else if *storage_complete {
                        Ok(None)
                    } else {
                        Err(EvmError::DB(format!(
                            "storage slot {key:#x} of {address:#x} is not present in active witness overlay at block #{} while node is syncing",
                            self.snapshot.header.number
                        )))
                    }
                }
                None => Err(EvmError::DB(format!(
                    "storage slot {key:#x} of {address:#x} is not present in active witness overlay at block #{} while node is syncing",
                    self.snapshot.header.number
                ))),
            },
        }
    }

    fn get_account_code(&self, code_hash: H256) -> Result<Code, EvmError> {
        if code_hash == *EMPTY_KECCAK_HASH {
            return Ok(Code::default());
        }
        match self.snapshot.head_state_db.get_account_code(code_hash) {
            Ok(code) => Ok(code),
            Err(_) => self
                .snapshot
                .overlay
                .codes
                .get(&code_hash)
                .cloned()
                .ok_or_else(|| {
                    EvmError::DB(format!(
                        "bytecode {code_hash:#x} is not present in active witness overlay at block #{} while node is syncing",
                        self.snapshot.header.number
                    ))
                }),
        }
    }

    fn get_code_metadata(&self, code_hash: H256) -> Result<CodeMetadata, EvmError> {
        if code_hash == *EMPTY_KECCAK_HASH {
            return Ok(CodeMetadata { length: 0 });
        }
        match self.snapshot.head_state_db.get_code_metadata(code_hash) {
            Ok(meta) => Ok(meta),
            Err(_) => self
                .snapshot
                .overlay
                .codes
                .get(&code_hash)
                .map(|c| CodeMetadata {
                    length: c.len() as u64,
                })
                .ok_or_else(|| {
                    EvmError::DB(format!(
                        "bytecode metadata {code_hash:#x} is not present in active witness overlay while node is syncing"
                    ))
                }),
        }
    }

    fn get_block_hash(&self, block_number: u64) -> Result<H256, EvmError> {
        match self.snapshot.head_state_db.get_block_hash(block_number) {
            Ok(hash) => Ok(hash),
            Err(_) => self
                .snapshot
                .block_hashes
                .get(&block_number)
                .copied()
                .ok_or_else(|| {
                    EvmError::DB(format!(
                        "block hash for #{block_number} is not present in active witness overlay while node is syncing"
                    ))
                }),
        }
    }

    fn get_chain_config(&self) -> Result<ChainConfig, EvmError> {
        Ok(self.snapshot.chain_config)
    }
}

struct VerifiedBlockRecord {
    header: Arc<BlockHeader>,
    block_hash: BlockHash,
    parent_hash: BlockHash,
    receipts: Arc<Vec<Receipt>>,
    account_updates_count: usize,
    compact_post_states: Arc<Vec<CompactAccountPostState>>,
    estimated_bytes: usize,
}

struct WitnessCoordinatorState {
    phase: WitnessSyncPhase,
    /// Monotonic commit version for optimistic off-lock snapshot preparation.
    version: u64,
    history: VecDeque<VerifiedBlockRecord>,
    history_bytes: usize,
    /// Bounded FIFO of block hashes recently displaced by a reorg so delayed resubmissions of an
    /// already-replaced branch cannot silently rewind a newer head.
    displaced_hashes: VecDeque<BlockHash>,
    overlay: Arc<VerifiedOverlayState>,
    block_hashes: Arc<HashMap<BlockNumber, BlockHash>>,
    current_snapshot: Option<WitnessHeadSnapshot>,
}

struct WitnessCoordinatorInner {
    /// Fast-path atomic predicate: `true` strictly while in [`WitnessSyncPhase::StatelessLive`].
    /// Cleared atomically during handoff so steady-state RPCs incur zero lock acquisitions.
    stateless_live: AtomicBool,
    /// Armed atomically under `self.state` when Snap Sync signals completion and cleared only when
    /// `phase` transitions to [`WitnessSyncPhase::HandedOff`].
    handoff_pending: AtomicBool,
    state: RwLock<WitnessCoordinatorState>,
}

impl WitnessCoordinatorState {
    fn estimated_retained_bytes(&self) -> usize {
        let head_bytes = self
            .current_snapshot
            .as_ref()
            .map_or(0, |s| s.head_witness_bytes);
        let hashes_bytes = estimate_block_hashes_bytes(&self.block_hashes);
        let history_vec_bytes = vec_buffer_bytes::<VerifiedBlockRecord>(self.history.capacity());
        let displaced_bytes = vec_buffer_bytes::<BlockHash>(self.displaced_hashes.capacity());
        self.history_bytes
            .saturating_add(history_vec_bytes)
            .saturating_add(displaced_bytes)
            .saturating_add(head_bytes)
            .saturating_add(self.overlay.estimated_bytes())
            .saturating_add(hashes_bytes)
    }
}

/// Owned witness state extracted during handoff so large deallocations happen strictly AFTER
/// releasing both `self.inner.state` and `Store::lock_fcu()` on a blocking thread.
struct DisplacedWitnessState {
    _history: VecDeque<VerifiedBlockRecord>,
    _displaced_hashes: VecDeque<BlockHash>,
    _overlay: Arc<VerifiedOverlayState>,
    _snapshot: Option<WitnessHeadSnapshot>,
    _hashes: Arc<HashMap<BlockNumber, BlockHash>>,
}

/// Ensures any unvalidated `ExecutionWitness` dropped on an early error path dismantles its
/// embedded state and storage tries iteratively (O(1) call stack) so deeply nested malformed
/// tries cannot trigger a stack overflow during `Drop` (P1-R4-04).
struct IterativeWitnessGuard(Option<ExecutionWitness>);

impl IterativeWitnessGuard {
    fn new(witness: ExecutionWitness) -> Self {
        Self(Some(witness))
    }

    fn as_ref(&self) -> Option<&ExecutionWitness> {
        self.0.as_ref()
    }

    fn as_mut(&mut self) -> Option<&mut ExecutionWitness> {
        self.0.as_mut()
    }

    fn take(&mut self) -> Option<ExecutionWitness> {
        self.0.take()
    }
}

impl Drop for IterativeWitnessGuard {
    fn drop(&mut self) {
        if let Some(witness) = self.0.take() {
            if let Some(root) = witness.state_trie_root {
                root.dispose_iteratively();
            }
            for root in witness.storage_trie_roots.into_values() {
                root.dispose_iteratively();
            }
        }
    }
}

/// Coordinates Instant Sync (`--syncmode witness`) stateless live block validation, live head RPC
/// serving, bounded reorg rollback, and coherent verified atomic handoff to full local storage.
///
/// # Lock Ordering
/// - Callers holding `Store::lock_fcu()` MAY call into `WitnessSyncCoordinator` methods.
/// - `WitnessSyncCoordinator` NEVER acquires `Store::lock_fcu()` inside `self.inner.state` and NEVER
///   performs any `Store` I/O while holding `self.inner.state` (`RwLock`).
pub struct WitnessSyncCoordinator {
    expected_chain_config: ChainConfig,
    /// Optional trusted anchor `(block_number, block_hash)` that the initial witness block must
    /// connect to (or match). When `None`, the Stage 1 in-process producer is responsible for
    /// authenticating the initial block against the consensus-selected chain.
    trusted_anchor: Option<(BlockNumber, BlockHash)>,
    config: WitnessSyncConfig,
    /// Explicit wakeup signal fired whenever `handoff_pending` is armed or witness head updates
    /// while handoff is pending so `SyncManager`'s watcher never misses a readiness edge.
    handoff_notify: Arc<Notify>,
    inner: Arc<WitnessCoordinatorInner>,
}

impl std::fmt::Debug for WitnessSyncCoordinator {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WitnessSyncCoordinator")
            .field("expected_chain_id", &self.expected_chain_config.chain_id)
            .field("trusted_anchor", &self.trusted_anchor)
            .field("config", &self.config)
            .field("stateless_live", &self.is_stateless_live())
            .field("handoff_pending", &self.is_handoff_pending())
            .finish_non_exhaustive()
    }
}

impl WitnessSyncCoordinator {
    pub fn new(expected_chain_config: ChainConfig, config: WitnessSyncConfig) -> Self {
        Self {
            expected_chain_config,
            trusted_anchor: None,
            config: config.normalized(),
            handoff_notify: Arc::new(Notify::new()),
            inner: Arc::new(WitnessCoordinatorInner {
                stateless_live: AtomicBool::new(true),
                handoff_pending: AtomicBool::new(false),
                state: RwLock::new(WitnessCoordinatorState {
                    phase: WitnessSyncPhase::StatelessLive,
                    version: 0,
                    history: VecDeque::new(),
                    history_bytes: 0,
                    displaced_hashes: VecDeque::new(),
                    overlay: Arc::new(VerifiedOverlayState::default()),
                    block_hashes: Arc::new(HashMap::new()),
                    current_snapshot: None,
                }),
            }),
        }
    }

    /// Pins an explicit trusted anchor `(block_number, block_hash)` (e.g. genesis or a
    /// consensus-authenticated checkpoint) that the initial witness block must connect to.
    pub fn with_trusted_anchor(mut self, block_number: BlockNumber, block_hash: BlockHash) -> Self {
        self.trusted_anchor = Some((block_number, block_hash));
        self
    }

    /// Lock-free check whether witness mode is still actively serving stateless state.
    #[inline]
    pub fn is_stateless_live(&self) -> bool {
        self.inner.stateless_live.load(Ordering::Acquire)
    }

    /// Lock-free check whether a deferred handoff retry is armed waiting for local catch-up.
    #[inline]
    pub fn is_handoff_pending(&self) -> bool {
        self.inner.handoff_pending.load(Ordering::Acquire)
    }

    /// Returns the wakeup notifier fired whenever `handoff_pending` is armed or witness head
    /// advances/reorgs while `handoff_pending` is active.
    #[inline]
    pub fn handoff_notify(&self) -> &Arc<Notify> {
        &self.handoff_notify
    }

    pub fn phase(&self) -> WitnessSyncPhase {
        self.inner
            .state
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .phase
            .clone()
    }

    pub fn config(&self) -> WitnessSyncConfig {
        self.config
    }

    pub fn expected_chain_config(&self) -> ChainConfig {
        self.expected_chain_config
    }

    /// Estimated aggregate bytes currently retained by the coordinator (head witness tries +
    /// bytecodes + headers + caches + compact history records + displaced-hash ring + cumulative
    /// overlay + block-hash window). Bounded by `config.max_total_memory_bytes` for all accepted
    /// coordinator states (in-flight RPC reader clones of prior snapshots live until dropped).
    pub fn estimated_memory_bytes(&self) -> usize {
        let guard = self.inner.state.read().unwrap_or_else(|e| e.into_inner());
        guard.estimated_retained_bytes()
    }

    /// Returns the active verified witness head snapshot (if in `StatelessLive` phase and at least
    /// one block has been validated).
    pub fn head_snapshot(&self) -> Option<WitnessHeadSnapshot> {
        if !self.is_stateless_live() {
            return None;
        }
        self.inner
            .state
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .current_snapshot
            .clone()
    }

    /// Returns the current verified witness head block number, if active and populated.
    pub fn head_block_number(&self) -> Option<BlockNumber> {
        self.head_snapshot().map(|s| s.block_number())
    }

    /// Returns the receipts for a retained verified block matching `block_hash`.
    pub fn receipts_for_block(&self, block_hash: BlockHash) -> Option<Arc<Vec<Receipt>>> {
        if !self.is_stateless_live() {
            return None;
        }
        let guard = self.inner.state.read().unwrap_or_else(|e| e.into_inner());
        guard
            .history
            .iter()
            .rev()
            .find(|r| r.block_hash == block_hash)
            .map(|r| Arc::clone(&r.receipts))
    }

    /// Arms `handoff_pending` strictly while still `StatelessLive` and notifies any watcher.
    /// Synchronized under `self.inner.state.write()` so a concurrent completion can never have its
    /// cleared `handoff_pending` resurrected after `HandedOff`.
    pub fn arm_handoff_pending(&self) -> bool {
        let armed = {
            let guard = self.inner.state.write().unwrap_or_else(|e| e.into_inner());
            if matches!(guard.phase, WitnessSyncPhase::StatelessLive) {
                self.inner.handoff_pending.store(true, Ordering::Release);
                true
            } else {
                self.inner.handoff_pending.store(false, Ordering::Release);
                false
            }
        };
        if armed {
            self.handoff_notify.notify_one();
        }
        armed
    }

    /// Validates a live block completely statelessly using `execution_witness` + L1 LEVM and advances
    /// (or reorgs within the retained window) the verified witness head overlay under the default
    /// [`WitnessIngressPolicy::RejectDisplaced`] policy.
    ///
    /// Executes RLP/trie cache normalization, LEVM, MPT root hashing, memory budget verification,
    /// overlay/reorg preparation, and displaced-state reclamation strictly OUTSIDE the coordinator
    /// write lock. Fail-closed: any validation or budget error leaves coordinator state untouched.
    pub fn validate_and_apply_witness_block(
        &self,
        block: &Block,
        execution_witness: ExecutionWitness,
        crypto: Arc<dyn Crypto + Send + Sync>,
    ) -> Result<WitnessBlockOutcome, WitnessSyncError> {
        self.validate_and_apply_witness_block_with_policy(
            block,
            execution_witness,
            crypto,
            WitnessIngressPolicy::RejectDisplaced,
        )
    }

    /// Validates and applies a live block statelessly with an explicit [`WitnessIngressPolicy`].
    ///
    /// Use [`WitnessIngressPolicy::AllowConsensusReselection`] when consensus explicitly re-selects
    /// a branch previously displaced by an earlier reorg (e.g. `A -> B -> A`), allowing the
    /// coordinator to switch back cleanly after full L1 verification instead of stranding.
    pub fn validate_and_apply_witness_block_with_policy(
        &self,
        block: &Block,
        execution_witness: ExecutionWitness,
        crypto: Arc<dyn Crypto + Send + Sync>,
        policy: WitnessIngressPolicy,
    ) -> Result<WitnessBlockOutcome, WitnessSyncError> {
        // Wrap immediately so ANY early error path disposes deeply nested malformed witness tries
        // iteratively with O(1) call stack (P1-R4-04, P1-R5-01).
        let witness_guard = IterativeWitnessGuard::new(execution_witness);

        // Phase A: validate authoritative ChainConfig, normalize caller input, verify block body,
        // and check linkage.
        let witness_chain_config = witness_guard
            .as_ref()
            .map(|w| w.chain_config)
            .unwrap_or_default();
        if witness_chain_config.chain_id != self.expected_chain_config.chain_id {
            return Err(WitnessSyncError::ChainIdMismatch {
                expected: self.expected_chain_config.chain_id,
                actual: witness_chain_config.chain_id,
            });
        }
        if witness_chain_config != self.expected_chain_config {
            return Err(WitnessSyncError::ChainConfigMismatch);
        }

        // Defensively RLP-round-trip `block` so caller-populated `BlockHeader::hash` and
        // `Transaction::sender_cache` / `inner_hash` caches are stripped and verified fresh.
        let clean_block = normalize_and_verify_block_input(block, crypto.as_ref())?;
        // Validate block body against header commitments BEFORE any duplicate-header shortcut so
        // a retained header paired with a tampered body is always rejected (P2-R5-03).
        validate_block_body(&clean_block.header, &clean_block.body, crypto.as_ref())
            .map_err(|e| WitnessSyncError::BlockBodyValidation(e.to_string()))?;
        let incoming_hash = clean_block.header.compute_block_hash(crypto.as_ref());

        let started_head_hash = {
            let guard = self.inner.state.read().unwrap_or_else(|e| e.into_inner());
            if let WitnessSyncPhase::HandedOff {
                handoff_block_number,
                ..
            } = guard.phase
            {
                return Err(WitnessSyncError::AlreadyHandedOff {
                    handoff_block_number,
                });
            }
            // Reject delayed resubmissions of a block already displaced by a newer branch unless
            // consensus explicitly authorized branch reselection (P1-R5-03).
            if policy == WitnessIngressPolicy::RejectDisplaced
                && guard.displaced_hashes.contains(&incoming_hash)
            {
                return Err(WitnessSyncError::BlockPreviouslyDisplaced {
                    block_number: clean_block.header.number,
                    block_hash: incoming_hash,
                });
            }
            // Idempotent duplicate check: already-accepted block never rewinds a newer head.
            if let Some(existing) = guard
                .history
                .iter()
                .rev()
                .find(|r| r.block_hash == incoming_hash)
            {
                return Ok(WitnessBlockOutcome {
                    block_number: existing.header.number,
                    block_hash: existing.block_hash,
                    state_root: existing.header.state_root,
                    receipts_count: existing.receipts.len(),
                    account_updates_count: existing.account_updates_count,
                    reorg_depth: 0,
                });
            }
            ensure_parent_connects(&guard.history, &clean_block, self.trusted_anchor)?;
            guard.history.back().map(|r| r.block_hash)
        };

        // Phase B: full L1-parity cryptographic stateless verification with NO lock held.
        let verified = verify_block_statelessly(
            &clean_block,
            incoming_hash,
            witness_guard,
            self.expected_chain_config,
            self.config.max_total_memory_bytes,
            crypto,
        )?;

        // Phase C: optimistic off-lock snapshot preparation + atomic non-mutating budget check.
        let max_displaced = self.config.max_retained_blocks.saturating_mul(2);
        let min_overlay_bytes = VerifiedOverlayState::default().estimated_bytes();
        let fresh_history_cap = VecDeque::<VerifiedBlockRecord>::with_capacity(1).capacity();
        let min_history_vec_bytes = vec_buffer_bytes::<VerifiedBlockRecord>(fresh_history_cap);
        for _ in 0..MAX_OPTIMISTIC_COMMIT_ATTEMPTS {
            let (
                observed_version,
                reorg_depth,
                base_overlay,
                base_hashes,
                surviving_len,
                surviving_history_bytes,
                observed_history_cap,
                observed_displaced_len,
                observed_displaced_cap,
                reorg_replay,
            ) = {
                let guard = self.inner.state.read().unwrap_or_else(|e| e.into_inner());
                if let WitnessSyncPhase::HandedOff {
                    handoff_block_number,
                    ..
                } = guard.phase
                {
                    return Err(WitnessSyncError::AlreadyHandedOff {
                        handoff_block_number,
                    });
                }
                // Reject delayed resubmissions of a block already displaced by a newer branch
                // unless consensus explicitly authorized branch reselection (P1-R5-03).
                if policy == WitnessIngressPolicy::RejectDisplaced
                    && guard.displaced_hashes.contains(&verified.block_hash)
                {
                    return Err(WitnessSyncError::BlockPreviouslyDisplaced {
                        block_number: clean_block.header.number,
                        block_hash: verified.block_hash,
                    });
                }
                // Re-check duplicate idempotently in case a concurrent caller committed this block.
                if let Some(existing) = guard
                    .history
                    .iter()
                    .rev()
                    .find(|r| r.block_hash == verified.block_hash)
                {
                    return Ok(WitnessBlockOutcome {
                        block_number: existing.header.number,
                        block_hash: existing.block_hash,
                        state_root: existing.header.state_root,
                        receipts_count: existing.receipts.len(),
                        account_updates_count: existing.account_updates_count,
                        reorg_depth: 0,
                    });
                }
                let current_head = guard.history.back().map(|r| r.block_hash);
                let reorg_depth =
                    ensure_parent_connects(&guard.history, &clean_block, self.trusted_anchor)?;
                // Prevent a delayed concurrent validation from silently rewinding a newer head
                // that committed after this validation started.
                if current_head != started_head_hash && reorg_depth > 0 {
                    return Err(WitnessSyncError::StaleValidationHead {
                        started_head: started_head_hash,
                        current_head,
                    });
                }
                let surviving_len = guard.history.len().saturating_sub(reorg_depth);
                let surviving_bytes: usize = guard
                    .history
                    .iter()
                    .take(surviving_len)
                    .map(|r| r.estimated_bytes)
                    .sum();
                let replay = if reorg_depth > 0 {
                    let common_ancestor_num = verified.parent_number;
                    let items: Vec<(
                        BlockNumber,
                        BlockHash,
                        BlockHash,
                        Arc<Vec<CompactAccountPostState>>,
                    )> = guard
                        .history
                        .iter()
                        .take(surviving_len)
                        .map(|r| {
                            (
                                r.header.number,
                                r.parent_hash,
                                r.block_hash,
                                Arc::clone(&r.compact_post_states),
                            )
                        })
                        .collect();
                    Some((common_ancestor_num, items))
                } else {
                    None
                };
                let surviving_displaced_len =
                    if policy == WitnessIngressPolicy::AllowConsensusReselection {
                        guard
                            .displaced_hashes
                            .iter()
                            .filter(|&&h| h != verified.block_hash)
                            .count()
                    } else {
                        guard.displaced_hashes.len()
                    };
                (
                    guard.version,
                    reorg_depth,
                    Arc::clone(&guard.overlay),
                    Arc::clone(&guard.block_hashes),
                    surviving_len,
                    surviving_bytes,
                    guard.history.capacity(),
                    surviving_displaced_len,
                    guard.displaced_hashes.capacity(),
                    replay,
                )
            };

            // Prepare next overlay and block-hash window strictly OUTSIDE any lock.
            let mut next_block_hashes: HashMap<BlockNumber, BlockHash> = (*base_hashes).clone();
            let mut next_overlay =
                if let Some((common_ancestor_num, surviving_records)) = reorg_replay {
                    next_block_hashes.retain(|&num, _| num <= common_ancestor_num);
                    let mut rebuilt = VerifiedOverlayState::default();
                    for (num, parent_hash, block_hash, diffs) in surviving_records {
                        if let Some(parent_num) = num.checked_sub(1) {
                            next_block_hashes.insert(parent_num, parent_hash);
                        }
                        next_block_hashes.insert(num, block_hash);
                        rebuilt.apply_compact_block(&diffs, &self.config);
                    }
                    rebuilt
                } else {
                    (*base_overlay).clone()
                };

            for &(num, hash) in &verified.ancestor_block_hashes {
                if num <= verified.parent_number {
                    next_block_hashes.insert(num, hash);
                }
            }
            next_block_hashes.insert(verified.parent_number, verified.parent_hash);
            next_block_hashes.insert(verified.header.number, verified.block_hash);
            prune_old_block_hashes(&mut next_block_hashes, verified.header.number);
            next_block_hashes.shrink_to_fit();

            let hashes_bytes = estimate_block_hashes_bytes(&next_block_hashes);
            let min_displaced_len = observed_displaced_len
                .saturating_add(reorg_depth)
                .min(max_displaced);
            let min_displaced_cap = if min_displaced_len == 0 {
                0
            } else {
                VecDeque::<BlockHash>::with_capacity(min_displaced_len).capacity()
            };
            let min_displaced_bytes = vec_buffer_bytes::<BlockHash>(min_displaced_cap);
            let mandatory_min_bytes = verified
                .head_witness_bytes
                .saturating_add(verified.record_bytes)
                .saturating_add(hashes_bytes)
                .saturating_add(min_overlay_bytes)
                .saturating_add(min_history_vec_bytes)
                .saturating_add(min_displaced_bytes);
            if mandatory_min_bytes > self.config.max_total_memory_bytes {
                return Err(WitnessSyncError::MemoryBudgetExceeded {
                    required_bytes: mandatory_min_bytes,
                    max_bytes: self.config.max_total_memory_bytes,
                });
            }

            next_overlay.apply_compact_block(&verified.compact_post_states, &self.config);

            // Size the overlay budget accounting for actual `history` and `displaced_hashes`
            // backing-buffer capacities so publication stays strictly within budget (P1-R4-02).
            let projected_history_cap = observed_history_cap.max(surviving_len.saturating_add(1));
            let projected_history_vec_bytes =
                vec_buffer_bytes::<VerifiedBlockRecord>(projected_history_cap);
            let projected_displaced_cap = observed_displaced_cap.max(min_displaced_len);
            let projected_displaced_bytes = vec_buffer_bytes::<BlockHash>(projected_displaced_cap);
            let fixed_for_overlay = verified
                .head_witness_bytes
                .saturating_add(verified.record_bytes)
                .saturating_add(hashes_bytes)
                .saturating_add(projected_history_vec_bytes)
                .saturating_add(projected_displaced_bytes);
            let reserved_for_history = surviving_history_bytes.min(
                self.config
                    .max_total_memory_bytes
                    .saturating_sub(fixed_for_overlay)
                    / 2,
            );
            let overlay_budget = self
                .config
                .max_total_memory_bytes
                .saturating_sub(fixed_for_overlay)
                .saturating_sub(reserved_for_history)
                .max(min_overlay_bytes);
            next_overlay.enforce_byte_budget(overlay_budget);

            let next_overlay_arc = Arc::new(next_overlay);
            let next_hashes_arc = Arc::new(next_block_hashes);

            let snapshot = WitnessHeadSnapshot {
                header: Arc::clone(&verified.header),
                block_hash: verified.block_hash,
                chain_config: self.expected_chain_config,
                head_state_db: verified.post_state_db.clone(),
                head_witness_bytes: verified.head_witness_bytes,
                overlay: Arc::clone(&next_overlay_arc),
                block_hashes: Arc::clone(&next_hashes_arc),
            };

            let new_record = VerifiedBlockRecord {
                header: Arc::clone(&verified.header),
                block_hash: verified.block_hash,
                parent_hash: verified.parent_hash,
                receipts: Arc::clone(&verified.receipts),
                account_updates_count: verified.account_updates_count,
                compact_post_states: Arc::clone(&verified.compact_post_states),
                estimated_bytes: verified.record_bytes,
            };

            // Acquire write lock strictly for version check, atomic budget check, and O(1) swaps.
            let mut reorg_popped: Vec<VerifiedBlockRecord> = Vec::new();
            let mut front_evicted: Vec<VerifiedBlockRecord> = Vec::new();
            let commit_result = {
                let mut guard = self.inner.state.write().unwrap_or_else(|e| e.into_inner());
                if let WitnessSyncPhase::HandedOff {
                    handoff_block_number,
                    ..
                } = guard.phase
                {
                    Err(WitnessSyncError::AlreadyHandedOff {
                        handoff_block_number,
                    })
                } else if guard.version != observed_version {
                    Ok(None)
                } else {
                    // Check exact minimal post-commit retained bytes strictly BEFORE mutating
                    // `guard.history` or `guard.displaced_hashes` so any budget rejection leaves
                    // live deques and their backing capacities 100% untouched (P2-R5-01).
                    let surviving_displaced_count =
                        if policy == WitnessIngressPolicy::AllowConsensusReselection {
                            guard
                                .displaced_hashes
                                .iter()
                                .filter(|&&h| h != verified.block_hash)
                                .count()
                        } else {
                            guard.displaced_hashes.len()
                        };
                    let next_displaced_len = surviving_displaced_count
                        .saturating_add(reorg_depth.min(guard.history.len()))
                        .min(max_displaced);
                    let fresh_displaced_cap = if next_displaced_len == 0 {
                        0
                    } else {
                        VecDeque::<BlockHash>::with_capacity(next_displaced_len).capacity()
                    };
                    let min_commit_bytes = new_record
                        .estimated_bytes
                        .saturating_add(vec_buffer_bytes::<VerifiedBlockRecord>(fresh_history_cap))
                        .saturating_add(vec_buffer_bytes::<BlockHash>(fresh_displaced_cap))
                        .saturating_add(verified.head_witness_bytes)
                        .saturating_add(next_overlay_arc.estimated_bytes())
                        .saturating_add(hashes_bytes);

                    if min_commit_bytes > self.config.max_total_memory_bytes {
                        Err(WitnessSyncError::MemoryBudgetExceeded {
                            required_bytes: min_commit_bytes,
                            max_bytes: self.config.max_total_memory_bytes,
                        })
                    } else {
                        if policy == WitnessIngressPolicy::AllowConsensusReselection {
                            guard.displaced_hashes.retain(|&h| h != verified.block_hash);
                        }
                        for _ in 0..reorg_depth {
                            if let Some(popped) = guard.history.pop_back() {
                                guard.history_bytes =
                                    guard.history_bytes.saturating_sub(popped.estimated_bytes);
                                if guard.displaced_hashes.len() >= max_displaced {
                                    let _ = guard.displaced_hashes.pop_front();
                                }
                                guard.displaced_hashes.push_back(popped.block_hash);
                                reorg_popped.push(popped);
                            }
                        }

                        guard.history_bytes = guard
                            .history_bytes
                            .saturating_add(new_record.estimated_bytes);
                        guard.history.push_back(new_record);

                        let compute_post_commit_bytes = |g: &WitnessCoordinatorState| -> usize {
                            g.history_bytes
                                .saturating_add(vec_buffer_bytes::<VerifiedBlockRecord>(
                                    g.history.capacity(),
                                ))
                                .saturating_add(vec_buffer_bytes::<BlockHash>(
                                    g.displaced_hashes.capacity(),
                                ))
                                .saturating_add(verified.head_witness_bytes)
                                .saturating_add(next_overlay_arc.estimated_bytes())
                                .saturating_add(hashes_bytes)
                        };

                        while guard.history.len() > 1
                            && (guard.history.len() > self.config.max_retained_blocks
                                || compute_post_commit_bytes(&guard)
                                    > self.config.max_total_memory_bytes)
                        {
                            if let Some(oldest) = guard.history.pop_front() {
                                guard.history_bytes =
                                    guard.history_bytes.saturating_sub(oldest.estimated_bytes);
                                front_evicted.push(oldest);
                            }
                        }

                        if compute_post_commit_bytes(&guard) > self.config.max_total_memory_bytes {
                            // Rebuild deques with exact minimal capacity matching `fresh_history_cap`
                            // and `fresh_displaced_cap` so final bytes <= `min_commit_bytes`.
                            let mut compact_h = VecDeque::with_capacity(guard.history.len());
                            for rec in guard.history.drain(..) {
                                compact_h.push_back(rec);
                            }
                            guard.history = compact_h;
                            let mut compact_d = if guard.displaced_hashes.is_empty() {
                                VecDeque::new()
                            } else {
                                VecDeque::with_capacity(guard.displaced_hashes.len())
                            };
                            for h in guard.displaced_hashes.drain(..) {
                                compact_d.push_back(h);
                            }
                            guard.displaced_hashes = compact_d;
                        }

                        let old_snapshot = guard.current_snapshot.replace(snapshot);
                        let old_overlay = std::mem::replace(&mut guard.overlay, next_overlay_arc);
                        let old_hashes =
                            std::mem::replace(&mut guard.block_hashes, next_hashes_arc);
                        guard.version = guard.version.wrapping_add(1);

                        let outcome = WitnessBlockOutcome {
                            block_number: verified.header.number,
                            block_hash: verified.block_hash,
                            state_root: verified.header.state_root,
                            receipts_count: verified.receipts.len(),
                            account_updates_count: verified.account_updates_count,
                            reorg_depth,
                        };
                        Ok(Some((outcome, old_snapshot, old_overlay, old_hashes)))
                    }
                }
            };

            // Drop displaced & evicted allocations strictly outside the write lock.
            drop(reorg_popped);
            drop(front_evicted);
            match commit_result {
                Ok(Some((outcome, old_snapshot, old_overlay, old_hashes))) => {
                    drop(old_snapshot);
                    drop(old_overlay);
                    drop(old_hashes);
                    // Wake the handoff watcher if handoff is already armed so witness-side branch
                    // convergence completes handoff without waiting for another local commit (P2-R4-01).
                    if self.is_handoff_pending() {
                        self.handoff_notify.notify_one();
                    }
                    return Ok(outcome);
                }
                Ok(None) => continue,
                Err(err) => return Err(err),
            }
        }

        Err(WitnessSyncError::ConcurrentMutationRetryExhausted)
    }

    /// Crate-internal FCU-serialized retry hook: arms `handoff_pending` BEFORE probing `store`
    /// (eliminating lost-wakeup races against concurrent canonical commits) and delegates to the
    /// sole public handoff entry point [`Self::complete_handoff_to_local_store`].
    pub(crate) async fn try_handoff_or_arm_retry_async(&self, store: &Store) {
        if !self.arm_handoff_pending() {
            return;
        }
        match self.complete_handoff_to_local_store(store).await {
            Ok(_) => {}
            Err(
                err @ (WitnessSyncError::LocalStoreBehindWitnessHead { .. }
                | WitnessSyncError::LocalStateUnavailable { .. }
                | WitnessSyncError::LocalSyncStillActive
                | WitnessSyncError::HandoffConcurrentChange),
            ) => {
                tracing::info!(
                    error = %err,
                    "Instant Sync witness handoff armed pending local canonical catch-up"
                );
            }
            Err(
                err @ (WitnessSyncError::HandoffStateMismatch(_)
                | WitnessSyncError::HandoffCanonicalDivergence { .. }),
            ) => {
                tracing::error!(
                    error = %err,
                    "Instant Sync witness handoff refused due to canonical divergence; keeping witness mode active and retry armed"
                );
            }
            Err(err) => {
                tracing::warn!(
                    error = %err,
                    "Instant Sync witness handoff deferred due to store error; retry armed"
                );
            }
        }
    }

    /// Acquires `store.lock_fcu().await` and atomically hands off from stateless witness mode to
    /// full local storage once `store` holds persisted canonical mappings and verified state for a
    /// coherent committed canonical head at or above the witness tip.
    ///
    /// This is the sole public handoff entry point so every production handoff is strictly
    /// serialized against concurrent forkchoice updates and Snap Sync pivot publications on `store`.
    /// Blocking backend lookups and displaced witness state deallocation execute on Tokio's
    /// blocking pool, with `fcu_guard` released strictly before large displaced allocations drop
    /// (P2-R4-04).
    pub async fn complete_handoff_to_local_store(
        &self,
        store: &Store,
    ) -> Result<WitnessSyncPhase, WitnessSyncError> {
        let fcu_guard = store.lock_fcu().await;
        let inner = Arc::clone(&self.inner);
        let store_clone = store.clone();
        tokio::task::spawn_blocking(move || {
            let res = complete_handoff_inner_locked(&inner, &store_clone);
            // Release FCU serialization lock BEFORE dropping large displaced witness allocations.
            drop(fcu_guard);
            match res {
                Ok((phase, displaced)) => {
                    drop(displaced);
                    Ok(phase)
                }
                Err(err) => Err(err),
            }
        })
        .await
        .map_err(|e| {
            WitnessSyncError::Store(StoreError::Custom(format!(
                "witness handoff blocking task failed: {e}"
            )))
        })?
    }
}

/// Private FCU-locked handoff implementation (caller MUST hold `store.lock_fcu()`).
/// Performs ZERO `Store` I/O while holding `inner.state`.
fn complete_handoff_inner_locked(
    inner: &WitnessCoordinatorInner,
    store: &Store,
) -> Result<(WitnessSyncPhase, Option<DisplacedWitnessState>), WitnessSyncError> {
    for _ in 0..MAX_COHERENT_HANDOFF_ATTEMPTS {
        if store.is_fcu_state_indeterminate() {
            return Err(WitnessSyncError::LocalStoreIndeterminate);
        }
        if store.is_canonical_wal_sync_pending()
            || store.is_snap_sync_active()
            || store.is_snap_recovery_in_progress()?
        {
            return Err(WitnessSyncError::LocalSyncStillActive);
        }

        let (gen_before, local_header) = store.canonical_head_snapshot();
        let local_number = local_header.number;
        let local_hash = local_header.hash();
        let local_root = local_header.state_root;

        // Verify persisted canonical mapping directly against backend (bypassing in-memory cache).
        if store.get_canonical_block_hash_no_cache(local_number)? != Some(local_hash) {
            return Err(WitnessSyncError::LocalStateUnavailable {
                block_number: local_number,
                state_root: local_root,
            });
        }
        if !store.has_state_root(local_root)? {
            return Err(WitnessSyncError::LocalStateUnavailable {
                block_number: local_number,
                state_root: local_root,
            });
        }

        // Observe current witness head under a brief read lock.
        let observed_witness_head = {
            let guard = inner.state.read().unwrap_or_else(|e| e.into_inner());
            if let WitnessSyncPhase::HandedOff { .. } = guard.phase {
                inner.handoff_pending.store(false, Ordering::Release);
                return Ok((guard.phase.clone(), None));
            }
            guard
                .current_snapshot
                .as_ref()
                .map(|s| (s.block_number(), s.block_hash(), s.state_root()))
        };

        // Validate witness continuity strictly outside coordinator locks (persisted lookup).
        if let Some((w_num, w_hash, w_root)) = observed_witness_head {
            if local_number < w_num {
                return Err(WitnessSyncError::LocalStoreBehindWitnessHead {
                    local_number,
                    witness_number: w_num,
                });
            }
            if local_number == w_num {
                if local_hash != w_hash || local_root != w_root {
                    return Err(WitnessSyncError::HandoffStateMismatch(Box::new(
                        HandoffStateMismatchDetails {
                            block_number: w_num,
                            local_hash,
                            local_root,
                            witness_hash: w_hash,
                            witness_root: w_root,
                        },
                    )));
                }
            } else {
                let canon_at_w = store.get_canonical_block_hash_no_cache(w_num)?;
                if canon_at_w != Some(w_hash) {
                    return Err(WitnessSyncError::HandoffCanonicalDivergence {
                        witness_number: w_num,
                        local_hash: canon_at_w,
                        witness_hash: w_hash,
                    });
                }
            }
        }

        // Commit phase transition under write lock while revalidating lock-free canonical store
        // generation/flags AND witness head (ZERO DB I/O inside `inner.state.write()`).
        let commit = {
            let mut guard = inner.state.write().unwrap_or_else(|e| e.into_inner());
            if let WitnessSyncPhase::HandedOff { .. } = guard.phase {
                inner.handoff_pending.store(false, Ordering::Release);
                return Ok((guard.phase.clone(), None));
            }
            if store.is_fcu_state_indeterminate() {
                return Err(WitnessSyncError::LocalStoreIndeterminate);
            }
            if store.is_canonical_wal_sync_pending() || store.is_snap_sync_active() {
                return Err(WitnessSyncError::LocalSyncStillActive);
            }
            let (gen_after, local_header_after) = store.canonical_head_snapshot();
            let current_witness_head = guard
                .current_snapshot
                .as_ref()
                .map(|s| (s.block_number(), s.block_hash(), s.state_root()));
            if gen_after != gen_before
                || local_header_after.hash() != local_hash
                || current_witness_head != observed_witness_head
            {
                None
            } else {
                let handed_off = WitnessSyncPhase::HandedOff {
                    handoff_block_number: local_number,
                    handoff_block_hash: local_hash,
                    handoff_state_root: local_root,
                };
                guard.phase = handed_off.clone();
                guard.version = guard.version.wrapping_add(1);
                inner.stateless_live.store(false, Ordering::Release);
                inner.handoff_pending.store(false, Ordering::Release);

                let displaced = DisplacedWitnessState {
                    _history: std::mem::take(&mut guard.history),
                    _displaced_hashes: std::mem::take(&mut guard.displaced_hashes),
                    _overlay: std::mem::replace(
                        &mut guard.overlay,
                        Arc::new(VerifiedOverlayState::default()),
                    ),
                    _snapshot: guard.current_snapshot.take(),
                    _hashes: std::mem::replace(&mut guard.block_hashes, Arc::new(HashMap::new())),
                };
                guard.history_bytes = 0;
                Some((handed_off, displaced))
            }
        };

        if let Some((phase, displaced)) = commit {
            tracing::info!(
                block_number = local_number,
                block_hash = %format!("{local_hash:#x}"),
                state_root = %format!("{local_root:#x}"),
                "Instant Sync (witness mode) handed off cleanly to full local storage"
            );
            return Ok((phase, Some(displaced)));
        }
    }

    Err(WitnessSyncError::HandoffConcurrentChange)
}

/// RLP-round-trips `block` so any caller-populated `BlockHeader::hash` `OnceCell` and
/// `Transaction::sender_cache` / `inner_hash` caches are stripped and verified fresh.
fn normalize_and_verify_block_input(
    block: &Block,
    crypto: &dyn Crypto,
) -> Result<Block, WitnessSyncError> {
    let encoded = block.encode_to_vec();
    let clean =
        Block::decode(&encoded).map_err(|e| WitnessSyncError::BlockNormalization(e.to_string()))?;
    let computed = clean.header.compute_block_hash(crypto);
    if let Some(&cached) = block.header.hash.get()
        && cached != computed
    {
        return Err(WitnessSyncError::InconsistentCachedHeaderHash {
            block_number: clean.header.number,
            cached,
            computed,
        });
    }
    let _ = clean.header.hash.set(computed);
    Ok(clean)
}

/// Checks whether `block` connects to the current witness head (returns `Ok(0)`) or a retained
/// verified ancestor in `history` (returns `Ok(reorg_depth)`). When `history` is empty, enforces
/// `trusted_anchor` if configured.
fn ensure_parent_connects(
    history: &VecDeque<VerifiedBlockRecord>,
    block: &Block,
    trusted_anchor: Option<(BlockNumber, BlockHash)>,
) -> Result<usize, WitnessSyncError> {
    let Some(head) = history.back() else {
        if let Some((anchor_number, anchor_hash)) = trusted_anchor {
            let extends_anchor = block.header.parent_hash == anchor_hash
                && block.header.number == anchor_number.saturating_add(1);
            if !extends_anchor {
                return Err(WitnessSyncError::TrustedAnchorMismatch {
                    block_number: block.header.number,
                    parent_hash: block.header.parent_hash,
                    anchor_number,
                    anchor_hash,
                });
            }
        }
        return Ok(0);
    };
    if block.header.parent_hash == head.block_hash && block.header.number == head.header.number + 1
    {
        return Ok(0);
    }
    for (idx_from_back, rec) in history.iter().rev().enumerate() {
        if block.header.parent_hash == rec.block_hash
            && block.header.number == rec.header.number + 1
        {
            return Ok(idx_from_back);
        }
    }
    if let Some(oldest) = history.front()
        && block.header.parent_hash == oldest.parent_hash
        && block.header.number == oldest.header.number
    {
        return Ok(history.len());
    }
    Err(WitnessSyncError::ParentNotConnected {
        block_number: block.header.number,
        parent_hash: block.header.parent_hash,
        head_number: head.header.number,
        head_hash: head.block_hash,
    })
}

/// Retains the 256 EVM `BLOCKHASH` ancestors `[head - 256 ..= head - 1]` plus `head` itself
/// (at most `BLOCKHASH_WINDOW + 1` = 257 entries).
fn prune_old_block_hashes(
    block_hashes: &mut HashMap<BlockNumber, BlockHash>,
    head_number: BlockNumber,
) {
    let floor = head_number.saturating_sub(BLOCKHASH_WINDOW as u64);
    block_hashes.retain(|&num, _| num >= floor && num <= head_number);
}

/// Conservatively accounts for all retained allocations inside `GuestProgramState`:
/// - `state_trie` and every `storage_tries` entry via `Trie::estimated_bytes_bounded` (including
///   reachable nodes, `dirty` / `pending_removal` hash sets & nibble buffers, and backing `TrieDB`),
/// - `codes_hashed` (padded bytecode, `Code::jumpdests_size_bound()`, and lazy wrapper bytes),
/// - `block_headers` (including actual variable-length `extra_data`),
/// - `account_hashes_by_address` and `verified_storage_roots` BTreeMap entries + node overhead.
///
/// Returns `Err(MemoryBudgetExceeded)` early if retained state exceeds `max_budget_bytes`.
fn estimate_guest_state_bytes_bounded(
    state: &GuestProgramState,
    max_budget_bytes: usize,
) -> Result<usize, WitnessSyncError> {
    let mut total = alloc_size_bound(
        ARC_HEADER_BYTES.saturating_add(std::mem::size_of::<RwLock<GuestProgramState>>()),
    )
    .saturating_add(bytes_heap_bytes(&state.parent_block_header.extra_data));

    // Account for state trie (nodes + dirty/pending_removal + backing TrieDB).
    let remaining = max_budget_bytes.saturating_sub(total);
    let Some(state_trie_bytes) = state.state_trie.estimated_bytes_bounded(remaining) else {
        return Err(WitnessSyncError::MemoryBudgetExceeded {
            required_bytes: max_budget_bytes.saturating_add(1),
            max_bytes: max_budget_bytes,
        });
    };
    total = total.saturating_add(state_trie_bytes);

    // Account for `storage_tries` BTreeMap nodes + every embedded storage trie.
    total = total.saturating_add(btree_map_bytes::<H256, Trie>(state.storage_tries.len()));
    if total > max_budget_bytes {
        return Err(WitnessSyncError::MemoryBudgetExceeded {
            required_bytes: total,
            max_bytes: max_budget_bytes,
        });
    }
    for storage_trie in state.storage_tries.values() {
        let remaining = max_budget_bytes.saturating_sub(total);
        let Some(trie_bytes) = storage_trie.estimated_bytes_bounded(remaining) else {
            return Err(WitnessSyncError::MemoryBudgetExceeded {
                required_bytes: max_budget_bytes.saturating_add(1),
                max_bytes: max_budget_bytes,
            });
        };
        total = total.saturating_add(trie_bytes);
    }

    // Account for `codes_hashed` BTreeMap nodes + allocator-rounded bytecode & jumpdest heap.
    total = total.saturating_add(btree_map_bytes::<H256, Code>(state.codes_hashed.len()));
    for code in state.codes_hashed.values() {
        total = total.saturating_add(code_heap_bytes(code));
    }

    // Account for `block_headers` BTreeMap nodes + `extra_data` heap bytes.
    total = total.saturating_add(btree_map_bytes::<u64, BlockHeader>(
        state.block_headers.len(),
    ));
    for hdr in state.block_headers.values() {
        total = total.saturating_add(bytes_heap_bytes(&hdr.extra_data));
    }

    total = total.saturating_add(btree_map_bytes::<Address, H256>(
        state.account_hashes_by_address.len(),
    ));
    total = total.saturating_add(btree_map_bytes::<H256, bool>(
        state.verified_storage_roots.len(),
    ));

    if total > max_budget_bytes {
        return Err(WitnessSyncError::MemoryBudgetExceeded {
            required_bytes: total,
            max_bytes: max_budget_bytes,
        });
    }
    Ok(total)
}

fn estimate_log_heap_bytes(log: &ethrex_common::types::Log) -> usize {
    vec_buffer_bytes::<H256>(log.topics.capacity()).saturating_add(bytes_heap_bytes(&log.data))
}

fn estimate_receipts_bytes(receipts: &Vec<Receipt>) -> usize {
    let arc_and_vec =
        alloc_size_bound(ARC_HEADER_BYTES.saturating_add(std::mem::size_of::<Vec<Receipt>>()))
            .saturating_add(vec_buffer_bytes::<Receipt>(receipts.capacity()));
    let nested: usize = receipts
        .iter()
        .map(|r| {
            let logs_cap = vec_buffer_bytes::<ethrex_common::types::Log>(r.logs.capacity());
            let logs_data: usize = r.logs.iter().map(estimate_log_heap_bytes).sum();
            let frames: usize = r.frame_receipts.as_ref().map_or(0, |frs| {
                let fr_cap = vec_buffer_bytes::<ethrex_common::types::FrameReceipt>(frs.capacity());
                let fr_logs: usize = frs
                    .iter()
                    .map(|fr| {
                        vec_buffer_bytes::<ethrex_common::types::Log>(fr.logs.capacity())
                            .saturating_add(fr.logs.iter().map(estimate_log_heap_bytes).sum())
                    })
                    .sum();
                fr_cap.saturating_add(fr_logs)
            });
            logs_cap.saturating_add(logs_data).saturating_add(frames)
        })
        .sum();
    arc_and_vec.saturating_add(nested)
}

fn extract_compact_post_states(
    updates: &[AccountUpdate],
    post_state_db: &GuestProgramStateWrapper,
) -> Vec<CompactAccountPostState> {
    let mut out = Vec::with_capacity(updates.len());
    for upd in updates {
        let mut codes = Vec::new();
        if let Some(code) = &upd.code
            && code.hash != *EMPTY_KECCAK_HASH
        {
            codes.push(code.clone());
        }

        let transition = if upd.removed {
            CompactAccountTransition::Deleted
        } else {
            match post_state_db.get_account_state_readonly(upd.address) {
                Ok(Some(exact_post_state)) => {
                    if exact_post_state.code_hash != *EMPTY_KECCAK_HASH
                        && !codes.iter().any(|c| c.hash == exact_post_state.code_hash)
                        && let Ok(code) = post_state_db.get_account_code(exact_post_state.code_hash)
                    {
                        codes.push(code);
                    }
                    let added_storage = if exact_post_state.storage_root == *EMPTY_TRIE_HASH {
                        Vec::new()
                    } else {
                        upd.added_storage
                            .iter()
                            .map(|(&slot, &val)| (slot, val))
                            .collect()
                    };
                    CompactAccountTransition::Existing {
                        state: exact_post_state,
                        removed_storage: upd.removed_storage,
                        added_storage,
                    }
                }
                Ok(None) => CompactAccountTransition::Deleted,
                Err(_) => CompactAccountTransition::EvictStale,
            }
        };

        out.push(CompactAccountPostState {
            address: upd.address,
            transition,
            codes,
        });
    }
    out
}

struct VerifiedStatelessBlock {
    header: Arc<BlockHeader>,
    block_hash: BlockHash,
    parent_number: BlockNumber,
    parent_hash: BlockHash,
    ancestor_block_hashes: Vec<(BlockNumber, BlockHash)>,
    receipts: Arc<Vec<Receipt>>,
    account_updates_count: usize,
    compact_post_states: Arc<Vec<CompactAccountPostState>>,
    post_state_db: GuestProgramStateWrapper,
    head_witness_bytes: usize,
    record_bytes: usize,
}

fn verify_block_statelessly(
    block: &Block,
    block_hash: BlockHash,
    mut witness_guard: IterativeWitnessGuard,
    expected_chain_config: ChainConfig,
    max_total_memory_bytes: usize,
    crypto: Arc<dyn Crypto + Send + Sync>,
) -> Result<VerifiedStatelessBlock, WitnessSyncError> {
    {
        let execution_witness = witness_guard
            .as_ref()
            .ok_or_else(|| WitnessSyncError::MalformedWitnessTrie("missing witness".to_string()))?;
        // 1. Validate single-block witness metadata (`first_block_number`), header count,
        //    ancestor window, and absence of duplicate header heights BEFORE `from_witness`
        //    inserts into a `BTreeMap` (P2-R5-04).
        if execution_witness.first_block_number != block.header.number {
            return Err(WitnessSyncError::InvalidWitnessHeaderRange {
                block_number: block.header.number,
                reason: format!(
                    "witness first_block_number ({}) does not match submitted block #{}",
                    execution_witness.first_block_number, block.header.number
                ),
            });
        }
        if execution_witness.block_headers_bytes.len() > BLOCKHASH_WINDOW {
            return Err(WitnessSyncError::InvalidWitnessHeaderRange {
                block_number: block.header.number,
                reason: format!(
                    "supplied {} headers, exceeding single-block BLOCKHASH window ({BLOCKHASH_WINDOW})",
                    execution_witness.block_headers_bytes.len()
                ),
            });
        }
        let min_ancestor = block.header.number.saturating_sub(BLOCKHASH_WINDOW as u64);
        let mut seen_heights =
            std::collections::HashSet::with_capacity(execution_witness.block_headers_bytes.len());
        for raw_hdr in &execution_witness.block_headers_bytes {
            let hdr = BlockHeader::decode(raw_hdr).map_err(|e| {
                WitnessSyncError::InvalidWitnessHeaderRange {
                    block_number: block.header.number,
                    reason: format!("invalid RLP witness header: {e}"),
                }
            })?;
            if hdr.number >= block.header.number || hdr.number < min_ancestor {
                return Err(WitnessSyncError::InvalidWitnessHeaderRange {
                    block_number: block.header.number,
                    reason: format!(
                        "witness header #{} outside allowed ancestor window [{min_ancestor}..{})",
                        hdr.number, block.header.number
                    ),
                });
            }
            if !seen_heights.insert(hdr.number) {
                return Err(WitnessSyncError::InvalidWitnessHeaderRange {
                    block_number: block.header.number,
                    reason: format!(
                        "duplicate witness header supplied for height #{}",
                        hdr.number
                    ),
                });
            }
        }

        // 2. Validate structural secured-MPT invariants AND bounded byte size strictly read-only
        //    BEFORE any copy-on-write `Arc::make_mut` cache clearing (P1-R3-04, P1-R4-04).
        let mut pre_trie_bytes = 0usize;
        if let Some(root) = execution_witness.state_trie_root.as_ref() {
            let remaining = max_total_memory_bytes.saturating_sub(pre_trie_bytes);
            let Some(bytes) = Trie::validate_embedded_secured_node(root, 64, remaining)
                .map_err(|e| WitnessSyncError::MalformedWitnessTrie(e.to_string()))?
            else {
                return Err(WitnessSyncError::MemoryBudgetExceeded {
                    required_bytes: max_total_memory_bytes.saturating_add(1),
                    max_bytes: max_total_memory_bytes,
                });
            };
            pre_trie_bytes = pre_trie_bytes.saturating_add(bytes);
        }
        for storage_root in execution_witness.storage_trie_roots.values() {
            let remaining = max_total_memory_bytes.saturating_sub(pre_trie_bytes);
            let Some(bytes) = Trie::validate_embedded_secured_node(storage_root, 64, remaining)
                .map_err(|e| WitnessSyncError::MalformedWitnessTrie(e.to_string()))?
            else {
                return Err(WitnessSyncError::MemoryBudgetExceeded {
                    required_bytes: max_total_memory_bytes.saturating_add(1),
                    max_bytes: max_total_memory_bytes,
                });
            };
            pre_trie_bytes = pre_trie_bytes.saturating_add(bytes);
        }
    }

    // 3. All embedded tries are now structurally validated with depth <= 64 and bounded size.
    //    Strip any caller-populated embedded trie hash caches so pre-state and storage roots are
    //    genuinely recomputed from node contents.
    if let Some(execution_witness) = witness_guard.as_mut() {
        if let Some(root) = execution_witness.state_trie_root.as_mut() {
            root.clear_cached_hashes_recursive();
        }
        for storage_root in execution_witness.storage_trie_roots.values_mut() {
            storage_root.clear_cached_hashes_recursive();
        }
        execution_witness.chain_config = expected_chain_config;
    }

    let execution_witness = witness_guard
        .take()
        .ok_or_else(|| WitnessSyncError::MalformedWitnessTrie("missing witness".to_string()))?;
    let guest_state = GuestProgramState::from_witness(execution_witness, crypto.as_ref())?;

    // 4. Verify every decoded witness header lies strictly within the single-block ancestor window
    //    `[block.number - 256 ..= block.number - 1]` so oversized non-ancestor headers cannot be
    //    smuggled into retained memory.
    let min_ancestor = block.header.number.saturating_sub(BLOCKHASH_WINDOW as u64);
    for &hdr_num in guest_state.block_headers.keys() {
        if hdr_num >= block.header.number || hdr_num < min_ancestor {
            return Err(WitnessSyncError::InvalidWitnessHeaderRange {
                block_number: block.header.number,
                reason: format!(
                    "witness header #{hdr_num} outside allowed ancestor window [{min_ancestor}..{})",
                    block.header.number
                ),
            });
        }
    }

    let mut wrapped_db = GuestProgramStateWrapper::new(guest_state, crypto.clone());

    wrapped_db.initialize_block_header_hashes(std::slice::from_ref(block))?;
    if let Some(invalid_num) = wrapped_db.get_first_invalid_block_hash()? {
        return Err(WitnessSyncError::InvalidWitnessBlockHash(invalid_num));
    }

    let parent_header = wrapped_db.get_block_parent_header(block.header.number)?;
    let parent_hash = parent_header.compute_block_hash(crypto.as_ref());
    if parent_hash != block.header.parent_hash {
        return Err(WitnessSyncError::ParentHeaderHashMismatch {
            block_number: block.header.number,
            block_parent: block.header.parent_hash,
            witness_parent: parent_hash,
        });
    }

    let initial_state_root = wrapped_db.state_trie_root()?;
    if initial_state_root != parent_header.state_root {
        return Err(WitnessSyncError::PreStateRootMismatch {
            block_number: block.header.number,
            expected: parent_header.state_root,
            computed: initial_state_root,
        });
    }

    // 5. Authenticate EVERY witness-supplied storage trie against the verified pre-state MPT
    //    BEFORE LEVM execution so extraneous or mismatched storage tries (e.g. for nonexistent or
    //    newly-created accounts) can never influence post-state root computation (P1-R4-01).
    {
        let mut state = wrapped_db.write_lock()?;
        let storage_roots: Vec<(H256, H256)> = state
            .storage_tries
            .iter()
            .map(|(&hashed_address, storage_trie)| {
                (hashed_address, storage_trie.hash_no_commit(crypto.as_ref()))
            })
            .collect();
        for (hashed_address, supplied_root) in storage_roots {
            let encoded_account = state
                .state_trie
                .get(hashed_address.as_bytes())
                .map_err(|e| WitnessSyncError::UnauthenticatedStorageTrie {
                    hashed_address,
                    reason: format!("state trie lookup failed: {e}"),
                })?;
            let Some(encoded_account) = encoded_account else {
                return Err(WitnessSyncError::UnauthenticatedStorageTrie {
                    hashed_address,
                    reason: "account does not exist in authenticated pre-state trie".to_string(),
                });
            };
            let account_state = AccountState::decode(&encoded_account).map_err(|e| {
                WitnessSyncError::UnauthenticatedStorageTrie {
                    hashed_address,
                    reason: format!("invalid RLP AccountState in pre-state trie: {e}"),
                }
            })?;
            if account_state.storage_root == *EMPTY_TRIE_HASH {
                return Err(WitnessSyncError::UnauthenticatedStorageTrie {
                    hashed_address,
                    reason: "account has EMPTY_TRIE_HASH storage root in pre-state".to_string(),
                });
            }
            if supplied_root != account_state.storage_root {
                return Err(WitnessSyncError::UnauthenticatedStorageTrie {
                    hashed_address,
                    reason: format!(
                        "storage root mismatch: expected {:#x}, supplied {supplied_root:#x}",
                        account_state.storage_root
                    ),
                });
            }
            state.verified_storage_roots.insert(hashed_address, true);
        }
    }

    validate_block_body(&block.header, &block.body, crypto.as_ref())
        .map_err(|e| WitnessSyncError::BlockBodyValidation(e.to_string()))?;

    validate_block_pre_execution(
        block,
        &parent_header,
        &expected_chain_config,
        ELASTICITY_MULTIPLIER,
    )
    .map_err(|e| WitnessSyncError::PreExecutionValidation(e.to_string()))?;

    if crate::validate_l1_transaction_types_for_block(block).is_err() {
        let tx_type = block
            .body
            .transactions
            .iter()
            .find(|tx| tx.tx_type().is_l2_only())
            .map_or(0, |tx| tx.tx_type() as u8);
        return Err(WitnessSyncError::UnsupportedTransactionType(tx_type));
    }

    // Use the shared L1 VM constructor (attaches `StatelessExecutor` for LStar `EXECUTE` 0x0101).
    let mut vm = crate::new_l1_evm_with_crypto(wrapped_db.clone(), crypto.clone());
    let (exec_res, bal) = vm.execute_block(block)?;
    let account_updates = vm.get_state_transitions()?;

    wrapped_db.apply_account_updates(&account_updates)?;

    validate_gas_used(exec_res.block_gas_used, &block.header)
        .map_err(|e| WitnessSyncError::GasValidation(e.to_string()))?;
    validate_receipts_root_and_logs_bloom(&block.header, &exec_res.receipts, crypto.as_ref())
        .map_err(|e| WitnessSyncError::ReceiptsValidation(e.to_string()))?;
    validate_requests_hash(&block.header, &expected_chain_config, &exec_res.requests)
        .map_err(|e| WitnessSyncError::RequestsValidation(e.to_string()))?;
    validate_burned_fees(&block.header, &expected_chain_config, exec_res.burned_fees)
        .map_err(|e| WitnessSyncError::BurnedFeesValidation(e.to_string()))?;

    if let Some(bal) = &bal {
        validate_block_access_list_hash(
            &block.header,
            &expected_chain_config,
            bal,
            block.body.transactions.len(),
            crypto.as_ref(),
        )
        .map_err(|e| WitnessSyncError::BlockAccessListValidation(e.to_string()))?;
    }

    let post_state_root = wrapped_db.state_trie_root()?;
    if post_state_root != block.header.state_root {
        return Err(WitnessSyncError::PostStateRootMismatch {
            block_number: block.header.number,
            expected: block.header.state_root,
            computed: post_state_root,
        });
    }

    // Materialize JUMPDEST bitmaps eagerly on all retained witness bytecodes BEFORE publication so
    // concurrent `eth_call` RPCs never initialize shared lazy `OnceLock` caches at read time (P2-R3-03).
    // Also release any empty-after-deletion BTreeMap root nodes so `len == 0` genuinely retains 0
    // heap bytes (P1-R5-02).
    let (ancestor_block_hashes, head_witness_bytes) = {
        let mut state = wrapped_db.write_lock()?;
        for code in state.codes_hashed.values() {
            let _ = code.jumpdests();
        }
        if state.storage_tries.is_empty() {
            state.storage_tries = std::collections::BTreeMap::new();
        }
        if state.codes_hashed.is_empty() {
            state.codes_hashed = std::collections::BTreeMap::new();
        }
        if state.account_hashes_by_address.is_empty() {
            state.account_hashes_by_address = std::collections::BTreeMap::new();
        }
        if state.verified_storage_roots.is_empty() {
            state.verified_storage_roots = std::collections::BTreeMap::new();
        }
        let hashes: Vec<(BlockNumber, BlockHash)> = state
            .block_headers
            .iter()
            .map(|(&num, hdr)| (num, hdr.compute_block_hash(crypto.as_ref())))
            .collect();
        let bytes = estimate_guest_state_bytes_bounded(&state, max_total_memory_bytes)?;
        (hashes, bytes)
    };

    let compact_post_states = extract_compact_post_states(&account_updates, &wrapped_db);
    for item in &compact_post_states {
        for code in &item.codes {
            let _ = code.jumpdests();
        }
    }
    let compact_bytes: usize = alloc_size_bound(
        ARC_HEADER_BYTES.saturating_add(std::mem::size_of::<Vec<CompactAccountPostState>>()),
    )
    .saturating_add(vec_buffer_bytes::<CompactAccountPostState>(
        compact_post_states.capacity(),
    ))
    .saturating_add(
        compact_post_states
            .iter()
            .map(CompactAccountPostState::estimated_bytes)
            .sum::<usize>(),
    );
    let header_arc_bytes =
        alloc_size_bound(ARC_HEADER_BYTES.saturating_add(std::mem::size_of::<BlockHeader>()))
            .saturating_add(bytes_heap_bytes(&block.header.extra_data));
    let record_bytes = std::mem::size_of::<VerifiedBlockRecord>()
        .saturating_add(header_arc_bytes)
        .saturating_add(estimate_receipts_bytes(&exec_res.receipts))
        .saturating_add(compact_bytes);

    Ok(VerifiedStatelessBlock {
        header: Arc::new(block.header.clone()),
        block_hash,
        parent_number: parent_header.number,
        parent_hash,
        ancestor_block_hashes,
        receipts: Arc::new(exec_res.receipts),
        account_updates_count: account_updates.len(),
        compact_post_states: Arc::new(compact_post_states),
        post_state_db: wrapped_db,
        head_witness_bytes,
        record_bytes,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Blockchain;
    use crate::fork_choice::apply_fork_choice_with_deep_reorg;
    use crate::payload::{BuildPayloadArgs, create_payload};
    use bytes::Bytes;
    use ethrex_common::types::{
        DEFAULT_BUILDER_GAS_CEIL, EIP1559Transaction, Genesis, GenesisAccount,
        PrivilegedL2Transaction, Transaction, TxKind, TxType,
    };
    use ethrex_common::utils::keccak;
    use ethrex_rlp::encode::PayloadRLPEncode;
    use ethrex_storage::EngineType;
    use secp256k1::SecretKey;
    use std::collections::BTreeMap;

    async fn setup_producer_chain() -> (Store, Arc<Blockchain>, SecretKey, Address, Address, Genesis)
    {
        let sk = SecretKey::from_slice(&[0x22; 32]).expect("secret key");
        let pk = sk.public_key(secp256k1::SECP256K1);
        let pub_bytes = pk.serialize_uncompressed();
        let sender = Address::from_slice(&keccak(&pub_bytes[1..]).0[12..]);

        // Tiny counter contract: SLOAD(1), PUSH1 1, ADD, PUSH1 1, SSTORE, STOP
        let contract_addr = Address::repeat_byte(0x42);
        let code =
            Bytes::from_static(&[0x60, 0x01, 0x54, 0x60, 0x01, 0x01, 0x60, 0x01, 0x55, 0x00]);

        let mut alloc = BTreeMap::new();
        alloc.insert(
            sender,
            GenesisAccount {
                code: Bytes::new(),
                storage: BTreeMap::new(),
                balance: U256::from(10u128.pow(20)),
                nonce: 0,
            },
        );
        alloc.insert(
            contract_addr,
            GenesisAccount {
                code,
                storage: BTreeMap::new(),
                balance: U256::zero(),
                nonce: 1,
            },
        );
        let genesis = Genesis {
            config: ChainConfig {
                chain_id: 1,
                homestead_block: Some(0),
                eip150_block: Some(0),
                eip155_block: Some(0),
                eip158_block: Some(0),
                byzantium_block: Some(0),
                constantinople_block: Some(0),
                petersburg_block: Some(0),
                istanbul_block: Some(0),
                berlin_block: Some(0),
                london_block: Some(0),
                merge_netsplit_block: Some(0),
                shanghai_time: Some(0),
                cancun_time: Some(0),
                terminal_total_difficulty: Some(U256::zero()),
                terminal_total_difficulty_passed: true,
                ..Default::default()
            },
            alloc,
            gas_limit: DEFAULT_BUILDER_GAS_CEIL,
            timestamp: 1_700_000_000,
            ..Default::default()
        };

        let mut store = Store::new("", EngineType::InMemory).expect("in-memory store");
        store
            .add_initial_state(genesis.clone())
            .await
            .expect("genesis");
        let bc = Arc::new(Blockchain::default_with_store(store.clone()));
        (store, bc, sk, sender, contract_addr, genesis)
    }

    fn sign_tx(sk: &SecretKey, nonce: u64, to: Address, value: u128) -> Transaction {
        let mut tx = EIP1559Transaction {
            chain_id: 1,
            nonce,
            max_priority_fee_per_gas: U256::from(1_000_000_000_u64),
            max_fee_per_gas: U256::from(20_000_000_000_u64),
            gas_limit: 100_000,
            to: TxKind::Call(to),
            value: U256::from(value),
            ..Default::default()
        };
        let mut payload = vec![TxType::EIP1559 as u8];
        tx.encode_payload(&mut payload);
        let msg = secp256k1::Message::from_digest(keccak(&payload).0);
        let (rec_id, sig) = secp256k1::SECP256K1
            .sign_ecdsa_recoverable(&msg, sk)
            .serialize_compact();
        tx.signature_r = U256::from_big_endian(&sig[..32]);
        tx.signature_s = U256::from_big_endian(&sig[32..]);
        tx.signature_y_parity = U256::from(i32::from(rec_id));
        Transaction::EIP1559Transaction(tx)
    }

    async fn produce_block_with_witness(
        store: &Store,
        bc: &Blockchain,
        parent: &BlockHeader,
        timestamp: u64,
        fee_recipient: Address,
        txs: Vec<Transaction>,
        make_canonical: bool,
    ) -> (Block, ExecutionWitness) {
        let args = BuildPayloadArgs {
            parent: parent.hash(),
            timestamp,
            fee_recipient,
            random: H256::zero(),
            withdrawals: Some(Vec::new()),
            beacon_root: Some(H256::zero()),
            slot_number: None,
            version: 3,
            elasticity_multiplier: ELASTICITY_MULTIPLIER,
            gas_ceil: DEFAULT_BUILDER_GAS_CEIL,
        };
        let template = create_payload(&args, store, Bytes::new()).expect("create payload");
        let block = bc
            .build_payload_with_transactions(template, txs)
            .expect("build payload")
            .payload;
        bc.add_block(block.clone()).expect("add block");
        if make_canonical {
            apply_fork_choice_with_deep_reorg(bc, block.hash(), H256::zero(), H256::zero())
                .await
                .expect("fcu");
        }
        let witness = bc
            .generate_witness_for_blocks(std::slice::from_ref(&block))
            .await
            .expect("generate witness");
        (block, witness)
    }

    #[tokio::test]
    async fn stateless_multi_block_verification_forged_rejection_reorg_and_atomic_handoff() {
        let (producer_store, producer_bc, sk, _sender, contract, genesis) =
            setup_producer_chain().await;
        let crypto = ethrex_crypto::native_crypto_arc();
        let recipient = Address::repeat_byte(0x77);

        let g0 = producer_store.get_block_header(0).unwrap().unwrap();
        let (b1, w1) = produce_block_with_witness(
            &producer_store,
            &producer_bc,
            &g0,
            g0.timestamp + 12,
            Address::repeat_byte(0x01),
            vec![sign_tx(&sk, 0, contract, 0)],
            true,
        )
        .await;
        let (b2, w2) = produce_block_with_witness(
            &producer_store,
            &producer_bc,
            &b1.header,
            b1.header.timestamp + 12,
            Address::repeat_byte(0x01),
            vec![sign_tx(&sk, 1, recipient, 123_456)],
            true,
        )
        .await;
        let (b3, w3) = produce_block_with_witness(
            &producer_store,
            &producer_bc,
            &b2.header,
            b2.header.timestamp + 12,
            Address::repeat_byte(0x01),
            vec![sign_tx(&sk, 2, contract, 0)],
            true,
        )
        .await;

        let mut follower_store = Store::new("", EngineType::InMemory).expect("follower store");
        follower_store
            .add_initial_state(genesis.clone())
            .await
            .expect("follower genesis");
        let follower_bc = Arc::new(Blockchain::default_with_store(follower_store.clone()));
        let coordinator = Arc::new(
            WitnessSyncCoordinator::new(genesis.config, WitnessSyncConfig::default())
                .with_trusted_anchor(0, g0.hash()),
        );
        follower_bc
            .enable_witness_sync(Arc::clone(&coordinator))
            .expect("enable witness sync");
        assert!(coordinator.is_stateless_live());

        // 1. Forged witness / tampered state_root MUST be rejected fail-closed!
        //    Note: cloning `b1` after `b1.hash()` populated `OnceCell` and mutating `state_root`
        //    ALSO tests stale cached header-hash detection (P1-R2-05)!
        let mut stale_cached_b1 = b1.clone();
        let _ = stale_cached_b1.hash();
        stale_cached_b1.header.state_root = H256::repeat_byte(0xee);
        let stale_err = coordinator
            .validate_and_apply_witness_block(&stale_cached_b1, w1.clone(), crypto.clone())
            .expect_err("stale cached header hash must be rejected");
        assert!(matches!(
            stale_err,
            WitnessSyncError::InconsistentCachedHeaderHash { .. }
        ));

        // Freshly-encoded tampered block (consistent cache) fails post-state root check!
        let mut forged_b1 = Block::decode(&b1.encode_to_vec()).unwrap();
        forged_b1.header.state_root = H256::repeat_byte(0xee);
        let err = coordinator
            .validate_and_apply_witness_block(&forged_b1, w1.clone(), crypto.clone())
            .expect_err("forged state_root must be rejected");
        assert!(matches!(
            err,
            WitnessSyncError::PostStateRootMismatch { .. }
        ));
        assert!(coordinator.head_snapshot().is_none());

        // 2. Wrong chain_id AND same chain_id with divergent fork schedule MUST be rejected (P1-R2-04)!
        let mut wrong_chain_w1 = w1.clone();
        wrong_chain_w1.chain_config.chain_id = 999_999;
        let err = coordinator
            .validate_and_apply_witness_block(&b1, wrong_chain_w1, crypto.clone())
            .expect_err("wrong chain_id must be rejected");
        assert!(matches!(err, WitnessSyncError::ChainIdMismatch { .. }));

        let mut divergent_fork_w1 = w1.clone();
        divergent_fork_w1.chain_config.cancun_time = Some(9_999_999_999);
        let err = coordinator
            .validate_and_apply_witness_block(&b1, divergent_fork_w1, crypto.clone())
            .expect_err("same chain_id with divergent fork schedule must be rejected");
        assert!(matches!(err, WitnessSyncError::ChainConfigMismatch));

        // 3. Trusted anchor check: b2 cannot be accepted as first block when anchor is genesis #0!
        let anchor_err = coordinator
            .validate_and_apply_witness_block(&b2, w2.clone(), crypto.clone())
            .expect_err("block #2 must be rejected against genesis #0 anchor");
        assert!(matches!(
            anchor_err,
            WitnessSyncError::TrustedAnchorMismatch { .. }
        ));

        // 4. L2-only transaction type in an L1 witness block MUST be rejected (P1-04 parity)!
        let mut l2_tx_block = Block::decode(&b1.encode_to_vec()).unwrap();
        l2_tx_block
            .body
            .transactions
            .push(Transaction::PrivilegedL2Transaction(
                PrivilegedL2Transaction::default(),
            ));
        l2_tx_block.header.transactions_root = ethrex_common::types::compute_transactions_root(
            &l2_tx_block.body.transactions,
            crypto.as_ref(),
        );
        let l2_err = coordinator
            .validate_and_apply_witness_block(&l2_tx_block, w1.clone(), crypto.clone())
            .expect_err("L2-only transaction type must be rejected on L1 witness sync");
        assert!(matches!(
            l2_err,
            WitnessSyncError::UnsupportedTransactionType(_)
        ));

        // 5. Validate blocks 1 -> 2 -> 3 statelessly and verify cross-block overlay reads & budget!
        let out1 = coordinator
            .validate_and_apply_witness_block(&b1, w1, crypto.clone())
            .expect("validate b1");
        assert_eq!(out1.block_number, 1);
        assert_eq!(out1.state_root, b1.header.state_root);
        assert_eq!(out1.reorg_depth, 0);
        assert!(
            coordinator.estimated_memory_bytes() <= coordinator.config().max_total_memory_bytes
        );

        let out2 = coordinator
            .validate_and_apply_witness_block(&b2, w2.clone(), crypto.clone())
            .expect("validate b2");
        assert_eq!(out2.block_number, 2);
        assert!(
            coordinator.estimated_memory_bytes() <= coordinator.config().max_total_memory_bytes
        );

        let snap2 = coordinator.head_snapshot().expect("snap2");
        let db2 = snap2.vm_db();
        assert_eq!(
            db2.get_storage_slot(contract, H256::from_low_u64_be(1))
                .expect("proven slot 1"),
            Some(U256::from(1u64))
        );
        let rec_acc = db2
            .get_account_state(recipient)
            .expect("proven recipient")
            .expect("recipient exists");
        assert_eq!(rec_acc.balance, U256::from(123_456u64));
        let contract_acc = db2
            .get_account_state(contract)
            .expect("proven contract")
            .expect("contract exists");
        let contract_code = db2.get_account_code(contract_acc.code_hash).unwrap();
        assert!(!contract_code.is_empty());
        // JUMPDEST bitmap must already be materialized before RPC execution (P2-R3-03)!
        assert!(
            contract_code.has_computed_jumpdests(),
            "retained witness bytecodes must eagerly materialize JUMPDEST bitmaps before publication"
        );

        // Sustained distinct-address RPC reads MUST NOT grow internal witness caches (P1-R2-07)!
        let cache_len_before = snap2
            .head_state_db
            .read_lock()
            .unwrap()
            .account_hashes_by_address
            .len();
        let mem_before = coordinator.estimated_memory_bytes();
        for i in 0u64..256 {
            let probe = Address::from_low_u64_be(0xdead_0000 + i);
            let _ = db2.get_account_state(probe);
            let _ = db2.get_storage_slot(probe, H256::from_low_u64_be(i));
        }
        assert_eq!(
            snap2
                .head_state_db
                .read_lock()
                .unwrap()
                .account_hashes_by_address
                .len(),
            cache_len_before,
            "RPC reads must never grow account_hashes_by_address"
        );
        assert_eq!(coordinator.estimated_memory_bytes(), mem_before);

        let out3 = coordinator
            .validate_and_apply_witness_block(&b3, w3.clone(), crypto.clone())
            .expect("validate b3");
        assert_eq!(out3.block_number, 3);

        // Idempotent duplicate submission of already-accepted b2 MUST NOT rewind head b3 (P2-R2-02)!
        let dup2 = coordinator
            .validate_and_apply_witness_block(&b2, w2, crypto.clone())
            .expect("duplicate b2 is idempotent");
        assert_eq!(dup2.block_number, 2);
        assert_eq!(dup2.reorg_depth, 0);
        assert_eq!(
            coordinator.head_block_number(),
            Some(3),
            "duplicate b2 must not rewind head #3"
        );

        let snap3 = coordinator.head_snapshot().expect("snap3");
        assert_eq!(
            snap3
                .vm_db()
                .get_storage_slot(contract, H256::from_low_u64_be(1))
                .expect("proven slot 1 at b3"),
            Some(U256::from(2u64))
        );

        // 6. Premature handoff while follower_store is still at genesis (0 < 3) MUST fail closed!
        let premature = coordinator
            .complete_handoff_to_local_store(&follower_store)
            .await
            .expect_err("premature handoff must fail");
        assert!(matches!(
            premature,
            WitnessSyncError::LocalStoreBehindWitnessHead {
                local_number: 0,
                witness_number: 3
            }
        ));
        assert!(coordinator.is_stateless_live());

        // 7. Reorg test: competing block 3b built on b2.
        let (b3b, w3b) = produce_block_with_witness(
            &producer_store,
            &producer_bc,
            &b2.header,
            b2.header.timestamp + 15,
            Address::repeat_byte(0x02),
            vec![sign_tx(&sk, 2, recipient, 500)],
            false,
        )
        .await;
        let out3b = coordinator
            .validate_and_apply_witness_block(&b3b, w3b, crypto.clone())
            .expect("reorg to b3b");
        assert_eq!(out3b.block_number, 3);
        assert_eq!(out3b.block_hash, b3b.hash());
        assert_eq!(out3b.reorg_depth, 1);
        assert!(
            coordinator.estimated_memory_bytes() <= coordinator.config().max_total_memory_bytes
        );
        let snap3b = coordinator.head_snapshot().expect("snap3b");
        let db3b = snap3b.vm_db();
        assert_eq!(
            db3b.get_storage_slot(contract, H256::from_low_u64_be(1))
                .expect("slot 1 rolled back to 1 on branch B"),
            Some(U256::from(1u64))
        );
        assert_eq!(db3b.get_block_hash(0).expect("genesis hash"), g0.hash());
        assert_eq!(db3b.get_block_hash(1).expect("b1 hash"), b1.hash());
        assert_eq!(db3b.get_block_hash(2).expect("b2 hash"), b2.hash());

        // Delayed resubmission of displaced block `b3` MUST fail closed with
        // `BlockPreviouslyDisplaced` and NEVER rewind `b3b` (P2-R3-02)!
        let displaced_err = coordinator
            .validate_and_apply_witness_block(&b3, w3, crypto.clone())
            .expect_err("delayed resubmission of displaced b3 must not rewind b3b");
        assert!(matches!(
            displaced_err,
            WitnessSyncError::BlockPreviouslyDisplaced {
                block_number: 3,
                ..
            }
        ));
        assert_eq!(
            coordinator.head_snapshot().unwrap().block_hash(),
            b3b.hash()
        );

        // 8. Divergent handoff against `producer_store` (canonical on b3, NOT b3b) MUST fail closed!
        let mismatch = coordinator
            .complete_handoff_to_local_store(&producer_store)
            .await
            .expect_err("divergent local store must fail handoff");
        assert!(matches!(
            mismatch,
            WitnessSyncError::HandoffStateMismatch(ref d) if d.block_number == 3
        ));

        // 9. Deferred handoff lifecycle: notify readiness while follower_store is still at #0 ->
        //    arms `handoff_pending`. As follower_store catches up through b1 -> b2 -> b3b via
        //    `apply_fork_choice_with_deep_reorg`, the FCU hook automatically completes handoff!
        follower_bc.notify_witness_handoff_ready();
        assert!(coordinator.is_stateless_live());
        assert!(coordinator.is_handoff_pending());

        for blk in [&b1, &b2] {
            follower_bc.add_block(blk.clone()).expect("follower add");
            apply_fork_choice_with_deep_reorg(&follower_bc, blk.hash(), H256::zero(), H256::zero())
                .await
                .expect("follower fcu");
            assert!(coordinator.is_stateless_live());
            assert!(coordinator.is_handoff_pending());
        }

        follower_bc
            .add_block(b3b.clone())
            .expect("follower add b3b");
        apply_fork_choice_with_deep_reorg(&follower_bc, b3b.hash(), H256::zero(), H256::zero())
            .await
            .expect("follower fcu b3b");
        assert!(!coordinator.is_stateless_live());
        assert!(!coordinator.is_handoff_pending());
        assert!(follower_bc.active_witness_sync().is_none());
        assert_eq!(
            coordinator.phase(),
            WitnessSyncPhase::HandedOff {
                handoff_block_number: 3,
                handoff_block_hash: b3b.hash(),
                handoff_state_root: b3b.header.state_root,
            }
        );

        // Once HandedOff, calling `arm_handoff_pending` / `notify_witness_handoff_ready` MUST NOT
        // resurrect `handoff_pending = true` (P1-R2-01)!
        assert!(!coordinator.arm_handoff_pending());
        assert!(!coordinator.is_handoff_pending());

        // Post-handoff execution on local storage continues cleanly for blocks 4..=6!
        let mut cur_hdr = b3b.header.clone();
        for i in 0..3u64 {
            let (next_blk, _) = produce_block_with_witness(
                &follower_store,
                &follower_bc,
                &cur_hdr,
                cur_hdr.timestamp + 12,
                Address::repeat_byte(0x02),
                vec![sign_tx(&sk, 3 + i, contract, 0)],
                true,
            )
            .await;
            cur_hdr = next_blk.header;
        }
        assert_eq!(follower_store.get_latest_block_number().unwrap(), 6);
        let final_slot = follower_store
            .pinned_storage_at(cur_hdr.state_root, contract, H256::from_low_u64_be(1))
            .unwrap()
            .unwrap();
        assert_eq!(final_slot, Some(U256::from(4u64)));
    }

    #[tokio::test]
    async fn default_blockchain_has_zero_witness_sync_overhead_when_disabled() {
        let (_store, bc, _sk, _sender, _contract, _genesis) = setup_producer_chain().await;
        assert!(bc.witness_sync().is_none());
        assert!(bc.active_witness_sync().is_none());
    }

    #[tokio::test]
    async fn bounded_overlay_eviction_strict_memory_budget_and_oversized_rejection() {
        let (producer_store, producer_bc, sk, _sender, contract, genesis) =
            setup_producer_chain().await;
        let crypto = ethrex_crypto::native_crypto_arc();
        let recipient_a = Address::repeat_byte(0x71);
        let recipient_b = Address::repeat_byte(0x72);
        let g0 = producer_store.get_block_header(0).unwrap().unwrap();

        let (b1, w1) = produce_block_with_witness(
            &producer_store,
            &producer_bc,
            &g0,
            g0.timestamp + 12,
            Address::repeat_byte(0x01),
            vec![sign_tx(&sk, 0, contract, 0)],
            true,
        )
        .await;
        let (b2, w2) = produce_block_with_witness(
            &producer_store,
            &producer_bc,
            &b1.header,
            b1.header.timestamp + 12,
            Address::repeat_byte(0x02),
            vec![sign_tx(&sk, 1, recipient_a, 1000)],
            true,
        )
        .await;
        let (b3, w3) = produce_block_with_witness(
            &producer_store,
            &producer_bc,
            &b2.header,
            b2.header.timestamp + 12,
            Address::repeat_byte(0x03),
            vec![sign_tx(&sk, 2, recipient_b, 2000)],
            true,
        )
        .await;

        // 1. Oversized input rejection (P1-R2-06): tiny 4 KiB budget MUST reject block #1 before
        //    publishing rather than exceeding `max_total_memory_bytes`!
        let tiny_budget = WitnessSyncConfig {
            max_total_memory_bytes: 4096,
            ..WitnessSyncConfig::default()
        };
        let tiny_coord = WitnessSyncCoordinator::new(genesis.config, tiny_budget);
        let budget_err = tiny_coord
            .validate_and_apply_witness_block(&b1, w1.clone(), crypto.clone())
            .expect_err("oversized block must fail closed with MemoryBudgetExceeded");
        assert!(matches!(
            budget_err,
            WitnessSyncError::MemoryBudgetExceeded { .. }
        ));
        assert!(tiny_coord.head_snapshot().is_none());

        // 2. Tight but viable cap: every accepted block MUST satisfy
        //    `estimated_memory_bytes() <= max_total_memory_bytes` and evicted accounts fail closed!
        let tight_cfg = WitnessSyncConfig {
            max_retained_blocks: 2,
            max_overlay_accounts: 2,
            max_overlay_storage_slots: 1,
            max_overlay_code_bytes: 16,
            max_total_memory_bytes: 256 * 1024,
        };
        let coordinator = WitnessSyncCoordinator::new(genesis.config, tight_cfg);
        for (blk, wit) in [(&b1, w1), (&b2, w2), (&b3, w3)] {
            coordinator
                .validate_and_apply_witness_block(blk, wit, crypto.clone())
                .expect("validate block under tight budget");
            assert!(
                coordinator.estimated_memory_bytes() <= tight_cfg.max_total_memory_bytes,
                "coordinator estimated bytes {} exceeded budget {}",
                coordinator.estimated_memory_bytes(),
                tight_cfg.max_total_memory_bytes
            );
        }

        let snap3 = coordinator.head_snapshot().expect("snap3");
        let db3 = snap3.vm_db();
        assert_eq!(
            db3.get_account_state(recipient_b)
                .expect("proven recipient_b")
                .expect("recipient_b exists")
                .balance,
            U256::from(2000u64)
        );
        assert!(
            db3.get_storage_slot(contract, H256::from_low_u64_be(1))
                .is_err(),
            "evicted contract storage must fail closed rather than fabricate zero"
        );

        // Generation-tagged eviction unit check (P2-03).
        let mut overlay = VerifiedOverlayState::default();
        let cfg_gen = WitnessSyncConfig {
            max_overlay_accounts: 2,
            ..WitnessSyncConfig::default()
        };
        let a = Address::repeat_byte(0xa1);
        let b = Address::repeat_byte(0xb2);
        let c = Address::repeat_byte(0xc3);
        let mk_deleted = |address| CompactAccountPostState {
            address,
            transition: CompactAccountTransition::Deleted,
            codes: Vec::new(),
        };
        overlay.apply_compact_block(&[mk_deleted(a), mk_deleted(b)], &cfg_gen);
        overlay.apply_compact_block(&[mk_deleted(a)], &cfg_gen);
        overlay.apply_compact_block(&[mk_deleted(c)], &cfg_gen);
        assert!(overlay.accounts.contains_key(&a), "refreshed A must stay");
        assert!(overlay.accounts.contains_key(&c), "new C must stay");
        assert!(
            !overlay.accounts.contains_key(&b),
            "stale B must be evicted"
        );
    }

    #[tokio::test]
    async fn deleted_account_does_not_expose_stale_pre_deletion_storage() {
        // Pre-Cancun chain (Shanghai) so SELFDESTRUCT genuinely removes the account and its storage
        // in the same block after reading storage (P1-R2-08 regression test!).
        let sk = SecretKey::from_slice(&[0x33; 32]).expect("secret key");
        let pk = sk.public_key(secp256k1::SECP256K1);
        let sender = Address::from_slice(&keccak(&pk.serialize_uncompressed()[1..]).0[12..]);
        let contract = Address::repeat_byte(0x55);
        // Bytecode: SLOAD(1), POP, CALLER, SELFDESTRUCT (0x60 0x01 0x54 0x50 0x33 0xff)
        let code = Bytes::from_static(&[0x60, 0x01, 0x54, 0x50, 0x33, 0xff]);
        let mut storage = BTreeMap::new();
        storage.insert(U256::from(1u64), U256::from(0xbeefu64));

        let mut alloc = BTreeMap::new();
        alloc.insert(
            sender,
            GenesisAccount {
                code: Bytes::new(),
                storage: BTreeMap::new(),
                balance: U256::from(10u128.pow(20)),
                nonce: 0,
            },
        );
        alloc.insert(
            contract,
            GenesisAccount {
                code,
                storage,
                balance: U256::from(1000u64),
                nonce: 1,
            },
        );
        let genesis = Genesis {
            config: ChainConfig {
                chain_id: 1,
                homestead_block: Some(0),
                eip150_block: Some(0),
                eip155_block: Some(0),
                eip158_block: Some(0),
                byzantium_block: Some(0),
                constantinople_block: Some(0),
                petersburg_block: Some(0),
                istanbul_block: Some(0),
                berlin_block: Some(0),
                london_block: Some(0),
                merge_netsplit_block: Some(0),
                shanghai_time: Some(0),
                cancun_time: None,
                terminal_total_difficulty: Some(U256::zero()),
                terminal_total_difficulty_passed: true,
                ..Default::default()
            },
            alloc,
            gas_limit: DEFAULT_BUILDER_GAS_CEIL,
            timestamp: 1_700_000_000,
            ..Default::default()
        };

        let mut store = Store::new("", EngineType::InMemory).expect("store");
        store
            .add_initial_state(genesis.clone())
            .await
            .expect("genesis");
        let bc = Arc::new(Blockchain::default_with_store(store.clone()));
        let g0 = store.get_block_header(0).unwrap().unwrap();
        let args = BuildPayloadArgs {
            parent: g0.hash(),
            timestamp: g0.timestamp + 12,
            fee_recipient: Address::repeat_byte(0x01),
            random: H256::zero(),
            withdrawals: Some(Vec::new()),
            beacon_root: None,
            slot_number: None,
            version: 2,
            elasticity_multiplier: ELASTICITY_MULTIPLIER,
            gas_ceil: DEFAULT_BUILDER_GAS_CEIL,
        };
        let template = create_payload(&args, &store, Bytes::new()).expect("template");
        let b1 = bc
            .build_payload_with_transactions(template, vec![sign_tx(&sk, 0, contract, 0)])
            .expect("build b1")
            .payload;
        bc.add_block(b1.clone()).expect("add b1");
        apply_fork_choice_with_deep_reorg(&bc, b1.hash(), H256::zero(), H256::zero())
            .await
            .expect("fcu b1");
        let w1 = bc
            .generate_witness_for_blocks(std::slice::from_ref(&b1))
            .await
            .expect("witness b1");

        let coordinator = WitnessSyncCoordinator::new(genesis.config, WitnessSyncConfig::default());
        coordinator
            .validate_and_apply_witness_block(&b1, w1, ethrex_crypto::native_crypto_arc())
            .expect("validate selfdestruct block");

        let db1 = coordinator.head_snapshot().expect("snap1").vm_db();
        assert_eq!(
            db1.get_account_state(contract)
                .expect("proven deleted account"),
            None
        );
        assert_eq!(
            db1.get_storage_slot(contract, H256::from_low_u64_be(1))
                .expect("deleted account storage must be proven absent (None), never 0xbeef"),
            None
        );
    }

    #[tokio::test]
    async fn handoff_succeeds_when_local_store_is_ahead_on_same_canonical_chain() {
        let (producer_store, producer_bc, sk, _sender, contract, genesis) =
            setup_producer_chain().await;
        let crypto = ethrex_crypto::native_crypto_arc();
        let g0 = producer_store.get_block_header(0).unwrap().unwrap();
        let (b1, w1) = produce_block_with_witness(
            &producer_store,
            &producer_bc,
            &g0,
            g0.timestamp + 12,
            Address::repeat_byte(0x01),
            vec![sign_tx(&sk, 0, contract, 0)],
            true,
        )
        .await;
        let (b2, _w2) = produce_block_with_witness(
            &producer_store,
            &producer_bc,
            &b1.header,
            b1.header.timestamp + 12,
            Address::repeat_byte(0x01),
            vec![sign_tx(&sk, 1, contract, 0)],
            true,
        )
        .await;

        let coordinator = WitnessSyncCoordinator::new(genesis.config, WitnessSyncConfig::default());
        coordinator
            .validate_and_apply_witness_block(&b1, w1, crypto)
            .expect("validate b1");

        // Async FCU-serialized handoff with local store at block 2 (> witness head 1).
        let phase = coordinator
            .complete_handoff_to_local_store(&producer_store)
            .await
            .expect("handoff with local ahead on same canonical chain");
        assert_eq!(
            phase,
            WitnessSyncPhase::HandedOff {
                handoff_block_number: 2,
                handoff_block_hash: b2.hash(),
                handoff_state_root: b2.header.state_root,
            }
        );
        assert!(!coordinator.is_stateless_live());
    }

    #[tokio::test]
    async fn malformed_embedded_trie_and_out_of_range_headers_are_rejected_fail_closed() {
        let (producer_store, producer_bc, sk, _sender, contract, genesis) =
            setup_producer_chain().await;
        let crypto = ethrex_crypto::native_crypto_arc();
        let g0 = producer_store.get_block_header(0).unwrap().unwrap();
        let (b1, w1) = produce_block_with_witness(
            &producer_store,
            &producer_bc,
            &g0,
            g0.timestamp + 12,
            Address::repeat_byte(0x01),
            vec![sign_tx(&sk, 0, contract, 0)],
            true,
        )
        .await;

        let coordinator = WitnessSyncCoordinator::new(genesis.config, WitnessSyncConfig::default());

        // 1. Malformed embedded state trie (leaf path missing terminator & wrong key length)
        //    MUST be rejected fail-closed BEFORE hashing or `Arc::make_mut` (P1-R3-04)!
        let mut malformed_trie_w = w1.clone();
        malformed_trie_w.state_trie_root =
            Some(ethrex_trie::Node::Leaf(ethrex_trie::node::LeafNode::new(
                ethrex_trie::Nibbles::from_hex(vec![1, 2, 3]), // missing terminator 16 & len != 64
                vec![0x80],
            )));
        let trie_err = coordinator
            .validate_and_apply_witness_block(&b1, malformed_trie_w, crypto.clone())
            .expect_err("malformed embedded leaf must be rejected");
        assert!(matches!(
            trie_err,
            WitnessSyncError::MalformedWitnessTrie(_)
        ));

        // 2. Malformed branch holding a value MUST be rejected fail-closed (P1-R3-04)!
        let mut bad_branch_w = w1.clone();
        bad_branch_w.state_trie_root = Some(ethrex_trie::Node::Branch(Box::new(
            ethrex_trie::node::BranchNode::new_with_value(
                std::array::from_fn(|_| ethrex_trie::NodeRef::default()),
                vec![0xaa],
            ),
        )));
        let branch_err = coordinator
            .validate_and_apply_witness_block(&b1, bad_branch_w, crypto.clone())
            .expect_err("branch holding a value must be rejected");
        assert!(matches!(
            branch_err,
            WitnessSyncError::MalformedWitnessTrie(_)
        ));

        // 3. Smuggling a non-ancestor future header into `block_headers_bytes` MUST be rejected
        //    by the single-block header window check (P1-R3-03)!
        let mut extra_hdr_w = w1;
        let mut bogus_hdr = g0.clone();
        bogus_hdr.number = 999;
        extra_hdr_w
            .block_headers_bytes
            .push(bogus_hdr.encode_to_vec());
        let hdr_err = coordinator
            .validate_and_apply_witness_block(&b1, extra_hdr_w, crypto)
            .expect_err("non-ancestor header must be rejected");
        assert!(matches!(
            hdr_err,
            WitnessSyncError::InvalidWitnessHeaderRange { .. }
        ));
    }

    #[tokio::test]
    async fn unauthenticated_storage_trie_on_contract_creation_is_rejected() {
        let (producer_store, producer_bc, sk, sender, _contract, genesis) =
            setup_producer_chain().await;
        let crypto = ethrex_crypto::native_crypto_arc();
        let g0 = producer_store.get_block_header(0).unwrap().unwrap();

        // Build a CREATE tx deploying a brand-new contract that writes slot 0 = 1 and returns empty
        // runtime code (`PUSH1 1 PUSH1 0 SSTORE PUSH1 0 PUSH1 0 RETURN` = 600160005560006000f3).
        let mut create_tx = EIP1559Transaction {
            chain_id: 1,
            nonce: 0,
            max_priority_fee_per_gas: U256::from(1_000_000_000_u64),
            max_fee_per_gas: U256::from(20_000_000_000_u64),
            gas_limit: 200_000,
            to: TxKind::Create,
            value: U256::zero(),
            data: Bytes::from_static(&[0x60, 0x01, 0x60, 0x00, 0x55, 0x60, 0x00, 0x60, 0x00, 0xf3]),
            ..Default::default()
        };
        let mut payload = vec![TxType::EIP1559 as u8];
        create_tx.encode_payload(&mut payload);
        let msg = secp256k1::Message::from_digest(keccak(&payload).0);
        let (rec_id, sig) = secp256k1::SECP256K1
            .sign_ecdsa_recoverable(&msg, &sk)
            .serialize_compact();
        create_tx.signature_r = U256::from_big_endian(&sig[..32]);
        create_tx.signature_s = U256::from_big_endian(&sig[32..]);
        create_tx.signature_y_parity = U256::from(i32::from(rec_id));
        let tx = Transaction::EIP1559Transaction(create_tx);

        // Compute deterministic CREATE address for `(sender, nonce=0)` = keccak(rlp([sender, 0]))[12..].
        let mut rlp_buf = Vec::new();
        ethrex_rlp::structs::Encoder::new(&mut rlp_buf)
            .encode_field(&sender)
            .encode_field(&0u64)
            .finish();
        let created_addr = Address::from_slice(&keccak(&rlp_buf).as_bytes()[12..]);
        let created_hashed_addr = keccak(created_addr.as_bytes());

        let (b1, w1) = produce_block_with_witness(
            &producer_store,
            &producer_bc,
            &g0,
            g0.timestamp + 12,
            Address::repeat_byte(0x01),
            vec![tx],
            true,
        )
        .await;

        let coordinator = WitnessSyncCoordinator::new(genesis.config, WitnessSyncConfig::default());

        // 1. Inject an extraneous valid-looking storage trie for the newly created (pre-state
        //    nonexistent) contract address -> MUST be rejected BEFORE LEVM execution (P1-R4-01)!
        let forged_slot_leaf = ethrex_trie::Nibbles::from_bytes(keccak([0x42u8; 32]).as_bytes());
        let extraneous_storage_node = ethrex_trie::Node::Leaf(ethrex_trie::node::LeafNode::new(
            forged_slot_leaf,
            U256::from(999u64).encode_to_vec(),
        ));
        let mut poisoned_create_w = w1.clone();
        poisoned_create_w
            .storage_trie_roots
            .insert(created_hashed_addr, extraneous_storage_node.clone());
        let create_err = coordinator
            .validate_and_apply_witness_block(&b1, poisoned_create_w, crypto.clone())
            .expect_err("extraneous storage trie for nonexistent pre-state account must fail");
        assert!(matches!(
            create_err,
            WitnessSyncError::UnauthenticatedStorageTrie { hashed_address, .. }
            if hashed_address == created_hashed_addr
        ));

        // 2. Inject an extraneous storage trie for an existing pre-state EOA (`EMPTY_TRIE_HASH`) ->
        //    MUST also be rejected fail-closed!
        let sender_hashed = keccak(sender.as_bytes());
        let mut poisoned_eoa_w = w1.clone();
        poisoned_eoa_w
            .storage_trie_roots
            .insert(sender_hashed, extraneous_storage_node);
        let eoa_err = coordinator
            .validate_and_apply_witness_block(&b1, poisoned_eoa_w, crypto.clone())
            .expect_err("extraneous storage trie for EMPTY_TRIE_HASH EOA must fail");
        assert!(matches!(
            eoa_err,
            WitnessSyncError::UnauthenticatedStorageTrie { hashed_address, .. }
            if hashed_address == sender_hashed
        ));

        // 3. The unmodified authentic witness succeeds cleanly!
        coordinator
            .validate_and_apply_witness_block(&b1, w1, crypto)
            .expect("authentic contract-creation witness must succeed");
    }

    #[tokio::test]
    async fn malformed_inline_node_hash_and_deep_embedded_trie_do_not_panic_or_overflow() {
        let (producer_store, producer_bc, sk, _sender, contract, genesis) =
            setup_producer_chain().await;
        let crypto = ethrex_crypto::native_crypto_arc();
        let g0 = producer_store.get_block_header(0).unwrap().unwrap();
        let (b1, w1) = produce_block_with_witness(
            &producer_store,
            &producer_bc,
            &g0,
            g0.timestamp + 12,
            Address::repeat_byte(0x01),
            vec![sign_tx(&sk, 0, contract, 0)],
            true,
        )
        .await;

        let coordinator = WitnessSyncCoordinator::new(genesis.config, WitnessSyncConfig::default());

        // 1. Malformed `NodeHash::Inline` with length > 31 inside a Branch in state_trie_root and
        //    storage_trie_roots MUST return `MalformedWitnessTrie` without panicking (P1-R4-04)!
        let mut bad_choices = std::array::from_fn(|_| ethrex_trie::NodeRef::default());
        bad_choices[0] =
            ethrex_trie::NodeRef::Hash(ethrex_trie::NodeHash::Hashed(H256::repeat_byte(0x11)));
        bad_choices[1] =
            ethrex_trie::NodeRef::Hash(ethrex_trie::NodeHash::Hashed(H256::repeat_byte(0x22)));
        bad_choices[2] =
            ethrex_trie::NodeRef::Hash(ethrex_trie::NodeHash::Inline(([0u8; 31], 255)));
        let bad_inline_node =
            ethrex_trie::Node::Branch(Box::new(ethrex_trie::node::BranchNode::new(bad_choices)));

        let mut bad_state_inline = w1.clone();
        bad_state_inline.state_trie_root = Some(bad_inline_node.clone());
        let err_state = coordinator
            .validate_and_apply_witness_block(&b1, bad_state_inline, crypto.clone())
            .expect_err("out-of-range inline length in state trie must be rejected without panic");
        assert!(matches!(
            err_state,
            WitnessSyncError::MalformedWitnessTrie(_)
        ));

        let mut bad_storage_inline = w1.clone();
        bad_storage_inline
            .storage_trie_roots
            .insert(H256::repeat_byte(0xaa), bad_inline_node);
        let err_storage = coordinator
            .validate_and_apply_witness_block(&b1, bad_storage_inline, crypto.clone())
            .expect_err(
                "out-of-range inline length in storage trie must be rejected without panic",
            );
        assert!(matches!(
            err_storage,
            WitnessSyncError::MalformedWitnessTrie(_)
        ));

        // 2. Deeply nested malformed embedded Extension chain (5,000 levels deep) MUST be rejected
        //    AND dismantled iteratively on Drop without overflowing the call stack (P1-R4-04)!
        let mut deep_node = ethrex_trie::Node::Leaf(ethrex_trie::node::LeafNode::new(
            ethrex_trie::Nibbles::from_hex(vec![16]),
            vec![0x80],
        ));
        for _ in 0..5_000 {
            deep_node = ethrex_trie::Node::Extension(ethrex_trie::node::ExtensionNode::new(
                ethrex_trie::Nibbles::from_hex(vec![1]),
                ethrex_trie::NodeRef::Node(Arc::new(deep_node), Default::default()),
            ));
        }
        let mut deep_w = w1;
        deep_w.state_trie_root = Some(deep_node);
        let err_deep = coordinator
            .validate_and_apply_witness_block(&b1, deep_w, crypto)
            .expect_err("5000-deep malformed trie must be rejected without stack overflow");
        assert!(matches!(
            err_deep,
            WitnessSyncError::MalformedWitnessTrie(_)
                | WitnessSyncError::MemoryBudgetExceeded { .. }
        ));
    }

    #[tokio::test]
    async fn strict_memory_budget_boundary_and_reorg_rejection_preserve_prior_state() {
        let (producer_store, producer_bc, sk, _sender, contract, genesis) =
            setup_producer_chain().await;
        let crypto = ethrex_crypto::native_crypto_arc();
        let g0 = producer_store.get_block_header(0).unwrap().unwrap();

        let (b1, w1) = produce_block_with_witness(
            &producer_store,
            &producer_bc,
            &g0,
            g0.timestamp + 12,
            Address::repeat_byte(0x01),
            vec![sign_tx(&sk, 0, contract, 0)],
            true,
        )
        .await;
        let (b2_a, w2_a) = produce_block_with_witness(
            &producer_store,
            &producer_bc,
            &b1.header,
            b1.header.timestamp + 12,
            Address::repeat_byte(0x01),
            vec![sign_tx(&sk, 1, contract, 0)],
            true,
        )
        .await;
        // Competing branch at #2 with extra data so its record+head footprint is strictly larger.
        let (b2_b, w2_b) = produce_block_with_witness(
            &producer_store,
            &producer_bc,
            &b1.header,
            b1.header.timestamp + 13,
            Address::repeat_byte(0x02),
            vec![sign_tx(&sk, 1, Address::repeat_byte(0x77), 123)],
            false,
        )
        .await;

        // Measure exact retained bytes of b1 on a spacious coordinator.
        let probe = WitnessSyncCoordinator::new(genesis.config, WitnessSyncConfig::default());
        probe
            .validate_and_apply_witness_block(&b1, w1.clone(), crypto.clone())
            .expect("probe b1");
        let b1_bytes = probe.estimated_memory_bytes();
        assert!(b1_bytes > 4096);

        // 1. Exact 1-byte mandatory boundary check: find exact minimum accepted budget for b1,
        //    asserting `min_budget` succeeds with `estimated_memory_bytes() <= min_budget` AND
        //    `min_budget - 1` fails closed leaving coordinator completely empty (P1-R4-02).
        let mut lo = 4096usize;
        let mut hi = b1_bytes;
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            let test_coord = WitnessSyncCoordinator::new(
                genesis.config,
                WitnessSyncConfig {
                    max_total_memory_bytes: mid,
                    ..WitnessSyncConfig::default()
                },
            );
            match test_coord.validate_and_apply_witness_block(&b1, w1.clone(), crypto.clone()) {
                Ok(_) => {
                    assert!(test_coord.estimated_memory_bytes() <= mid);
                    hi = mid;
                }
                Err(WitnessSyncError::MemoryBudgetExceeded { .. }) => {
                    assert!(test_coord.head_snapshot().is_none());
                    lo = mid + 1;
                }
                Err(other) => panic!("unexpected error during boundary search: {other}"),
            }
        }
        assert!(lo > 4096, "mandatory bytes for b1 must exceed minimum 4096");
        let under = WitnessSyncCoordinator::new(
            genesis.config,
            WitnessSyncConfig {
                max_total_memory_bytes: lo - 1,
                ..WitnessSyncConfig::default()
            },
        );
        let under_err = under
            .validate_and_apply_witness_block(&b1, w1.clone(), crypto.clone())
            .expect_err("publication 1 byte below mandatory minimum must fail");
        assert!(matches!(
            under_err,
            WitnessSyncError::MemoryBudgetExceeded { .. }
        ));
        assert!(under.head_snapshot().is_none());

        // 2. Reorg rejection leaves prior state & displaced_hashes completely untouched:
        //    Accept b1 then b2_a on a tight budget sized just for b2_a, then inject a huge
        //    extra_data block header or verify exact budget cap on b2_b.
        probe
            .validate_and_apply_witness_block(&b2_a, w2_a.clone(), crypto.clone())
            .expect("probe b2_a");
        let b2_a_bytes = probe.estimated_memory_bytes();

        // Tight coordinator that accepts b1 and b2_a cleanly:
        let tight_cfg = WitnessSyncConfig {
            max_retained_blocks: 4,
            max_total_memory_bytes: b2_a_bytes,
            ..WitnessSyncConfig::default()
        };
        let tight = WitnessSyncCoordinator::new(genesis.config, tight_cfg);
        tight
            .validate_and_apply_witness_block(&b1, w1, crypto.clone())
            .expect("tight b1");
        assert!(tight.estimated_memory_bytes() <= tight.config().max_total_memory_bytes);
        tight
            .validate_and_apply_witness_block(&b2_a, w2_a.clone(), crypto.clone())
            .expect("tight b2_a");
        assert!(tight.estimated_memory_bytes() <= tight.config().max_total_memory_bytes);
        let head_before = tight.head_snapshot().expect("head before").block_hash();
        let bytes_before = tight.estimated_memory_bytes();
        let (history_cap_before, displaced_cap_before) = {
            let g = tight.inner.state.read().unwrap();
            (g.history.capacity(), g.displaced_hashes.capacity())
        };
        assert_eq!(head_before, b2_a.hash());

        // Attempt a reorg onto b2_b with many extra valid bytecodes that blow the budget:
        let mut heavy_w2_b = w2_b;
        for i in 0u16..200 {
            heavy_w2_b
                .codes
                .push(vec![0x60, (i & 0xff) as u8, (i >> 8) as u8, 0x00]);
        }
        let reorg_err = tight
            .validate_and_apply_witness_block(&b2_b, heavy_w2_b, crypto.clone())
            .expect_err("over-budget reorg must fail closed");
        assert!(matches!(
            reorg_err,
            WitnessSyncError::MemoryBudgetExceeded { .. }
        ));
        // Head, retained bytes, backing capacities, and idempotent duplicate acceptance of b2_a
        // MUST be 100% preserved (zero mutation on rejection, P2-R5-01).
        assert_eq!(
            tight.head_snapshot().expect("head after").block_hash(),
            b2_a.hash()
        );
        assert_eq!(tight.estimated_memory_bytes(), bytes_before);
        {
            let g = tight.inner.state.read().unwrap();
            assert_eq!(g.history.capacity(), history_cap_before);
            assert_eq!(g.displaced_hashes.capacity(), displaced_cap_before);
        }
        assert!(tight.estimated_memory_bytes() <= tight.config().max_total_memory_bytes);
        tight
            .validate_and_apply_witness_block(&b2_a, w2_a, crypto)
            .expect("b2_a must remain accepted, not displaced, after rejected reorg");

        // 3. Conservative accounting sanity checks for small bytecodes, sparse BTreeMaps, and
        //    hashbrown tombstone peak-capacity retention after eviction (P1-R4-03, P1-R5-02).
        let small_code = Code::from_bytecode(
            Bytes::from_static(&[0x5b, 0x00]),
            &ethrex_crypto::NativeCrypto,
        );
        assert!(
            estimate_code_resident_bytes(&small_code) > small_code.len() + 64,
            "small code must include allocator rounding, control block, and jumpdest wrapper"
        );
        assert!(
            btree_map_bytes::<H256, Trie>(1)
                >= 11 * (std::mem::size_of::<H256>() + std::mem::size_of::<Trie>()),
            "1-entry BTreeMap must charge full 11-slot leaf node"
        );
        let mut overlay = VerifiedOverlayState::default();
        let cfg = WitnessSyncConfig {
            max_overlay_accounts: 256,
            ..WitnessSyncConfig::default()
        };
        let batch: Vec<CompactAccountPostState> = (0u16..128)
            .map(|i| CompactAccountPostState {
                address: Address::from_low_u64_be(u64::from(i) + 1),
                transition: CompactAccountTransition::Deleted,
                codes: Vec::new(),
            })
            .collect();
        overlay.apply_compact_block(&batch, &cfg);
        let peak_cap = overlay.accounts.capacity();
        assert!(peak_cap >= 128);
        // Evict almost all accounts without compacting: peak capacity MUST remain accounted for
        // despite hashbrown tombstones shrinking `accounts.capacity()` (P1-R5-02).
        for _ in 0..120 {
            assert!(overlay.evict_oldest_account());
        }
        assert_eq!(overlay.accounts_peak_cap, peak_cap);
        assert!(
            overlay.estimated_bytes() >= hash_map_table_bytes::<Address, OverlayAccount>(peak_cap),
            "evicted tombstones must remain conservatively charged until compacted"
        );
        // Explicit compaction reallocates a fresh tombstone-free table and drops peak_cap cleanly.
        overlay.shrink_capacities();
        assert!(overlay.accounts_peak_cap < peak_cap);
    }

    #[tokio::test]
    async fn witness_side_reorg_convergence_wakes_pending_handoff() {
        let (producer_store, producer_bc, sk, _sender, contract, genesis) =
            setup_producer_chain().await;
        let crypto = ethrex_crypto::native_crypto_arc();
        let g0 = producer_store.get_block_header(0).unwrap().unwrap();

        // Branch A (initial witness head) vs Branch B (canonical local store head).
        let (b1_a, w1_a) = produce_block_with_witness(
            &producer_store,
            &producer_bc,
            &g0,
            g0.timestamp + 12,
            Address::repeat_byte(0x01),
            vec![sign_tx(&sk, 0, contract, 0)],
            false,
        )
        .await;
        let (b1_b, w1_b) = produce_block_with_witness(
            &producer_store,
            &producer_bc,
            &g0,
            g0.timestamp + 13,
            Address::repeat_byte(0x02),
            vec![sign_tx(&sk, 0, Address::repeat_byte(0x55), 500)],
            true,
        )
        .await;

        let coordinator = WitnessSyncCoordinator::new(genesis.config, WitnessSyncConfig::default())
            .with_trusted_anchor(0, g0.hash());
        coordinator
            .validate_and_apply_witness_block(&b1_a, w1_a, crypto.clone())
            .expect("validate branch A");

        // Arm handoff while diverged: handoff fails with HandoffStateMismatch, keeping pending armed.
        assert!(coordinator.arm_handoff_pending());
        // Drain the initial stored permit produced by `arm_handoff_pending()` AND verify ZERO
        // permits remain before witness convergence so the wakeup assertion below is genuinely
        // sensitive to publication-time notification (P2-R5-02).
        coordinator.handoff_notify().notified().await;
        assert!(
            tokio::time::timeout(
                std::time::Duration::from_millis(20),
                coordinator.handoff_notify().notified()
            )
            .await
            .is_err(),
            "no stored permit should remain before convergence"
        );

        let err = coordinator
            .complete_handoff_to_local_store(&producer_store)
            .await
            .expect_err("diverged branch A vs canonical branch B must refuse handoff");
        assert!(matches!(err, WitnessSyncError::HandoffStateMismatch(_)));
        assert!(coordinator.is_handoff_pending());

        // Subscribe to handoff_notify BEFORE witness converges onto branch B (P2-R4-01).
        let notified = coordinator.handoff_notify().notified();
        tokio::pin!(notified);
        notified.as_mut().enable();

        let outcome = coordinator
            .validate_and_apply_witness_block(&b1_b, w1_b, crypto)
            .expect("witness reorgs onto canonical branch B");
        assert_eq!(outcome.reorg_depth, 1);

        // Witness-side convergence MUST fire a brand-new `handoff_notify` immediately!
        tokio::time::timeout(std::time::Duration::from_secs(1), notified)
            .await
            .expect("witness convergence while handoff_pending must wake watcher");

        // Now handoff completes cleanly with zero additional local commits!
        let phase = coordinator
            .complete_handoff_to_local_store(&producer_store)
            .await
            .expect("converged handoff must succeed");
        assert_eq!(
            phase,
            WitnessSyncPhase::HandedOff {
                handoff_block_number: 1,
                handoff_block_hash: b1_b.hash(),
                handoff_state_root: b1_b.header.state_root,
            }
        );
    }

    #[tokio::test]
    async fn consensus_authorized_reselection_recovers_from_a_b_a_reorg_and_hands_off() {
        let (producer_store, producer_bc, sk, _sender, contract, genesis) =
            setup_producer_chain().await;
        let crypto = ethrex_crypto::native_crypto_arc();
        let g0 = producer_store.get_block_header(0).unwrap().unwrap();

        // Branch A (#1A -> #2A) vs competing Branch B (#1B).
        let (b1_a, w1_a) = produce_block_with_witness(
            &producer_store,
            &producer_bc,
            &g0,
            g0.timestamp + 12,
            Address::repeat_byte(0x01),
            vec![sign_tx(&sk, 0, contract, 0)],
            true,
        )
        .await;
        let (b2_a, w2_a) = produce_block_with_witness(
            &producer_store,
            &producer_bc,
            &b1_a.header,
            b1_a.header.timestamp + 12,
            Address::repeat_byte(0x01),
            vec![sign_tx(&sk, 1, contract, 0)],
            true,
        )
        .await;
        let (b1_b, w1_b) = produce_block_with_witness(
            &producer_store,
            &producer_bc,
            &g0,
            g0.timestamp + 13,
            Address::repeat_byte(0x02),
            vec![sign_tx(&sk, 0, Address::repeat_byte(0x55), 500)],
            false,
        )
        .await;

        let coordinator = WitnessSyncCoordinator::new(genesis.config, WitnessSyncConfig::default())
            .with_trusted_anchor(0, g0.hash());

        // Step 1: accept A, then reorg A -> B (displacing A).
        coordinator
            .validate_and_apply_witness_block(&b1_a, w1_a.clone(), crypto.clone())
            .expect("accept b1_a");
        let reorg_to_b = coordinator
            .validate_and_apply_witness_block(&b1_b, w1_b, crypto.clone())
            .expect("reorg A -> B");
        assert_eq!(reorg_to_b.reorg_depth, 1);

        // Step 2: default `RejectDisplaced` policy still rejects delayed resubmission of A.
        let displaced_err = coordinator
            .validate_and_apply_witness_block(&b1_a, w1_a.clone(), crypto.clone())
            .expect_err("default policy must reject displaced A");
        assert!(matches!(
            displaced_err,
            WitnessSyncError::BlockPreviouslyDisplaced { .. }
        ));

        // Step 3: explicit consensus-authorized reselection (`A -> B -> A`) succeeds, allows A's
        // child `#2A` to connect, and completes handoff cleanly to the local store canonical on A
        // (P1-R5-03)!
        let reselect_a = coordinator
            .validate_and_apply_witness_block_with_policy(
                &b1_a,
                w1_a,
                crypto.clone(),
                WitnessIngressPolicy::AllowConsensusReselection,
            )
            .expect("consensus-authorized A -> B -> A reselection must succeed");
        assert_eq!(reselect_a.reorg_depth, 1);
        assert_eq!(
            coordinator.head_snapshot().expect("head A").block_hash(),
            b1_a.hash()
        );

        let child_a2 = coordinator
            .validate_and_apply_witness_block(&b2_a, w2_a, crypto)
            .expect("child #2A must connect after reselecting #1A");
        assert_eq!(child_a2.block_number, 2);

        let phase = coordinator
            .complete_handoff_to_local_store(&producer_store)
            .await
            .expect("handoff to canonical store on branch A must succeed");
        assert_eq!(
            phase,
            WitnessSyncPhase::HandedOff {
                handoff_block_number: 2,
                handoff_block_hash: b2_a.hash(),
                handoff_state_root: b2_a.header.state_root,
            }
        );
    }

    #[tokio::test]
    async fn duplicate_body_tampering_witness_metadata_and_concurrent_deep_drop_are_safe() {
        let (producer_store, producer_bc, sk, _sender, contract, genesis) =
            setup_producer_chain().await;
        let crypto = ethrex_crypto::native_crypto_arc();
        let g0 = producer_store.get_block_header(0).unwrap().unwrap();
        let (b1, w1) = produce_block_with_witness(
            &producer_store,
            &producer_bc,
            &g0,
            g0.timestamp + 12,
            Address::repeat_byte(0x01),
            vec![sign_tx(&sk, 0, contract, 0)],
            true,
        )
        .await;

        let coordinator = Arc::new(WitnessSyncCoordinator::new(
            genesis.config,
            WitnessSyncConfig::default(),
        ));

        // 1. Wrong `first_block_number` MUST be rejected (P2-R5-04).
        let mut bad_first_num_w = w1.clone();
        bad_first_num_w.first_block_number = 999;
        let first_err = coordinator
            .validate_and_apply_witness_block(&b1, bad_first_num_w, crypto.clone())
            .expect_err("mismatched first_block_number must be rejected");
        assert!(matches!(
            first_err,
            WitnessSyncError::InvalidWitnessHeaderRange { .. }
        ));

        // 2. Duplicate ancestor header height (even with conflicting content) MUST be rejected
        //    before `BTreeMap` collapses duplicates (P2-R5-04).
        let mut dup_hdr_w = w1.clone();
        let mut bogus_g0 = g0.clone();
        bogus_g0.extra_data = Bytes::from_static(b"conflicting-ancestor");
        dup_hdr_w.block_headers_bytes.push(bogus_g0.encode_to_vec());
        let dup_err = coordinator
            .validate_and_apply_witness_block(&b1, dup_hdr_w, crypto.clone())
            .expect_err("duplicate ancestor header height must be rejected");
        assert!(matches!(
            dup_err,
            WitnessSyncError::InvalidWitnessHeaderRange { .. }
        ));

        // 3. Concurrent rejection of cloned 5,000-deep malformed witnesses MUST NOT overflow the
        //    call stack when both threads drop concurrently (`Arc::into_inner`, P1-R5-01).
        let mut deep_node = ethrex_trie::Node::Leaf(ethrex_trie::node::LeafNode::new(
            ethrex_trie::Nibbles::from_hex(vec![16]),
            vec![0x80],
        ));
        for _ in 0..5_000 {
            deep_node = ethrex_trie::Node::Extension(ethrex_trie::node::ExtensionNode::new(
                ethrex_trie::Nibbles::from_hex(vec![1]),
                ethrex_trie::NodeRef::Node(Arc::new(deep_node), Default::default()),
            ));
        }
        let mut deep_w_a = w1.clone();
        deep_w_a.state_trie_root = Some(deep_node);
        let deep_w_b = deep_w_a.clone();
        let c_a = Arc::clone(&coordinator);
        let c_b = Arc::clone(&coordinator);
        let b1_a = b1.clone();
        let b1_b = b1.clone();
        let cr_a = crypto.clone();
        let cr_b = crypto.clone();
        let barrier = Arc::new(std::sync::Barrier::new(2));
        let barrier_a = Arc::clone(&barrier);
        let barrier_b = Arc::clone(&barrier);
        let (res_a, res_b) = tokio::join!(
            tokio::task::spawn_blocking(move || {
                barrier_a.wait();
                c_a.validate_and_apply_witness_block(&b1_a, deep_w_a, cr_a)
            }),
            tokio::task::spawn_blocking(move || {
                barrier_b.wait();
                c_b.validate_and_apply_witness_block(&b1_b, deep_w_b, cr_b)
            }),
        );
        assert!(res_a.expect("task a").is_err());
        assert!(res_b.expect("task b").is_err());

        // 4. Accept authentic `b1`, then submit the same header paired with a tampered body
        //    (empty transactions) -> MUST fail with `BlockBodyValidation`, not cached Ok (P2-R5-03).
        coordinator
            .validate_and_apply_witness_block(&b1, w1.clone(), crypto.clone())
            .expect("accept authentic b1");
        let mut tampered_body_b1 = b1.clone();
        tampered_body_b1.body.transactions.clear();
        let body_err = coordinator
            .validate_and_apply_witness_block(&tampered_body_b1, w1, crypto)
            .expect_err("duplicate header with tampered body must fail body validation");
        assert!(matches!(body_err, WitnessSyncError::BlockBodyValidation(_)));
    }
}
