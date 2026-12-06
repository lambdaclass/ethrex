//! # ethrex Blockchain
//!
//! Core blockchain logic for the ethrex Ethereum client.
//!
//! ## Overview
//!
//! This module implements the blockchain layer, which is responsible for:
//! - Block validation and execution
//! - State management and transitions
//! - Fork choice rule implementation
//! - Transaction mempool management
//! - Payload building for block production
//!
//! ## Key Components
//!
//! - [`Blockchain`]: Main interface for blockchain operations
//! - [`Mempool`]: Transaction pool for pending transactions
//! - [`fork_choice`]: Fork choice rule implementation
//! - [`payload`]: Block payload building for consensus
//!
//! ## Block Execution Flow
//!
//! ```text
//! 1. Receive block from consensus/P2P
//! 2. Validate block header (parent, timestamp, gas limit, etc.)
//! 3. Execute transactions in EVM
//! 4. Verify state root matches header
//! 5. Store block and update canonical chain
//! ```
//!
//! ## Usage
//!
//! ```ignore
//! use ethrex_blockchain::Blockchain;
//!
//! let blockchain = Blockchain::new(store, BlockchainOptions::default());
//!
//! // Add a block
//! blockchain.add_block(&block)?;
//!
//! // Add transaction to mempool
//! blockchain.add_transaction_to_mempool(tx).await?;
//! ```

pub mod call_bundle;
pub mod constants;
pub mod error;
pub mod flat_state_cache;
pub mod fork_choice;
mod glamsterdam;
pub mod mempool;
pub mod payload;
pub mod prewarm;
pub mod sampling;
pub mod simulate;
pub mod stateless;
pub mod tracing;
pub mod vm;

use ::tracing::{error, info, instrument, warn};
// Every `debug!` call site lives in the rayon warmer path, so the import is
// unused in any configuration that compiles that path out.
#[cfg(feature = "rayon")]
use ::tracing::debug;
use constants::{AMSTERDAM_MAX_INITCODE_SIZE, MAX_INITCODE_SIZE, POST_OSAKA_GAS_LIMIT_CAP};
use error::MempoolError;
use error::{ChainError, InvalidBlockError};
use ethrex_common::constants::{
    EMPTY_KECCAK_HASH, EMPTY_TRIE_HASH, MIN_BASE_FEE_PER_BLOB_GAS, TX_MAX_TOTAL_GAS_LIMIT_AMSTERDAM,
};

use crossbeam::channel::{self as cb, TryRecvError, select};
// Re-export stateless validation functions for backwards compatibility
use crate::vm::{OverlaidVmDatabase, StateOverride, precompile_moves};
use ethrex_common::seeded_hash::{SeededHashMap, SeededHashSet};
#[cfg(feature = "c-kzg")]
use ethrex_common::types::EIP4844Transaction;
#[cfg(feature = "c-kzg")]
use ethrex_common::types::MAX_BLOB_TX_SIZE;
use ethrex_common::types::MAX_TX_SIZE;
use ethrex_common::types::block_access_list::BlockAccessList;
use ethrex_common::types::block_execution_witness::ExecutionWitness;
use ethrex_common::types::fee_config::FeeConfig;
use ethrex_common::types::{
    AccountInfo, AccountState, AccountUpdate, BalSynthesisItem, Block, BlockHash, BlockHeader,
    BlockNumber, Code, DecodedBlock, SealedBlock, Transaction, WrappedEIP4844Transaction,
    synthesize_bal_updates,
};
use ethrex_common::types::{EIP7702_DELEGATED_CODE_LEN, is_eip7702_delegation};
use ethrex_common::types::{ELASTICITY_MULTIPLIER, P2PTransaction};
use ethrex_common::types::{Fork, VerifiedTransaction};
use ethrex_common::utils::keccak;
use ethrex_common::validate_block_access_list_size;
use ethrex_common::{Address, H256, U256};
pub use ethrex_common::{
    get_total_blob_gas, validate_block_access_list_hash, validate_block_pre_execution,
    validate_burned_fees, validate_gas_used, validate_receipts_root_and_logs_bloom,
    validate_requests_hash, validate_supplied_block_access_list,
};
use ethrex_crypto::{Crypto, NativeCrypto};
use ethrex_metrics::metrics;
use ethrex_rlp::constants::RLP_NULL;
use ethrex_rlp::decode::RLPDecode;
use ethrex_rlp::encode::RLPEncode;
use ethrex_storage::{
    AccountUpdatesList, DB_COMMIT_THRESHOLD, Store, TrieReadContext, UpdateBatch,
    error::StoreError, hash_address, hash_key,
};
use ethrex_trie::node::{BranchNode, ExtensionNode, LeafNode};
use ethrex_trie::{Nibbles, Node, NodeRef, Trie, TrieError, TrieLogger, TrieNode};
#[cfg(feature = "rayon")]
use ethrex_vm::backends::BLOATED_BATCH_THRESHOLD;
use ethrex_vm::backends::CachingDatabase;
use ethrex_vm::backends::VMType;
#[cfg(feature = "rayon")]
use ethrex_vm::backends::levm::LEVM;
use ethrex_vm::backends::levm::db::DatabaseLogger;
use ethrex_vm::{BlockExecutionResult, DynVmDatabase, Evm, EvmError, VmDatabase};
use flat_state_cache::{
    FlatStateCache, FlatStateCacheBudget, FlatStateView, InternalBlockStateChanges,
    InternalStateChanges,
};
use mempool::{
    BalanceCheck, FRAME_CANONICAL_PAYMASTER_CODE_HASH, FramePaymasterReservation, Mempool,
    SenderAdmission, is_canonical_paymaster,
};
use payload::PayloadOrTask;
use rustc_hash::{FxHashMap, FxHashSet};
use std::collections::hash_map::Entry;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::LazyLock;
use std::sync::OnceLock;
use std::sync::mpsc::{Sender, SyncSender, sync_channel};
use std::sync::{
    Arc, RwLock,
    atomic::{AtomicBool, AtomicUsize, Ordering},
    mpsc::{Receiver, channel},
};
use std::time::{Duration, Instant};
use tokio::sync::Mutex as TokioMutex;
use tokio_util::sync::CancellationToken;

use vm::StoreVmDatabase;

#[cfg(feature = "metrics")]
use ethrex_metrics::bal::METRICS_BAL;
#[cfg(feature = "metrics")]
use ethrex_metrics::blocks::METRICS_BLOCKS;

#[cfg(feature = "c-kzg")]
use ethrex_common::types::BlobsBundle;

const MAX_PAYLOADS: usize = 10;
const MAX_MEMPOOL_SIZE_DEFAULT: usize = 10_000;
// Below this many touched storage slots the BFS prefetch's own overhead (one
// `multi_get` per trie level) isn't worth it; the serial insert loop's
// per-slot lazy resolution is cheap enough on its own. Shared by the Stage B
// worker, `serial_storage_root`, and `compute_sharded_storage_root`'s
// serial fallbacks.
const STORAGE_PREFETCH_THRESHOLD: usize = 64;
// Per-shard gate for the Stage C state-trie update. Each of the 16 shards holds
// ~1/16 of the block's touched accounts, so the threshold is scaled down like
// the storage shard path.
const STATE_SHARD_PREFETCH_THRESHOLD: usize = 4;
// Streaming merkleizer (`handle_subtrie`): a single storage trie's touched slots
// are sharded across the 16 workers by key nibble, so each worker holds only
// ~1/16 of them. The prefetch gate is therefore scaled down from
// `STORAGE_PREFETCH_THRESHOLD` by 16 (same reasoning as
// `STATE_SHARD_PREFETCH_THRESHOLD`): a trie with ~64 total touched slots then
// clears the gate on each of its shards. Used only on the BAL-less / pre-Amsterdam
// streaming path.
const STREAM_STORAGE_PREFETCH_THRESHOLD: usize = 4;
// Mid-routing per-worker, per-trie slot flush threshold once block warming is done:
// large enough that `prefetch_sorted` amortizes RocksDB `multi_get` across the batch,
// small enough that heavy sharded storage tries overlap trie-node loading/insertion
// with execution instead of waiting until `RoutingDone`.
const STREAM_STORAGE_FLUSH_BATCH: usize = 64;
// Memory cap on a buffered sharded storage trie while block warming is still running
// (`!warming_done`), so speculative warmer I/O is not contended for small batches.
const STREAM_STORAGE_WARMING_CAP: usize = 1024;
// Accounts touching fewer than this many storage writes stay local to their owning
// shard worker in a single `Trie` (1 root decode, 0 cross-shard hops, 0 `branchify`,
// 0 `StorageShard`/`collapse_root_node` round-trip). Once an account reaches this
// threshold it promotes seamlessly to 16-way sharded storage merkleization.
const STREAM_LOCAL_STORAGE_SHARD_THRESHOLD: usize = 32;
// BFS prefetch threshold for a local (unsharded) storage trie batch flush.
const STREAM_LOCAL_STORAGE_PREFETCH_THRESHOLD: usize = 8;
/// Default mempool occupancy percentage (0-100) at which gapped-nonce
/// transaction admission is denied. Set to 100 to disable the check.
pub const DEFAULT_GAP_ADMIT_OCCUPANCY_THRESHOLD: u8 = 90;

/// Merkle write set for the trie-node prefetch: written storage slots and changed accounts.
#[cfg(feature = "rayon")]
type TriePrefetchInput = (Vec<(Address, H256)>, Vec<Address>);

/// Maximum number of active + queued synchronous C-KZG verification jobs allowed
/// node-wide across P2P (`PooledTransactions` / `Cells`) and public RPC
/// (`eth_sendRawTransaction`). Bounding queued waiters prevents unverified ~1 MiB blob
/// sidecars from accumulating without limit in memory during a flood.
#[cfg(feature = "c-kzg")]
const KZG_VERIFY_MAX_PENDING: usize = 16;

/// Error returned when acquiring a slot on [`KzgVerifyLimiter`].
#[cfg(feature = "c-kzg")]
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum KzgVerifyAcquireError {
    #[error("KZG verification queue is full; try again later")]
    Overloaded,
    #[error("KZG verification limiter closed")]
    Closed,
}

/// RAII permit representing one active C-KZG verification job and its queue reservation.
/// `_active` is declared first so it drops first and wakes the next queued waiter before
/// opening a new queue slot.
#[cfg(feature = "c-kzg")]
pub struct KzgVerifyPermit {
    _active: tokio::sync::OwnedSemaphorePermit,
    _queued: tokio::sync::OwnedSemaphorePermit,
}

/// Two-level limiter for offloaded synchronous C-KZG verification:
/// - `queued` bounds total in-flight + waiting jobs non-blockingly (preventing OOM from
///   retained blob sidecars under flood);
/// - `active` bounds concurrent CPU threads running C-KZG FFI so blob bursts cannot
///   saturate all cores and starve `engine_newPayload`.
#[cfg(feature = "c-kzg")]
pub struct KzgVerifyLimiter {
    active: Arc<tokio::sync::Semaphore>,
    queued: Arc<tokio::sync::Semaphore>,
}

/// Error returned when running a blocking C-KZG verification job on [`KzgVerifyLimiter`].
#[cfg(feature = "c-kzg")]
#[derive(Debug, thiserror::Error)]
pub enum KzgVerifyRunError {
    #[error(transparent)]
    Acquire(#[from] KzgVerifyAcquireError),
    #[error("failed to spawn blocking worker thread for KZG verification")]
    SpawnFailed,
    #[error("KZG verification task failed: {0}")]
    Join(#[from] tokio::task::JoinError),
}

#[cfg(feature = "c-kzg")]
impl KzgVerifyLimiter {
    pub(crate) fn new(active_permits: usize, max_pending: usize) -> Self {
        let active_permits = active_permits.max(1);
        let max_pending = max_pending.max(active_permits);
        Self {
            active: Arc::new(tokio::sync::Semaphore::new(active_permits)),
            queued: Arc::new(tokio::sync::Semaphore::new(max_pending)),
        }
    }

    /// Acquires a bounded KZG verification permit. Fails immediately with
    /// [`KzgVerifyAcquireError::Overloaded`] if `max_pending` jobs are already active or
    /// waiting; otherwise awaits an active CPU verification slot.
    pub async fn acquire(&self) -> Result<KzgVerifyPermit, KzgVerifyAcquireError> {
        let queued = match Arc::clone(&self.queued).try_acquire_owned() {
            Ok(permit) => permit,
            Err(tokio::sync::TryAcquireError::NoPermits) => {
                return Err(KzgVerifyAcquireError::Overloaded);
            }
            Err(tokio::sync::TryAcquireError::Closed) => {
                return Err(KzgVerifyAcquireError::Closed);
            }
        };
        let active = Arc::clone(&self.active)
            .acquire_owned()
            .await
            .map_err(|_| KzgVerifyAcquireError::Closed)?;
        Ok(KzgVerifyPermit {
            _active: active,
            _queued: queued,
        })
    }

    /// Acquires a bounded KZG verification permit and executes `f` on Tokio's blocking
    /// thread pool.
    ///
    /// Catches Tokio worker-spawn panics and drops both the permit and `f` immediately
    /// via a shared slot so an orphaned queued closure neither retains sidecar buffers nor
    /// runs `f` without a permit if a worker starts later. Once scheduled normally, the
    /// permit stays held until `f` completes even if the awaiting future is cancelled.
    pub async fn run_blocking<F, T>(&self, f: F) -> Result<T, KzgVerifyRunError>
    where
        F: FnOnce() -> T + Send + 'static,
        T: Send + 'static,
    {
        let permit = self.acquire().await?;
        let job_slot = Arc::new(std::sync::Mutex::new(Some((permit, f))));
        let task_job = Arc::clone(&job_slot);
        let handle = match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            tokio::task::spawn_blocking(move || {
                let (_permit, f) = task_job.lock().unwrap_or_else(|e| e.into_inner()).take()?;
                Some(f())
            })
        })) {
            Ok(handle) => handle,
            Err(_) => {
                drop(job_slot.lock().unwrap_or_else(|e| e.into_inner()).take());
                return Err(KzgVerifyRunError::SpawnFailed);
            }
        };
        match handle.await.map_err(KzgVerifyRunError::Join)? {
            Some(res) => Ok(res),
            None => Err(KzgVerifyRunError::SpawnFailed),
        }
    }
}

/// Node-wide bounded limiter for offloaded synchronous C-KZG verification tasks
/// (`blobs_bundle.verify_kzg_proofs` and eth/72 cell-proof batch verification).
#[cfg(feature = "c-kzg")]
pub fn kzg_verify_limiter() -> &'static KzgVerifyLimiter {
    static LIMITER: OnceLock<KzgVerifyLimiter> = OnceLock::new();
    LIMITER.get_or_init(|| {
        let active_permits = (ethrex_common::utils::effective_fast_cpus() / 2).clamp(1, 4);
        KzgVerifyLimiter::new(active_permits, KZG_VERIFY_MAX_PENDING)
    })
}

/// Maximum pending values queued for off-thread drop before falling back to synchronous drop,
/// preventing unbounded memory growth under sustained burst load.
const DROP_QUEUE_CAP: usize = 64;

/// Background thread for dropping large tree structures off the critical path.
/// Accepts any `Send` value and drops it on a dedicated thread, avoiding
/// recursive deallocation costs (~500us for state trie roots) on hot paths.
static DROP_SENDER: LazyLock<SyncSender<Box<dyn Send>>> = LazyLock::new(|| {
    let (tx, rx) = sync_channel::<Box<dyn Send>>(DROP_QUEUE_CAP);
    std::thread::Builder::new()
        .name("drop_thread".to_string())
        .spawn(move || for _ in rx {})
        .expect("failed to spawn drop thread");
    tx
});

/// Offloads dropping `val` to [`DROP_SENDER`] when queue capacity is available, falling back
/// to synchronous drop on the calling thread when the drop queue is full.
#[inline]
fn defer_drop<T: Send + 'static>(val: T) {
    let _ = DROP_SENDER.try_send(Box::new(val));
}

// Result type for execute_block_pipeline
type BlockExecutionPipelineResult = (
    BlockExecutionResult,
    AccountUpdatesList,
    Option<Vec<AccountUpdate>>,
    Option<BlockAccessList>, // produced BAL (Some on Amsterdam+ blocks)
    usize,                   // max queue length
    [Instant; 7],            // timing instants
    Duration,                // warmer duration
    Option<InternalBlockStateChanges>, // changes for the flat state cache, once the block is stored
);

type AddBlockPipelineInnerResult = (
    Option<BlockAccessList>,
    Option<ExecutionWitness>,
    Result<(), ChainError>,
);

//TODO: Implement a struct Chain or BlockChain to encapsulate
//functionality and canonical chain state and config

/// Specifies whether the blockchain operates as L1 (mainnet/testnet) or L2 (rollup).
#[derive(Debug, Clone, Default)]
pub enum BlockchainType {
    /// Standard Ethereum L1 blockchain.
    #[default]
    L1,
    /// Layer 2 rollup with additional fee configuration.
    L2(L2Config),
}

/// Configuration for L2 rollup operation.
#[derive(Debug, Clone, Default)]
pub struct L2Config {
    /// Fee configuration for L2 transactions.
    ///
    /// Uses `RwLock` because the Watcher updates L1 fee config periodically.
    pub fee_config: Arc<RwLock<FeeConfig>>,
}

/// Core blockchain implementation for block validation and execution.
///
/// The `Blockchain` struct is the main entry point for all blockchain operations:
/// - Adding and validating blocks
/// - Managing the transaction mempool
/// - Building payloads for block production
/// - Handling fork choice updates
///
/// # Thread Safety
///
/// `Blockchain` uses interior mutability for thread-safe access to shared state.
/// The mempool and payload storage are protected by appropriate synchronization primitives.
///
/// # Example
///
/// ```ignore
/// let blockchain = Blockchain::new(store, BlockchainOptions::default());
///
/// // Validate and add a block
/// blockchain.add_block(&block)?;
///
/// // Check sync status
/// if blockchain.is_synced() {
///     // Process transactions from mempool
/// }
/// ```
#[derive(Debug)]
pub struct Blockchain {
    /// Underlying storage for blocks and state.
    storage: Store,
    /// Transaction mempool for pending transactions.
    pub mempool: Mempool,
    /// Whether the node has completed initial sync.
    ///
    /// Set to true after initial sync completes, never reset to false.
    /// Does not reflect whether an ongoing sync is in progress.
    is_synced: AtomicBool,
    /// Whether a snap state sync is currently in progress.
    snap_syncing: AtomicBool,
    /// Set while a deep-reorg apply pass is in flight. Concurrent
    /// FCUs from the engine API short-circuit to SYNCING while this is set,
    /// and journal pruning in `forkchoice_update_inner` defers until the apply
    /// pass clears it. Managed via [`enter_reorg`](Self::enter_reorg) which
    /// returns a [`ReorgGuard`] RAII that clears the flag on drop.
    reorg_in_progress: Arc<AtomicBool>,
    /// Configuration options for blockchain behavior.
    pub options: BlockchainOptions,
    /// Cache of recently built payloads.
    ///
    /// Maps payload IDs to either completed payloads or in-progress build tasks.
    /// Kept around in case consensus requests the same payload twice.
    pub payloads: Arc<TokioMutex<Vec<(u64, PayloadOrTask)>>>,
    /// Persistent thread pool for merkleization workers.
    /// 17 threads: 16 shard workers + 1 watcher/coordination.
    ///
    /// Built on first merkleization, so a `Blockchain` that never merkleizes pays
    /// nothing; node startup seeds it eagerly via
    /// [`Self::preinitialize_merkle_pool`], and harnesses where every instance
    /// merkleizes seed a shared one via [`Self::for_test_harness_with_pool`].
    /// Use [`Self::merkle_pool`] to read it.
    merkle_pool: OnceLock<Arc<rayon::ThreadPool>>,
    /// Cache handoff slot from the mempool prewarmer to
    /// `execute_block_pipeline`; see `PrewarmedCache` and `crate::prewarm`.
    prewarmed: PrewarmedCache,
    /// Account states and storage slots kept across blocks at the state after the last block
    /// applied to it; see [`FlatStateCache`].
    flat_state: Arc<FlatStateCache>,
    /// Bounds concurrent active blocking payload builds to `MAX_PAYLOADS` (permits reclaimed
    /// immediately on cancellation/eviction).
    payload_build_permits: Arc<tokio::sync::Semaphore>,
    /// Bounds total queued + running payload-build closures in Tokio's blocking pool (even under
    /// sustained cancellation while the blocking pool is saturated).
    payload_blocking_submissions: Arc<tokio::sync::Semaphore>,
    /// Single bounded latest-head coalesced worker for post-FCU mempool housekeeping
    /// (`remove_stale_txs` + EIP-8141 frame-tx revalidation), keeping full-pool scans off
    /// the synchronous `engine_forkchoiceUpdated` response path.
    fcu_maintenance: Arc<FcuPoolMaintenance>,
    /// Refreshes `METRICS_REORG` overlay gauges immediately when deep-reorg reconciliation
    /// commits and clears the overlay on the store's persist thread.
    #[cfg(feature = "metrics")]
    _reorg_overlay_metrics_listener: ethrex_storage::TrieCommitListenerGuard,
}

/// Result of a non-blocking, generation-guarded inline FCU transaction removal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FcuTxRemovalOutcome {
    /// Transactions were removed for `expected_generation`.
    Removed,
    /// A newer FCU already committed; transactions were left untouched.
    Superseded,
    /// A newer FCU commit is currently in flight; caller should not block an async worker
    /// on the DB commit and may defer maintenance to the background worker instead.
    CommitInFlight,
}

#[derive(Default)]
pub(crate) struct FcuMaintenanceState {
    generation: u64,
    /// Canonical head hash committed by the most recent FCU transition (cleared on untagged
    /// invalidation). Allows a payload-building FCU caller to still perform inline removal for
    /// its head if a duplicate FCU repeated the same head without changing canonical tip.
    committed_head: Option<BlockHash>,
    /// True while a fork-choice commit is in flight under `Store::lock_fcu`.
    /// Evictions wait on `commit_condvar` while this is true so no stale worker can evict
    /// mempool transactions after `latest_block_header` flips to the incoming head, while
    /// a failed commit clears `committing` without bumping `generation` or discarding
    /// pending maintenance for the still-canonical head.
    committing: bool,
    pending: Option<(u64, FcuMaintenanceWork)>,
    running: bool,
}

impl FcuMaintenanceState {
    pub(crate) fn is_committing(&self) -> bool {
        self.committing
    }

    pub(crate) fn matches_generation_or_head(
        &self,
        head_hash: BlockHash,
        expected_generation: u64,
    ) -> bool {
        self.generation == expected_generation || self.committed_head == Some(head_hash)
    }
}

/// The new head a post-FCU mempool housekeeping pass runs for.
pub(crate) enum FcuMaintenanceWork {
    /// The head block's header, whose transactions the FCU already removed from the pool.
    Header(Box<BlockHeader>),
    /// The head block's hash: the pass reads the block and removes its transactions from
    /// the pool first, so the FCU answers without reading the body or locking the pool.
    ///
    /// A pass superseded before it runs, by a newer FCU taking its place, never removes
    /// them. If the newer head descends from this one, the newer pass's stale-nonce pruning
    /// still evicts them, as it evicts the transactions of every canonical block below a
    /// head that moved several blocks at once: each was executed, so its nonce is below
    /// its sender's nonce at the newer head. They are then not noted as recently included
    /// for peers either (see `Mempool::settled_txs`). L2 privileged transactions do not
    /// follow the account nonce; they are not removed through this engine FCU path. If the
    /// newer head is a sibling, the transactions are not on the canonical chain and stay
    /// pooled.
    DeferredHash(BlockHash),
}

#[derive(Default)]
pub(crate) struct FcuPoolMaintenance {
    eviction_lock: std::sync::Mutex<()>,
    state: std::sync::Mutex<FcuMaintenanceState>,
    commit_condvar: std::sync::Condvar,
    commit_notify: tokio::sync::Notify,
}

impl FcuPoolMaintenance {
    pub(crate) fn commit_notify(&self) -> &tokio::sync::Notify {
        &self.commit_notify
    }

    pub(crate) fn lock_state(&self) -> std::sync::MutexGuard<'_, FcuMaintenanceState> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn lock_eviction(&self) -> std::sync::MutexGuard<'_, ()> {
        self.eviction_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Wakes synchronous waiters parked on `commit_condvar` (e.g. an evicted payload builder
    /// waiting inside `remove_transaction_from_pool_for_parent_head`) after their cancellation
    /// token is signalled. Acquires and drops `self.state` before notifying so no waiter can miss
    /// the wakeup between checking cancellation under `self.state` and entering `wait_timeout`.
    pub(crate) fn wake_commit_waiters(&self) {
        let _state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        self.commit_condvar.notify_all();
    }

    /// Fences concurrent mempool evictions while a fork-choice DB commit is in flight
    /// (called under `Store::lock_fcu`). Any in-flight eviction completes before this
    /// returns; subsequent evictions wait until either [`Self::finish_commit`] or
    /// [`Self::abort_commit`] runs in the commit hook.
    pub(crate) fn begin_commit(&self) {
        let _evict = self.lock_eviction();
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.committing = true;
    }

    #[cfg(test)]
    pub(crate) fn is_committing(&self) -> bool {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .committing
    }

    /// Completes a failed fork-choice commit without advancing `generation` or dropping
    /// pending maintenance for the previous canonical head, unblocking any waiting
    /// evictions.
    pub(crate) fn abort_commit(&self) {
        {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            state.committing = false;
            self.commit_condvar.notify_all();
        }
        self.commit_notify.notify_waiters();
    }

    /// Completes a successful fork-choice commit: advances `generation`, records `head_hash`,
    /// drops any stale pending work, optionally enqueues new work for the committed head
    /// atomically under `state`, clears `committing`, unblocks waiting evictions (which will now
    /// see the newer generation and skip unless targeting the same canonical head), and returns
    /// the assigned generation.
    pub(crate) fn finish_commit(
        &self,
        head_hash: Option<BlockHash>,
        enqueue: Option<(&Arc<Blockchain>, FcuMaintenanceWork)>,
    ) -> u64 {
        let (generation, spawn_blockchain) = {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            state.committing = false;
            state.generation = state.generation.wrapping_add(1);
            state.committed_head = head_hash;
            let generation = state.generation;
            state.pending = None;
            let spawn_blockchain = if let Some((blockchain, work)) = enqueue {
                state.pending = Some((generation, work));
                if state.running {
                    None
                } else {
                    state.running = true;
                    Some(Arc::clone(blockchain))
                }
            } else {
                None
            };
            self.commit_condvar.notify_all();
            (generation, spawn_blockchain)
        };
        self.commit_notify.notify_waiters();
        if let Some(blockchain) = spawn_blockchain {
            spawn_fcu_maintenance_worker(blockchain);
        }
        generation
    }
}

fn spawn_fcu_maintenance_worker(blockchain: Arc<Blockchain>) {
    // Ensure `running` resets if the runtime shuts down or thread spawn fails before the
    // worker loop starts.
    struct RunningResetGuard {
        maintenance: Arc<FcuPoolMaintenance>,
        disarmed: bool,
    }
    impl RunningResetGuard {
        fn disarm(mut self) {
            self.disarmed = true;
        }
    }
    impl Drop for RunningResetGuard {
        fn drop(&mut self) {
            if !self.disarmed {
                let mut state = self
                    .maintenance
                    .state
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                state.running = false;
            }
        }
    }
    let reset_guard = RunningResetGuard {
        maintenance: Arc::clone(&blockchain.fcu_maintenance),
        disarmed: false,
    };
    let task = move || {
        reset_guard.disarm();
        blockchain.run_fcu_pool_maintenance_loop();
    };
    if let Ok(handle) = tokio::runtime::Handle::try_current() {
        handle.spawn_blocking(task);
    } else if let Err(err) = std::thread::Builder::new()
        .name("fcu-pool-maint".to_string())
        .spawn(task)
    {
        warn!("Failed to spawn FCU mempool maintenance thread: {err}");
    }
}

impl std::fmt::Debug for FcuPoolMaintenance {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let (generation, running) = match self.state.lock() {
            Ok(state) => (state.generation, state.running),
            Err(_) => (0, false),
        };
        f.debug_struct("FcuPoolMaintenance")
            .field("generation", &generation)
            .field("running", &running)
            .finish()
    }
}

/// Shallowest and deepest trie levels read when prefetching the paths of a block's speculative
/// writes (`3..=8` for both storage and account tries: skips the globally/frequently hot top 3
/// levels while preserving depths `6..=8` for large mainnet contracts like USDT/USDC/WETH).
#[cfg(feature = "rayon")]
const SPECULATIVE_TRIE_PREFETCH_MIN_DEPTH: usize = 3;
#[cfg(feature = "rayon")]
const SPECULATIVE_TRIE_PREFETCH_MAX_DEPTH: usize = 8;

/// Maximum deduplicated storage slots queued for speculative trie-path prefetch per block.
#[cfg(feature = "rayon")]
const MAX_SPECULATIVE_TRIE_SLOTS: usize = 2048;

/// Maximum deduplicated accounts queued for speculative trie-path prefetch per block.
#[cfg(feature = "rayon")]
const MAX_SPECULATIVE_TRIE_ACCOUNTS: usize = 1024;

/// Flush threshold for coalesced speculative trie-path prefetch chunks so many small units
/// do not fan out separate `shard-read` speculative sweeps.
#[cfg(feature = "rayon")]
const SPECULATIVE_TRIE_CHUNK_SLOTS: usize = 64;

#[cfg(feature = "rayon")]
const SPECULATIVE_TRIE_CHUNK_ACCOUNTS: usize = 32;

#[cfg(feature = "rayon")]
fn dispatch_trie_warm_job(
    storage: ethrex_storage::TriePrefetchHandle,
    slots: Vec<(Address, H256)>,
    accounts: Vec<Address>,
    storage_depths: std::ops::RangeInclusive<usize>,
    account_depths: std::ops::RangeInclusive<usize>,
    trie_warm_done: Arc<AtomicBool>,
) -> bool {
    if slots.is_empty() && accounts.is_empty() {
        return true;
    }
    let expired = trie_warm_done.clone();
    ethrex_vm::backends::levm::spawn_warm_io_expiring(expired, move || {
        if trie_warm_done.load(Ordering::Acquire) {
            return;
        }
        let _ = storage.prefetch_trie_nodes_with_depth_ranges(
            &slots,
            &accounts,
            storage_depths,
            account_depths,
            Some(&trie_warm_done),
        );
    })
}

#[cfg(feature = "rayon")]
const MAX_SPECULATIVE_TRIE_FAILED_RETRIES: u32 = 2;
#[cfg(feature = "rayon")]
const MAX_SEEDED_HINT_REVALIDATIONS: u32 = 2;
#[cfg(feature = "rayon")]
const MAX_SPECULATIVE_TRIE_OVERLAP_REQUEUES: u32 = 2;
#[cfg(feature = "rayon")]
const MAX_SPECULATIVE_TRIE_COMMIT_REPLAYS: u32 = 2;
#[cfg(feature = "rayon")]
const MAX_SPECULATIVE_TRIE_COMMIT_WAKEUPS: u32 = 8;
#[cfg(feature = "rayon")]
const MAX_SPECULATIVE_TRIE_ENQUEUE_RETRIES: u32 = 4;
#[cfg(feature = "rayon")]
const MAX_SPECULATIVE_RETRY_TIMER_ENTRIES: usize = 64;

#[cfg(feature = "rayon")]
struct SeededTrieHintsState {
    /// Weak reference so queued `warm-bg` closures and commit watchers never retain dirty-key
    /// summaries past the block's execution lifetime. Strong ownership lives in the block-scoped
    /// execution frame.
    hints: std::sync::Weak<Vec<Arc<ethrex_vm::backends::levm::PrewarmDirtyKeys>>>,
    coinbase: Address,
    collected_gen: u64,
    revalidations: u32,
}

#[cfg(feature = "rayon")]
#[derive(Default)]
struct SpeculativeTrieBatchState {
    /// Monotonic block-wide admission sets capping total distinct keys submitted for I/O per
    /// block (`MAX_SPECULATIVE_TRIE_SLOTS` / `MAX_SPECULATIVE_TRIE_ACCOUNTS`). Capacity is
    /// released only for work rejected *before* dispatch (`enqueued == false`), never after I/O
    /// has been issued.
    /// Seeded: contracts control raw storage slot keys.
    admitted_slots: SeededHashSet<(Address, H256)>,
    admitted_accounts: SeededHashSet<Address>,
    /// Generation-local coverage of keys whose sweep completed cleanly at `warmed_commit_gen`.
    warmed_slots: SeededHashSet<(Address, H256)>,
    warmed_accounts: SeededHashSet<Address>,
    warmed_commit_gen: Option<u64>,
    /// Deduplicated keys queued to be swept by the single `warm-bg` dispatcher, split into
    /// disjoint sets for:
    /// - fresh admissions (`pending_fresh_*`) that have never been popped for I/O yet, so
    ///   `discard_pending` can release pre-dispatch capacity and `has_fresh_pending_ready` /
    ///   post-cap fresh draining stay O(1) / O(|fresh|) without scanning preserved replay keys;
    /// - previously dispatched replay/retry/overlap keys (`pending_replay_*`), whose admission
    ///   capacity stays monotonic and which never hitchhike after retry exhaustion.
    pending_fresh_slots: SeededHashSet<(Address, H256)>,
    pending_fresh_accounts: SeededHashSet<Address>,
    pending_replay_slots: SeededHashSet<(Address, H256)>,
    pending_replay_accounts: SeededHashSet<Address>,
    /// Keys currently being swept by the single `warm-bg` dispatcher.
    in_flight_slots: SeededHashSet<(Address, H256)>,
    in_flight_accounts: SeededHashSet<Address>,
    /// Prewarm-seeded dirty-key hints retained via `Weak` so the async dispatcher can revalidate
    /// if a trie commit advances while queued or overlaps a sweep.
    seeded_hints: Option<SeededTrieHintsState>,
    flush_requested: bool,
    /// Separate explicit-flush flag for fresh producer keys (`value == true` in `pending_*`) so
    /// an earlier preserved retry's `flush_requested = true` can never make a single sub-threshold
    /// fresh key bypass `MAX_SPECULATIVE_TRIE_ENQUEUE_RETRIES`.
    fresh_flush_requested: bool,
    worker_scheduled: bool,
    /// Bounded count of automatic retries of failed in-flight sweeps (independent of duplicate
    /// producer submissions, so saturated batches still retry on transient failure).
    failed_retries: u32,
    /// Bounded count of automatic requeues when a sweep overlaps a trie commit.
    overlap_requeues: u32,
    /// Bounded count of distinct trie commits that may directly requeue warmed keys for replay
    /// (independent of first-admission budget so saturated blocks still replay after a commit).
    commit_replays: u32,
    /// Commit epoch (`gen_now.div_ceil(2)`) of the most recent commit-replay charge so a single
    /// commit's odd/even transition can never consume two replay allowances.
    last_replay_commit_epoch: Option<u64>,
    /// Bounded count of backoff re-enqueue attempts after warm-I/O queue saturation preserves
    /// previously dispatched replay/retry keys or pending seeded-hint revalidation.
    enqueue_retries: u32,
    /// True once a backoff retry attempt has been charged (`enqueue_retries += 1`) until the
    /// dispatcher either consumes the reserved retryable work or queue rejection discards the
    /// attempt. Keeping this in shared state preserves the final retry reservation across an
    /// intervening odd-generation trie commit deferral.
    retry_dispatch_reserved: bool,
    enqueue_retry_scheduled: bool,
    /// Earliest instant at which a queue-saturated batch may attempt dispatch again so producers,
    /// commit listeners, and retry timers all honor the same backoff deadline.
    retry_not_before: Option<Instant>,
    /// Monotonic block-scoped count of commit-triggered dispatches so a commit storm cannot cause
    /// unbounded re-sweeps within a single block.
    commit_wakeups: u32,
}

#[cfg(feature = "rayon")]
impl SpeculativeTrieBatchState {
    fn invalidate_stale_warmed(&mut self, gen_now: u64) {
        if self.warmed_commit_gen.is_some_and(|g| g != gen_now) {
            let commit_epoch = gen_now.div_ceil(2);
            let same_commit = self.last_replay_commit_epoch == Some(commit_epoch);
            if (!self.warmed_slots.is_empty() || !self.warmed_accounts.is_empty())
                && (same_commit || self.commit_replays < MAX_SPECULATIVE_TRIE_COMMIT_REPLAYS)
            {
                if !same_commit {
                    self.commit_replays = self.commit_replays.saturating_add(1);
                    self.last_replay_commit_epoch = Some(commit_epoch);
                }
                let slots = std::mem::take(&mut self.warmed_slots);
                let accounts = std::mem::take(&mut self.warmed_accounts);
                for slot in slots {
                    if !self.in_flight_slots.contains(&slot) {
                        self.pending_fresh_slots.remove(&slot);
                        self.pending_replay_slots.insert(slot);
                    }
                }
                for account in accounts {
                    if !self.in_flight_accounts.contains(&account) {
                        self.pending_fresh_accounts.remove(&account);
                        self.pending_replay_accounts.insert(account);
                    }
                }
                if self.has_any_pending() {
                    self.flush_requested = true;
                }
            } else {
                self.warmed_slots.clear();
                self.warmed_accounts.clear();
            }
            self.warmed_commit_gen = None;
        }
    }

    fn has_any_pending(&self) -> bool {
        !self.pending_fresh_slots.is_empty()
            || !self.pending_fresh_accounts.is_empty()
            || !self.pending_replay_slots.is_empty()
            || !self.pending_replay_accounts.is_empty()
    }

    fn has_pending_ready(&self) -> bool {
        self.has_any_pending()
            && (self.flush_requested
                || self.pending_fresh_slots.len() + self.pending_replay_slots.len()
                    >= SPECULATIVE_TRIE_CHUNK_SLOTS
                || self.pending_fresh_accounts.len() + self.pending_replay_accounts.len()
                    >= SPECULATIVE_TRIE_CHUNK_ACCOUNTS)
    }

    fn has_seeded_revalidation(&self, gen_now: u64) -> bool {
        (self.admitted_slots.len() < MAX_SPECULATIVE_TRIE_SLOTS
            || self.admitted_accounts.len() < MAX_SPECULATIVE_TRIE_ACCOUNTS)
            && self.seeded_hints.as_ref().is_some_and(|h| {
                h.revalidations < MAX_SEEDED_HINT_REVALIDATIONS
                    && gen_now != h.collected_gen
                    && h.hints.strong_count() > 0
            })
    }

    /// True iff work is ready to execute immediately on `warm-bg` (requires a quiescent even
    /// commit generation so sweeps are not launched into an active RocksDB trie commit).
    fn has_ready_batch_at(&self, gen_now: u64) -> bool {
        gen_now.is_multiple_of(2)
            && (self.has_pending_ready() || self.has_seeded_revalidation(gen_now))
    }

    /// True iff ready or revalidation work is waiting for an active (odd) trie commit to finish.
    #[cfg(test)]
    fn has_deferred_work_for_odd_gen(&self, gen_now: u64) -> bool {
        !gen_now.is_multiple_of(2)
            && (self.has_pending_ready() || self.has_seeded_revalidation(gen_now))
    }

    /// True iff any previously dispatched replay/retry keys remain pending after queue saturation.
    fn has_preserved_replay_pending(&self) -> bool {
        !self.pending_replay_slots.is_empty() || !self.pending_replay_accounts.is_empty()
    }

    /// True iff fresh producer keys alone satisfy a ready batch threshold (independent of
    /// preserved retry keys or preserved `flush_requested`). O(1) under the batch mutex.
    fn has_fresh_pending_ready(&self) -> bool {
        let fresh_slots = self.pending_fresh_slots.len();
        let fresh_accounts = self.pending_fresh_accounts.len();
        if fresh_slots == 0 && fresh_accounts == 0 {
            return false;
        }
        self.fresh_flush_requested
            || fresh_slots >= SPECULATIVE_TRIE_CHUNK_SLOTS
            || fresh_accounts >= SPECULATIVE_TRIE_CHUNK_ACCOUNTS
    }

    /// True iff queue-rejected replay work or commit-triggered seeded-hint revalidation remains
    /// eligible for bounded backoff retry.
    fn has_retryable_work(&self, gen_now: u64) -> bool {
        self.has_preserved_replay_pending() || self.has_seeded_revalidation(gen_now)
    }

    /// True iff preserved replay/retry work and seeded-hint revalidation are currently permitted
    /// to dispatch (either under the retry cap or carrying an unconsumed final retry reservation).
    fn allows_retryable_dispatch(&self) -> bool {
        self.enqueue_retries < MAX_SPECULATIVE_TRIE_ENQUEUE_RETRIES || self.retry_dispatch_reserved
    }

    /// Shared dispatch eligibility predicate enforced by producers, watchers, retry timers, and
    /// shutdown handoff so none can bypass enqueue backoff or the bounded retry cap.
    fn can_dispatch_now(&self, gen_now: u64, now: Instant) -> bool {
        if self.worker_scheduled || !self.has_ready_batch_at(gen_now) {
            return false;
        }
        if self.enqueue_retry_scheduled
            || self.retry_not_before.is_some_and(|deadline| now < deadline)
        {
            return false;
        }
        if !self.allows_retryable_dispatch() {
            return self.has_fresh_pending_ready();
        }
        true
    }

    /// Decides whether to launch the `warm-bg` dispatcher while already holding the batch lock so
    /// sub-threshold producer batches never reacquire the lock or clone `Store`/`Arc` handles.
    fn take_dispatch_action(&mut self, gen_now: u64) -> bool {
        self.take_dispatch_action_at(gen_now, Instant::now())
    }

    fn take_dispatch_action_at(&mut self, gen_now: u64, now: Instant) -> bool {
        self.invalidate_stale_warmed(gen_now);
        if self.can_dispatch_now(gen_now, now) {
            if self.retry_not_before.take().is_some() && self.has_retryable_work(gen_now) {
                self.enqueue_retries = self.enqueue_retries.saturating_add(1);
                self.retry_dispatch_reserved = true;
            }
            self.worker_scheduled = true;
            true
        } else {
            false
        }
    }

    fn clear_for_shutdown(&mut self) {
        self.pending_fresh_slots.clear();
        self.pending_fresh_accounts.clear();
        self.pending_replay_slots.clear();
        self.pending_replay_accounts.clear();
        self.in_flight_slots.clear();
        self.in_flight_accounts.clear();
        self.seeded_hints = None;
        self.flush_requested = false;
        self.fresh_flush_requested = false;
        self.retry_dispatch_reserved = false;
        self.worker_scheduled = false;
    }

    /// Discards unscheduled fresh admissions (releasing distinct-key capacity only for work that
    /// was never dispatched for I/O) while preserving previously dispatched replay/retry keys
    /// (`pending_replay_*`) so queue saturation never permanently drops replay work.
    /// Returns `true` iff previously dispatched replay/retry keys remain pending.
    fn discard_pending(&mut self, budget: &SpeculativeTrieBatchBudget) -> bool {
        for slot in std::mem::take(&mut self.pending_fresh_slots) {
            if !self.warmed_slots.contains(&slot) && !self.in_flight_slots.contains(&slot) {
                self.admitted_slots.remove(&slot);
            }
        }
        for account in std::mem::take(&mut self.pending_fresh_accounts) {
            if !self.warmed_accounts.contains(&account)
                && !self.in_flight_accounts.contains(&account)
            {
                self.admitted_accounts.remove(&account);
            }
        }
        self.in_flight_slots.clear();
        self.in_flight_accounts.clear();
        let has_preserved = self.has_preserved_replay_pending();
        self.flush_requested = has_preserved;
        self.fresh_flush_requested = false;
        self.retry_dispatch_reserved = false;
        self.worker_scheduled = false;
        budget.sync_from_seen(self.admitted_slots.len(), self.admitted_accounts.len());
        has_preserved
    }

    /// Records the result of an in-flight sweep.
    /// - Clean completion at an unchanged quiescent generation stamps generation-local coverage.
    /// - Commit overlap requeues the batch automatically under `MAX_SPECULATIVE_TRIE_OVERLAP_REQUEUES`.
    /// - Transient non-overlap failure retries the failed batch automatically under
    ///   `MAX_SPECULATIVE_TRIE_FAILED_RETRIES` (independent of duplicate submissions, so
    ///   saturated batches still retry) without reopening block-wide distinct-key admission caps.
    #[allow(clippy::too_many_arguments)]
    fn finish_sweep(
        &mut self,
        flush_slots: &[(Address, H256)],
        flush_accounts: &[Address],
        outcome_completed: bool,
        gen_before: u64,
        gen_after: u64,
        trie_warm_done: bool,
    ) -> bool {
        self.in_flight_slots.clear();
        self.in_flight_accounts.clear();

        let commit_overlapped = !gen_before.is_multiple_of(2) || gen_before != gen_after;
        let completed = outcome_completed && !commit_overlapped;
        if completed {
            self.invalidate_stale_warmed(gen_before);
            self.warmed_commit_gen = Some(gen_before);
            self.warmed_slots.extend(flush_slots.iter().copied());
            self.warmed_accounts.extend(flush_accounts.iter().copied());
            return false;
        }
        if trie_warm_done {
            return false;
        }
        self.invalidate_stale_warmed(gen_after);
        if commit_overlapped && self.overlap_requeues < MAX_SPECULATIVE_TRIE_OVERLAP_REQUEUES {
            self.overlap_requeues = self.overlap_requeues.saturating_add(1);
            for &slot in flush_slots {
                self.pending_fresh_slots.remove(&slot);
                self.pending_replay_slots.insert(slot);
            }
            for &account in flush_accounts {
                self.pending_fresh_accounts.remove(&account);
                self.pending_replay_accounts.insert(account);
            }
            if self.has_any_pending() {
                self.flush_requested = true;
                return true;
            }
            return false;
        }
        if !commit_overlapped && self.failed_retries < MAX_SPECULATIVE_TRIE_FAILED_RETRIES {
            self.failed_retries = self.failed_retries.saturating_add(1);
            for &slot in flush_slots {
                self.pending_fresh_slots.remove(&slot);
                self.pending_replay_slots.insert(slot);
            }
            for &account in flush_accounts {
                self.pending_fresh_accounts.remove(&account);
                self.pending_replay_accounts.insert(account);
            }
            if self.has_any_pending() {
                self.flush_requested = true;
                return true;
            }
        }
        false
    }
}

#[cfg(feature = "rayon")]
struct ScheduledRetryEntry {
    deadline: Instant,
    seq: u64,
    callback: Box<dyn FnOnce() + Send>,
}

#[cfg(feature = "rayon")]
impl PartialEq for ScheduledRetryEntry {
    fn eq(&self, other: &Self) -> bool {
        self.deadline == other.deadline && self.seq == other.seq
    }
}

#[cfg(feature = "rayon")]
impl Eq for ScheduledRetryEntry {}

#[cfg(feature = "rayon")]
impl PartialOrd for ScheduledRetryEntry {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

#[cfg(feature = "rayon")]
impl Ord for ScheduledRetryEntry {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        // Reverse order for min-heap via `BinaryHeap`.
        other
            .deadline
            .cmp(&self.deadline)
            .then_with(|| other.seq.cmp(&self.seq))
    }
}

#[cfg(feature = "rayon")]
struct SpeculativeRetrySchedulerState {
    next_seq: u64,
    heap: std::collections::BinaryHeap<ScheduledRetryEntry>,
}

/// Process-wide lazy timer thread used ONLY on rare `warm-bg` queue saturation to fire bounded
/// retry callbacks without spawning a thread per retry or depending on a Tokio timer driver.
/// Sleeps indefinitely on its `Condvar` (zero wakeups) when no retry is scheduled.
#[cfg(feature = "rayon")]
struct SpeculativeRetryScheduler {
    state: Arc<(
        std::sync::Mutex<SpeculativeRetrySchedulerState>,
        std::sync::Condvar,
    )>,
}

#[cfg(feature = "rayon")]
impl SpeculativeRetryScheduler {
    fn global() -> Option<&'static Self> {
        static SCHEDULER: OnceLock<Option<SpeculativeRetryScheduler>> = OnceLock::new();
        SCHEDULER
            .get_or_init(|| {
                let state = Arc::new((
                    std::sync::Mutex::new(SpeculativeRetrySchedulerState {
                        next_seq: 0,
                        heap: std::collections::BinaryHeap::new(),
                    }),
                    std::sync::Condvar::new(),
                ));
                let worker_state = Arc::clone(&state);
                std::thread::Builder::new()
                    .name("spec-trie-retry".to_string())
                    .spawn(move || {
                        let (lock, cv) = &*worker_state;
                        loop {
                            let due_callbacks = {
                                let mut guard = lock
                                    .lock()
                                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                                loop {
                                    let Some(next_deadline) =
                                        guard.heap.peek().map(|entry| entry.deadline)
                                    else {
                                        guard = cv
                                            .wait(guard)
                                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                                        continue;
                                    };
                                    let now = Instant::now();
                                    if now >= next_deadline {
                                        let mut ready = Vec::new();
                                        while let Some(top) = guard.heap.peek() {
                                            if top.deadline <= now {
                                                ready.push(
                                                    guard
                                                        .heap
                                                        .pop()
                                                        .expect("peeked entry")
                                                        .callback,
                                                );
                                            } else {
                                                break;
                                            }
                                        }
                                        break ready;
                                    }
                                    let (next_guard, _) = cv
                                        .wait_timeout(guard, next_deadline - now)
                                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                                    guard = next_guard;
                                }
                            };
                            for cb in due_callbacks {
                                let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(cb));
                            }
                        }
                    })
                    .ok()
                    .map(|_| SpeculativeRetryScheduler { state })
            })
            .as_ref()
    }

    fn schedule(&self, deadline: Instant, callback: impl FnOnce() + Send + 'static) -> bool {
        let (lock, cv) = &*self.state;
        let mut guard = lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if guard.heap.len() >= MAX_SPECULATIVE_RETRY_TIMER_ENTRIES {
            return false;
        }
        let seq = guard.next_seq;
        guard.next_seq = guard.next_seq.wrapping_add(1);
        let notify = guard.heap.peek().is_none_or(|top| deadline < top.deadline);
        guard.heap.push(ScheduledRetryEntry {
            deadline,
            seq,
            callback: Box::new(callback),
        });
        if notify {
            cv.notify_one();
        }
        true
    }
}

/// Shared cancellation token and RAII commit-listener registration for one block's speculative
/// trie-path warming. Dropping [`TrieWarmDoneGuard`] sets `done = true` and immediately drops
/// the store's [`ethrex_storage::TrieCommitListenerGuard`], unregistering the per-block callback
/// with zero polling threads or Tokio tasks.
#[cfg(feature = "rayon")]
struct TrieWarmControl {
    done: Arc<AtomicBool>,
    commit_listener: std::sync::Mutex<Option<ethrex_storage::TrieCommitListenerGuard>>,
}

#[cfg(feature = "rayon")]
impl TrieWarmControl {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            done: Arc::new(AtomicBool::new(false)),
            commit_listener: std::sync::Mutex::new(None),
        })
    }

    fn cancel(&self) {
        self.done.store(true, Ordering::Release);
        if let Ok(mut guard) = self.commit_listener.lock() {
            let _ = guard.take();
        }
    }

    fn install_listener(&self, listener: ethrex_storage::TrieCommitListenerGuard) {
        if self.done.load(Ordering::Acquire) {
            return;
        }
        if let Ok(mut guard) = self.commit_listener.lock() {
            if self.done.load(Ordering::Acquire) {
                return;
            }
            *guard = Some(listener);
        }
    }
}

#[cfg(feature = "rayon")]
struct TrieWarmDoneGuard(Arc<TrieWarmControl>);

#[cfg(feature = "rayon")]
impl Drop for TrieWarmDoneGuard {
    fn drop(&mut self) {
        self.0.cancel();
    }
}

#[cfg(feature = "rayon")]
struct SpeculativeTrieBatchBudget {
    remaining_slots: std::sync::atomic::AtomicUsize,
    remaining_accounts: std::sync::atomic::AtomicUsize,
}

#[cfg(feature = "rayon")]
impl SpeculativeTrieBatchBudget {
    fn new() -> Self {
        Self {
            remaining_slots: std::sync::atomic::AtomicUsize::new(MAX_SPECULATIVE_TRIE_SLOTS),
            remaining_accounts: std::sync::atomic::AtomicUsize::new(MAX_SPECULATIVE_TRIE_ACCOUNTS),
        }
    }

    fn sync_from_seen(&self, seen_slots: usize, seen_accounts: usize) {
        self.remaining_slots.store(
            MAX_SPECULATIVE_TRIE_SLOTS.saturating_sub(seen_slots),
            Ordering::Release,
        );
        self.remaining_accounts.store(
            MAX_SPECULATIVE_TRIE_ACCOUNTS.saturating_sub(seen_accounts),
            Ordering::Release,
        );
    }
}

/// Per-block deduplicating and coalescing buffer for speculative trie-path prefetching.
/// Caps total keys per block and owns a single bounded `warm-bg` dispatcher loop that drains
/// pending keys directly from shared state (coalescing concurrent producers without mid-air
/// rejection races; when both warm-I/O queues are saturated, admission rejection explicitly
/// discards the pending batch and releases its deduplication claims and budget).
#[cfg(feature = "rayon")]
struct SpeculativeTrieBatch {
    state: Arc<std::sync::Mutex<SpeculativeTrieBatchState>>,
    budget: Arc<SpeculativeTrieBatchBudget>,
    storage: ethrex_storage::TriePrefetchHandle,
    trie_warm_done: Arc<AtomicBool>,
    /// Keeps the per-block [`TrieWarmControl`] alive for the lifetime of this batch (so direct
    /// unit tests without an outer [`TrieWarmDoneGuard`] keep the listener registered until drop
    /// and unregister automatically on drop without creating an `Arc` cycle).
    _control: Arc<TrieWarmControl>,
}

#[cfg(feature = "rayon")]
impl SpeculativeTrieBatch {
    fn new(storage: ethrex_storage::TriePrefetchHandle, control: Arc<TrieWarmControl>) -> Self {
        let state = Arc::new(std::sync::Mutex::new(SpeculativeTrieBatchState::default()));
        let budget = Arc::new(SpeculativeTrieBatchBudget::new());
        let trie_warm_done = Arc::clone(&control.done);
        if !trie_warm_done.load(Ordering::Acquire) {
            let shared_cb = Arc::clone(&state);
            let budget_cb = Arc::clone(&budget);
            let storage_cb = storage.clone();
            let done_cb = Arc::clone(&trie_warm_done);
            let wakeup_queued = Arc::new(AtomicBool::new(false));
            let wakeup_retries = Arc::new(std::sync::atomic::AtomicU32::new(0));
            let listener = storage.register_trie_commit_listener(move |commit_gen| {
                // Never acquire `SpeculativeTrieBatch`'s mutex or rehash keys on the persist
                // worker thread: odd generations (before disk write) return immediately, and
                // even generations (after disk write) coalesce at most one lightweight wakeup
                // task onto `warm-bg` (with bounded timer retry if both warm queues are full).
                if !commit_gen.is_multiple_of(2) || done_cb.load(Ordering::Acquire) {
                    return;
                }
                if wakeup_queued.swap(true, Ordering::AcqRel) {
                    return;
                }
                Self::enqueue_commit_wakeup(
                    Arc::clone(&shared_cb),
                    Arc::clone(&budget_cb),
                    storage_cb.clone(),
                    Arc::clone(&done_cb),
                    Arc::clone(&wakeup_queued),
                    Arc::clone(&wakeup_retries),
                );
            });
            control.install_listener(listener);
        }
        Self {
            state,
            budget,
            storage,
            trie_warm_done,
            _control: control,
        }
    }

    /// Enqueues a single coalesced commit-wakeup task onto `warm-bg` (caller MUST hold the
    /// `wakeup_queued` claim). If both `warm-bg` queues are transiently full, schedules a bounded
    /// exponential-backoff retry via [`SpeculativeRetryScheduler`] so a parked batch is not lost
    /// when no further producers or commits arrive.
    fn enqueue_commit_wakeup(
        shared: Arc<std::sync::Mutex<SpeculativeTrieBatchState>>,
        budget: Arc<SpeculativeTrieBatchBudget>,
        storage: ethrex_storage::TriePrefetchHandle,
        done: Arc<AtomicBool>,
        wakeup_queued: Arc<AtomicBool>,
        wakeup_retries: Arc<std::sync::atomic::AtomicU32>,
    ) {
        struct ClearWakeupFlag(Arc<AtomicBool>);
        impl Drop for ClearWakeupFlag {
            fn drop(&mut self) {
                self.0.store(false, Ordering::Release);
            }
        }
        let clear_flag = ClearWakeupFlag(Arc::clone(&wakeup_queued));
        let shared_bg = Arc::clone(&shared);
        let budget_bg = Arc::clone(&budget);
        let storage_bg = storage.clone();
        let done_bg = Arc::clone(&done);
        let enqueued = ethrex_vm::backends::levm::spawn_warm_io_expiring_retriable(
            Arc::clone(&done),
            move || {
                // Release the coalescing flag once BEFORE locking `shared_bg` so a newer commit
                // finishing while we inspect state can still schedule a follow-up wakeup without
                // clobbering it when this task finishes.
                drop(clear_flag);
                if done_bg.load(Ordering::Acquire) {
                    return;
                }
                let run_now = {
                    let Ok(mut st) = shared_bg.lock() else {
                        return;
                    };
                    let gen_now = storage_bg.trie_commit_generation();
                    st.invalidate_stale_warmed(gen_now);
                    let now = Instant::now();
                    if st.can_dispatch_now(gen_now, now)
                        && st.commit_wakeups < MAX_SPECULATIVE_TRIE_COMMIT_WAKEUPS
                    {
                        st.commit_wakeups = st.commit_wakeups.saturating_add(1);
                        if st.retry_not_before.take().is_some() && st.has_retryable_work(gen_now) {
                            st.enqueue_retries = st.enqueue_retries.saturating_add(1);
                            st.retry_dispatch_reserved = true;
                        }
                        st.worker_scheduled = true;
                        true
                    } else {
                        false
                    }
                };
                if run_now {
                    Self::run_dispatcher_loop(shared_bg, budget_bg, storage_bg, done_bg);
                }
            },
        );
        if !enqueued && !done.load(Ordering::Acquire) {
            // The rejected closure was dropped above, releasing `wakeup_queued`. Arm at most one
            // bounded backoff retry via `SpeculativeRetryScheduler` without touching `shared` on
            // the persist worker thread.
            let attempt = wakeup_retries.fetch_add(1, Ordering::AcqRel);
            if attempt < MAX_SPECULATIVE_TRIE_ENQUEUE_RETRIES
                && !wakeup_queued.swap(true, Ordering::AcqRel)
            {
                let timer_clear = ClearWakeupFlag(Arc::clone(&wakeup_queued));
                let delay = Duration::from_millis(1u64 << attempt.min(3));
                let _ = SpeculativeRetryScheduler::global().is_some_and(|scheduler| {
                    scheduler.schedule(Instant::now() + delay, move || {
                        drop(timer_clear);
                        if done.load(Ordering::Acquire) {
                            return;
                        }
                        if !wakeup_queued.swap(true, Ordering::AcqRel) {
                            Self::enqueue_commit_wakeup(
                                shared,
                                budget,
                                storage,
                                done,
                                wakeup_queued,
                                wakeup_retries,
                            );
                        }
                    })
                });
            }
        }
    }

    fn record(&self, slots: Vec<(Address, H256)>, accounts: Vec<Address>) {
        self.record_inner(slots, accounts, false);
    }

    /// Deduplicates, caps, and immediately dispatches unwarmed trie keys from prewarm-seeded
    /// transactions using the in-block `3..=8` depth bounds for both storage and account tries
    /// (keeping full `0..=8` shallow-storage probing exclusively in the 12s idle-slot prewarmer),
    /// while retaining a weak reference to the seeded hints and collection generation so the async
    /// dispatcher can revalidate if a trie commit advances while queued or overlaps a sweep
    /// without retaining dirty-key summaries past block completion.
    fn record_and_flush_seeded_with_hints(
        &self,
        slots: Vec<(Address, H256)>,
        accounts: Vec<Address>,
        hints: std::sync::Weak<Vec<Arc<ethrex_vm::backends::levm::PrewarmDirtyKeys>>>,
        coinbase: Address,
        collected_gen: u64,
    ) {
        if self.trie_warm_done.load(Ordering::Acquire) {
            return;
        }
        let spawn_dispatcher = {
            let Ok(mut state) = self.state.lock() else {
                return;
            };
            let gen_now = self.storage.trie_commit_generation();
            state.seeded_hints = Some(SeededTrieHintsState {
                hints,
                coinbase,
                collected_gen,
                revalidations: 0,
            });
            Self::insert_keys_locked(&mut state, slots, accounts, true, gen_now, &self.budget);
            state.take_dispatch_action(gen_now)
        };
        if spawn_dispatcher {
            self.launch_dispatcher();
        }
    }

    fn insert_keys_locked(
        state: &mut SpeculativeTrieBatchState,
        slots: Vec<(Address, H256)>,
        accounts: Vec<Address>,
        force_flush: bool,
        gen_now: u64,
        budget: &SpeculativeTrieBatchBudget,
    ) {
        state.invalidate_stale_warmed(gen_now);
        for slot in slots {
            if state.admitted_slots.len() >= MAX_SPECULATIVE_TRIE_SLOTS {
                break;
            }
            if state.admitted_slots.insert(slot) {
                state.pending_fresh_slots.insert(slot);
            }
        }
        for account in accounts {
            if state.admitted_accounts.len() >= MAX_SPECULATIVE_TRIE_ACCOUNTS {
                break;
            }
            if state.admitted_accounts.insert(account) {
                state.pending_fresh_accounts.insert(account);
            }
        }
        budget.sync_from_seen(state.admitted_slots.len(), state.admitted_accounts.len());
        if force_flush && state.has_any_pending() {
            state.flush_requested = true;
            if !state.pending_fresh_slots.is_empty() || !state.pending_fresh_accounts.is_empty() {
                state.fresh_flush_requested = true;
            }
        }
    }

    fn record_inner(&self, slots: Vec<(Address, H256)>, accounts: Vec<Address>, force_flush: bool) {
        if (slots.is_empty() && accounts.is_empty()) || self.trie_warm_done.load(Ordering::Acquire)
        {
            return;
        }
        let spawn_dispatcher = {
            let Ok(mut state) = self.state.lock() else {
                return;
            };
            let gen_now = self.storage.trie_commit_generation();
            Self::insert_keys_locked(
                &mut state,
                slots,
                accounts,
                force_flush,
                gen_now,
                &self.budget,
            );
            state.take_dispatch_action(gen_now)
        };
        if spawn_dispatcher {
            self.launch_dispatcher();
        }
    }

    fn flush_remaining(&self) {
        if self.trie_warm_done.load(Ordering::Acquire) {
            return;
        }
        let spawn_dispatcher = {
            let Ok(mut state) = self.state.lock() else {
                return;
            };
            if state.has_any_pending() {
                state.flush_requested = true;
                if !state.pending_fresh_slots.is_empty() || !state.pending_fresh_accounts.is_empty()
                {
                    state.fresh_flush_requested = true;
                }
            }
            let gen_now = self.storage.trie_commit_generation();
            state.take_dispatch_action(gen_now)
        };
        if spawn_dispatcher {
            self.launch_dispatcher();
        }
    }

    fn run_dispatcher_loop(
        shared: Arc<std::sync::Mutex<SpeculativeTrieBatchState>>,
        budget: Arc<SpeculativeTrieBatchBudget>,
        storage: ethrex_storage::TriePrefetchHandle,
        trie_warm_done: Arc<AtomicBool>,
    ) {
        struct ResetWorkerGuard {
            shared: Arc<std::sync::Mutex<SpeculativeTrieBatchState>>,
            budget: Arc<SpeculativeTrieBatchBudget>,
            active: bool,
        }
        impl Drop for ResetWorkerGuard {
            fn drop(&mut self) {
                if self.active
                    && let Ok(mut state) = self.shared.lock()
                {
                    let _ = state.discard_pending(&self.budget);
                }
            }
        }
        let mut guard = ResetWorkerGuard {
            shared: Arc::clone(&shared),
            budget: Arc::clone(&budget),
            active: true,
        };
        let mut admitted_retry_sweep = false;
        loop {
            if trie_warm_done.load(Ordering::Acquire) {
                if let Ok(mut state) = shared.lock() {
                    state.clear_for_shutdown();
                    guard.active = false;
                }
                return;
            }
            type SeededHintsArc = Arc<Vec<Arc<ethrex_vm::backends::levm::PrewarmDirtyKeys>>>;
            struct RevalJob {
                hints: SeededHintsArc,
                coinbase: Address,
                collect_budget: (usize, usize),
                exclude_slots: Option<SeededHashSet<(Address, H256)>>,
                exclude_accounts: Option<SeededHashSet<Address>>,
            }
            enum RevalStep {
                Exit,
                RunReval(Option<RevalJob>),
            }
            let step = {
                let Ok(mut state) = shared.lock() else {
                    return;
                };
                let gen_before_reval = storage.trie_commit_generation();
                state.invalidate_stale_warmed(gen_before_reval);
                let allow_retryable = state.allows_retryable_dispatch() || admitted_retry_sweep;
                let ready = if allow_retryable {
                    state.has_ready_batch_at(gen_before_reval)
                } else {
                    gen_before_reval.is_multiple_of(2) && state.has_fresh_pending_ready()
                };
                if !ready {
                    // Never hold a `warm-bg` I/O worker slot while waiting on commit transitions:
                    // release `worker_scheduled` immediately; the store's event-driven commit
                    // listener will re-dispatch on the next even gen. Note:
                    // `retry_dispatch_reserved` is deliberately preserved (or restored if an
                    // already-admitted retry was overlap-requeued) on odd generations so the
                    // final reserved retry survives commit deferral.
                    if gen_before_reval.is_multiple_of(2) {
                        state.retry_dispatch_reserved = false;
                    } else if admitted_retry_sweep {
                        state.retry_dispatch_reserved = true;
                    }
                    state.worker_scheduled = false;
                    guard.active = false;
                    RevalStep::Exit
                } else if !allow_retryable {
                    RevalStep::RunReval(None)
                } else {
                    // `invalidate_stale_warmed` already queued any invalidated replays directly
                    // into `pending_*` independently of first-admission budget, so
                    // `collect_unwarmed_trie_keys` only runs for classes with remaining
                    // first-admission room.
                    let mut drop_hints = false;
                    let collect_budget = (
                        MAX_SPECULATIVE_TRIE_SLOTS.saturating_sub(state.admitted_slots.len()),
                        MAX_SPECULATIVE_TRIE_ACCOUNTS.saturating_sub(state.admitted_accounts.len()),
                    );
                    let reval = if collect_budget.0 == 0 && collect_budget.1 == 0 {
                        // First-admission budget is monotonically full for this block; drop
                        // `seeded_hints` without scanning or charging a retry.
                        drop_hints = true;
                        None
                    } else {
                        let state_ref = &mut *state;
                        let admitted_slots = &state_ref.admitted_slots;
                        let admitted_accounts = &state_ref.admitted_accounts;
                        state_ref
                            .seeded_hints
                            .as_mut()
                            .filter(|h| {
                                h.revalidations < MAX_SEEDED_HINT_REVALIDATIONS
                                    && gen_before_reval != h.collected_gen
                            })
                            .and_then(|h| match h.hints.upgrade() {
                                Some(hints_arc) => {
                                    h.revalidations = h.revalidations.saturating_add(1);
                                    h.collected_gen = gen_before_reval;
                                    if h.revalidations >= MAX_SEEDED_HINT_REVALIDATIONS {
                                        drop_hints = true;
                                    }
                                    let exclude_slots =
                                        (collect_budget.0 > 0).then(|| admitted_slots.clone());
                                    let exclude_accounts =
                                        (collect_budget.1 > 0).then(|| admitted_accounts.clone());
                                    Some(RevalJob {
                                        hints: hints_arc,
                                        coinbase: h.coinbase,
                                        collect_budget,
                                        exclude_slots,
                                        exclude_accounts,
                                    })
                                }
                                None => {
                                    drop_hints = true;
                                    None
                                }
                            })
                    };
                    if drop_hints {
                        state.seeded_hints = None;
                    }
                    RevalStep::RunReval(reval)
                }
            };
            let reval_job = match step {
                RevalStep::Exit => return,
                RevalStep::RunReval(job) => job,
            };
            if let Some(RevalJob {
                hints,
                coinbase,
                collect_budget,
                exclude_slots,
                exclude_accounts,
            }) = reval_job
                && !trie_warm_done.load(Ordering::Acquire)
                && (collect_budget.0 > 0 || collect_budget.1 > 0)
            {
                let (reval_slots, reval_accounts) =
                    ethrex_vm::backends::levm::PrewarmDirtyKeys::collect_unwarmed_trie_keys_excluding(
                        &hints,
                        coinbase,
                        u64::MAX,
                        exclude_slots.as_ref(),
                        exclude_accounts.as_ref(),
                        &|| collect_budget,
                        &|| trie_warm_done.load(Ordering::Acquire),
                    );
                drop(hints);
                if (!reval_slots.is_empty() || !reval_accounts.is_empty())
                    && !trie_warm_done.load(Ordering::Acquire)
                    && let Ok(mut state) = shared.lock()
                {
                    let gen_insert = storage.trie_commit_generation();
                    Self::insert_keys_locked(
                        &mut state,
                        reval_slots,
                        reval_accounts,
                        true,
                        gen_insert,
                        &budget,
                    );
                }
            }
            if trie_warm_done.load(Ordering::Acquire) {
                if let Ok(mut state) = shared.lock() {
                    state.clear_for_shutdown();
                    guard.active = false;
                }
                return;
            }
            enum PopResult {
                Continue,
                Exit,
                Sweep(u64, Vec<(Address, H256)>, Vec<Address>),
            }
            let pop = {
                let Ok(mut state) = shared.lock() else {
                    return;
                };
                let gen_before = storage.trie_commit_generation();
                state.invalidate_stale_warmed(gen_before);
                let retries_exhausted = !state.allows_retryable_dispatch() && !admitted_retry_sweep;
                if !gen_before.is_multiple_of(2) {
                    if admitted_retry_sweep {
                        state.retry_dispatch_reserved = true;
                    }
                    state.worker_scheduled = false;
                    guard.active = false;
                    PopResult::Exit
                } else if !retries_exhausted && state.has_seeded_revalidation(gen_before) {
                    PopResult::Continue
                } else if retries_exhausted {
                    if !state.has_fresh_pending_ready() {
                        state.worker_scheduled = false;
                        guard.active = false;
                        PopResult::Exit
                    } else {
                        // Drain ONLY fresh producer keys once the enqueue retry cap has been
                        // exhausted so preserved retry work cannot hitchhike.
                        state.fresh_flush_requested = false;
                        let flush_slots: Vec<(Address, H256)> =
                            std::mem::take(&mut state.pending_fresh_slots)
                                .into_iter()
                                .collect();
                        let flush_accounts: Vec<Address> =
                            std::mem::take(&mut state.pending_fresh_accounts)
                                .into_iter()
                                .collect();
                        state.in_flight_slots.clear();
                        state.in_flight_accounts.clear();
                        state.in_flight_slots.extend(flush_slots.iter().copied());
                        state
                            .in_flight_accounts
                            .extend(flush_accounts.iter().copied());
                        PopResult::Sweep(gen_before, flush_slots, flush_accounts)
                    }
                } else if !state.has_ready_batch_at(gen_before) || !state.has_any_pending() {
                    state.retry_dispatch_reserved = false;
                    state.worker_scheduled = false;
                    guard.active = false;
                    PopResult::Exit
                } else {
                    state.flush_requested = false;
                    state.fresh_flush_requested = false;
                    if state.retry_dispatch_reserved {
                        admitted_retry_sweep = true;
                        state.retry_dispatch_reserved = false;
                    }
                    let flush_slots: Vec<(Address, H256)> =
                        std::mem::take(&mut state.pending_fresh_slots)
                            .into_iter()
                            .chain(std::mem::take(&mut state.pending_replay_slots))
                            .collect();
                    let flush_accounts: Vec<Address> =
                        std::mem::take(&mut state.pending_fresh_accounts)
                            .into_iter()
                            .chain(std::mem::take(&mut state.pending_replay_accounts))
                            .collect();
                    state.in_flight_slots.clear();
                    state.in_flight_accounts.clear();
                    state.in_flight_slots.extend(flush_slots.iter().copied());
                    state
                        .in_flight_accounts
                        .extend(flush_accounts.iter().copied());
                    PopResult::Sweep(gen_before, flush_slots, flush_accounts)
                }
            };
            let (gen_before, mut flush_slots, flush_accounts) = match pop {
                PopResult::Continue => continue,
                PopResult::Exit => return,
                PopResult::Sweep(g, s, a) => (g, s, a),
            };
            // Restore per-contract address locality after draining the hash map so
            // `prefetch_trie_nodes_with_depth_ranges_checked`'s `last_addr` cache hits across
            // consecutive slots for the same contract.
            if flush_slots.len() > 1 {
                flush_slots.sort_unstable_by_key(|(addr, _)| *addr);
            }
            let outcome = storage.prefetch_trie_nodes_with_depth_ranges_checked(
                &flush_slots,
                &flush_accounts,
                SPECULATIVE_TRIE_PREFETCH_MIN_DEPTH..=SPECULATIVE_TRIE_PREFETCH_MAX_DEPTH,
                SPECULATIVE_TRIE_PREFETCH_MIN_DEPTH..=SPECULATIVE_TRIE_PREFETCH_MAX_DEPTH,
                Some(&trie_warm_done),
                None,
            );
            let outcome_completed = matches!(outcome, Ok(o) if o.completed);
            let done = trie_warm_done.load(Ordering::Acquire);
            // Sample completion generation under the batch lock so a producer cannot observe a
            // commit and invalidate coverage before `finish_sweep` publishes a stale generation
            // stamp.
            if let Ok(mut state) = shared.lock() {
                let gen_after = storage.trie_commit_generation();
                let requeued = state.finish_sweep(
                    &flush_slots,
                    &flush_accounts,
                    outcome_completed,
                    gen_before,
                    gen_after,
                    done,
                );
                admitted_retry_sweep = admitted_retry_sweep && requeued;
            }
        }
    }

    fn launch_dispatcher(&self) {
        Self::spawn_dispatcher_from(
            Arc::clone(&self.state),
            Arc::clone(&self.budget),
            self.storage.clone(),
            Arc::clone(&self.trie_warm_done),
        );
    }

    /// Spawns the single bounded dispatcher loop on `warm-bg` (with bounded retry-lane admission
    /// if the primary best-effort queue is temporarily saturated). Pending keys remain owned by
    /// `shared` until popped by the dispatcher, avoiding concurrent flush/reinsertion races and
    /// coalescing concurrent producers into single sorted parallel `shard-read` sweeps.
    fn spawn_dispatcher_from(
        shared: Arc<std::sync::Mutex<SpeculativeTrieBatchState>>,
        budget: Arc<SpeculativeTrieBatchBudget>,
        storage: ethrex_storage::TriePrefetchHandle,
        trie_warm_done: Arc<AtomicBool>,
    ) {
        let shared_fallback = Arc::clone(&shared);
        let budget_fallback = Arc::clone(&budget);
        let storage_fallback = storage.clone();
        let done_fallback = Arc::clone(&trie_warm_done);
        let expired = Arc::clone(&trie_warm_done);
        let enqueued =
            ethrex_vm::backends::levm::spawn_warm_io_expiring_retriable(expired, move || {
                Self::run_dispatcher_loop(shared, budget, storage, trie_warm_done)
            });
        if !enqueued {
            let retry_deadline = {
                let Ok(mut state) = shared_fallback.lock() else {
                    return;
                };
                let has_preserved = state.discard_pending(&budget_fallback);
                let gen_now = storage_fallback.trie_commit_generation();
                let has_retryable = has_preserved || state.has_seeded_revalidation(gen_now);
                if has_retryable
                    && !done_fallback.load(Ordering::Acquire)
                    && state.enqueue_retries < MAX_SPECULATIVE_TRIE_ENQUEUE_RETRIES
                {
                    let now = Instant::now();
                    let delay = Duration::from_millis(1u64 << state.enqueue_retries.min(3));
                    let deadline = now + delay;
                    state.retry_not_before = Some(deadline);
                    if !state.enqueue_retry_scheduled {
                        state.enqueue_retry_scheduled = true;
                        Some(deadline)
                    } else {
                        None
                    }
                } else {
                    None
                }
            };
            if let Some(deadline) = retry_deadline {
                struct RetryFlagGuard {
                    shared: Arc<std::sync::Mutex<SpeculativeTrieBatchState>>,
                    cleared: bool,
                }
                impl Drop for RetryFlagGuard {
                    fn drop(&mut self) {
                        if !self.cleared
                            && let Ok(mut state) = self.shared.lock()
                        {
                            state.enqueue_retry_scheduled = false;
                        }
                    }
                }
                impl RetryFlagGuard {
                    fn disarm_locked(mut self, state: &mut SpeculativeTrieBatchState) {
                        state.enqueue_retry_scheduled = false;
                        self.cleared = true;
                    }
                }
                let flag_guard = RetryFlagGuard {
                    shared: Arc::clone(&shared_fallback),
                    cleared: false,
                };
                let scheduled = SpeculativeRetryScheduler::global().is_some_and(|scheduler| {
                    scheduler.schedule(deadline, move || {
                        if done_fallback.load(Ordering::Acquire) {
                            drop(flag_guard);
                            return;
                        }
                        let spawn_dispatcher = {
                            let Ok(mut state) = shared_fallback.lock() else {
                                drop(flag_guard);
                                return;
                            };
                            flag_guard.disarm_locked(&mut state);
                            // Keep `retry_not_before` pending as an elapsed deadline until a
                            // scheduling path actually claims dispatch, so waking during an odd
                            // commit generation cannot drop the retry charge before the commit
                            // listener dispatches.
                            if state.retry_not_before.is_some() {
                                state.retry_not_before = Some(Instant::now());
                            }
                            let gen_now = storage_fallback.trie_commit_generation();
                            state.take_dispatch_action(gen_now)
                        };
                        if spawn_dispatcher {
                            Self::spawn_dispatcher_from(
                                shared_fallback,
                                budget_fallback,
                                storage_fallback,
                                done_fallback,
                            );
                        }
                    })
                });
                if !scheduled {
                    // `flag_guard` dropped when closure was not scheduled (or scheduler unavailable),
                    // clearing `enqueue_retry_scheduled` automatically.
                }
            }
        }
    }
}

#[cfg(feature = "rayon")]
impl ethrex_vm::backends::levm::WarmWritesSink for SpeculativeTrieBatch {
    fn on_event(&self, event: ethrex_vm::backends::levm::WarmWritesEvent) {
        match event {
            ethrex_vm::backends::levm::WarmWritesEvent::Batch { slots, accounts } => {
                self.record(slots, accounts)
            }
            ethrex_vm::backends::levm::WarmWritesEvent::CapturedDirty(_) => {}
            ethrex_vm::backends::levm::WarmWritesEvent::Flush => self.flush_remaining(),
        }
    }

    fn remaining_budget(&self) -> (usize, usize) {
        if self.trie_warm_done.load(Ordering::Relaxed) {
            return (0, 0);
        }
        (
            self.budget.remaining_slots.load(Ordering::Relaxed),
            self.budget.remaining_accounts.load(Ordering::Relaxed),
        )
    }
}

/// Newtype around the prewarmer's cache-handoff slot so `Blockchain` can keep
/// deriving `Debug` (`dyn LevmDatabase` has no `Debug` impl).
///
/// Alongside the parent hash, the slot carries the fork the prewarmer warmed
/// under: the precompile cache maps `(address, calldata) -> (output, gas)`
/// with no fork in the key, and precompile gas/outputs change at forks
/// (e.g. EIP-7883). A missed slot across a fork activation would otherwise
/// hand post-fork execution pre-fork entries and reject a valid block.
#[derive(Default)]
pub(crate) struct PrewarmedCache(pub(crate) std::sync::Mutex<Option<PrewarmedEntry>>);

/// Contents of the handoff slot.
pub(crate) struct PrewarmedEntry {
    /// Parent block the cache was built on.
    pub(crate) parent_hash: H256,
    /// Fork the cache was warmed under.
    pub(crate) fork: Fork,
    pub(crate) cache: Arc<CachingDatabase>,
    /// The flat state view the prewarmer attached to `cache`, if any.
    pub(crate) flat_view: Option<Arc<FlatStateView>>,
    /// Trie-layer disk commit generation captured before `cache` served any reads, so
    /// merkleization only trusts live-read cache hits when no disk commit overlapped.
    pub(crate) commit_generation: u64,
    #[cfg(feature = "rayon")]
    pub(crate) prewarmed_txs: Arc<ethrex_vm::backends::levm::PrewarmedTxMap>,
}

impl std::fmt::Debug for PrewarmedCache {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let state = match self.0.lock() {
            Ok(slot) => slot.as_ref().map(|entry| (entry.parent_hash, entry.fork)),
            Err(_) => None,
        };
        f.debug_tuple("PrewarmedCache").field(&state).finish()
    }
}

/// RAII guard that clears [`Blockchain::reorg_in_progress`] on drop. Returned by
/// [`Blockchain::enter_reorg`]. Ensures the flag is reset on every exit path of
/// the apply pass, including panics that unwind through the guard.
pub struct ReorgGuard<'a> {
    blockchain: &'a Blockchain,
}

impl Drop for ReorgGuard<'_> {
    fn drop(&mut self) {
        self.blockchain.storage.set_journal_pruning_paused(false);
        self.blockchain
            .reorg_in_progress
            .store(false, Ordering::Release);
    }
}

/// Owned (`'static + Send`) variant of [`ReorgGuard`] returned by [`Blockchain::enter_reorg_owned`]
/// so deep-reorg commit paths can move the guard into [`ethrex_storage::FcuCommitHook`] and keep
/// `reorg_in_progress` and `journal_pruning_paused` held through cancellation-resistant DB commit.
pub(crate) struct OwnedReorgGuard {
    storage: Store,
    reorg_in_progress: Arc<AtomicBool>,
}

impl Drop for OwnedReorgGuard {
    fn drop(&mut self) {
        self.storage.set_journal_pruning_paused(false);
        self.reorg_in_progress.store(false, Ordering::Release);
    }
}

/// Default min-tip floor (wei). Matches geth's mempool `PriceLimit = 1 wei`.
/// Effectively just rejects zero-tip transactions at admission.
pub const DEFAULT_MIN_TIP_WEI: u64 = 1;

/// Configuration options for the blockchain.
#[derive(Debug, Clone)]
pub struct BlockchainOptions {
    /// Maximum number of transactions in the mempool.
    pub max_mempool_size: usize,
    /// Whether to emit performance logging.
    pub perf_logs_enabled: bool,
    /// Blockchain type (L1 or L2).
    pub r#type: BlockchainType,
    /// EIP-7872: User-configured maximum blobs per block for local building.
    /// If None, uses the protocol maximum for the current fork.
    pub max_blobs_per_block: Option<u32>,
    /// If true, computes execution witnesses upon receiving newPayload messages and stores them in local storage
    pub precompute_witnesses: bool,
    /// If true, transactions submitted via this node's RPC (e.g.
    /// `eth_sendRawTransaction`) are kept private: they enter the mempool and
    /// can be included in blocks built locally, but are not propagated to
    /// peers via `Transactions` / `NewPooledTransactionHashes`. Equivalent to
    /// reth's `--txpool.no-local-transactions-propagation`.
    /// P2P-received transactions are unaffected.
    pub private_mempool: bool,
    /// If true (default), per-block execution caches precompile results between the
    /// warmer thread and the executor. Set to false (via `--no-precompile-cache`) to
    /// disable the cache for benchmarking purposes.
    pub precompile_cache_enabled: bool,
    /// Minimum priority-fee *cap* (in wei) required for a transaction to be
    /// admitted into the mempool. Compared against the raw tip cap
    /// (`max_priority_fee_per_gas` for typed txs, `gas_price` for legacy), NOT
    /// the base-fee-dependent effective tip — matching geth's `PriceLimit`
    /// check on `tx.GasTipCap()`. Set to 0 to disable the floor.
    pub min_tip_wei: u64,
    /// Minimum fee-field bump (in percent) required to replace a non-blob
    /// transaction at the same `(sender, nonce)`. Matches the 10%
    /// default of every peer EL client.
    pub price_bump_percent: u64,
    /// Minimum fee-field bump (in percent) required to replace an EIP-4844
    /// blob transaction at the same `(sender, nonce)`. Matches the 100%
    /// default of every peer EL client. Blob replacements are deliberately
    /// expensive because blob sidecars are large to re-propagate.
    pub blob_price_bump_percent: u64,
    /// Maximum number of *queued* (future/nonce-gapped) transactions a single
    /// sender may hold in the mempool. Executable (contiguous-nonce) txs are NOT
    /// capped — mirroring geth's `AccountQueue` (a hard cap on the future/queued
    /// subpool only), so legitimate high-throughput single senders and the
    /// devp2p `LargeTxRequest` conformance case are unaffected. Only nonce-gapped
    /// parking spam is bounded.
    pub max_queued_txs_per_account: usize,
    /// If true (default), Amsterdam+ validation runs transactions in parallel
    /// using the header BAL to seed per-tx databases. Set to false (via
    /// `--no-bal-parallel-exec`) to fall back to sequential execution.
    pub bal_parallel_exec_enabled: bool,
    /// If true (default), Amsterdam+ validation spawns a warmer thread that
    /// prefetches accounts, storage slots, and codes listed in the header BAL.
    /// Set to false (via `--no-bal-prefetch`) to skip prefetching on the BAL path.
    pub bal_prefetch_enabled: bool,
    /// If true (default), Amsterdam+ validation merkleizes optimistically from
    /// `synthesize_bal_updates` in parallel with execution. Set to false (via
    /// `--no-bal-parallel-trie`) to fall back to streaming `AccountUpdate`s from
    /// the executor and merkleizing post-execution.
    pub bal_parallel_trie_enabled: bool,
    /// EIP-8070: when true, activate the sampler/provider state machine.
    /// When false (default), the node always acts as provider (p=1.0).
    pub blob_sampling_enabled: bool,
    /// EIP-8070: when true, always act as provider (p=1.0) regardless of role
    /// randomization, as block builders SHOULD (EIP-8070, "Execution clients ::
    /// Local block builders"). Enabled via `--blob-eager-provider`; a node that
    /// builds payloads latches it at runtime regardless. Only meaningful when
    /// `blob_sampling_enabled` is also true.
    pub blob_eager_provider: bool,
    /// Optional operator override for the maximum reorg depth. `None` ; cap is purely
    /// physical (layer-cache retention plus journal reach; bounded indirectly by finality
    /// because finality advances prune the journal). `Some(d)` ; reject reorgs of
    /// depth `> d` with `-38006 TooDeepReorg`. WARNING: `Some(0)` rejects EVERY reorg,
    /// including routine 1-2 block reorgs on a healthy network — it is NOT the old
    /// 128-block cap. Use a small positive value to approximate the pre-stack behavior.
    pub max_reorg_depth: Option<u64>,
    /// Mempool occupancy percentage (0-100) at or above which incoming
    /// transactions with a nonce gap relative to the sender's on-chain nonce
    /// are rejected. Setting to 100 disables the check.
    pub gap_admit_occupancy_threshold: u8,
    /// If true (default), a `Blockchain` driving block import may spawn a mempool
    /// prewarmer: an OS thread plus a rayon pool at half the available cores, both
    /// holding a strong reference to this `Blockchain`.
    ///
    /// Test harnesses set this to false. The prewarmer thread does exit on its own
    /// once its `PrewarmHandle` drops and closes the channel -- nothing is leaked
    /// -- but it is never joined, so a large test binary creates such threads
    /// faster than the OS reaps them. No test exercises prewarming, so not
    /// spawning it is both cheaper and simpler than plumbing a `JoinHandle`
    /// through `PrewarmHandle` to join it. See `for_test_harness`.
    pub mempool_prewarm_enabled: bool,
}

impl Default for BlockchainOptions {
    fn default() -> Self {
        Self {
            max_mempool_size: MAX_MEMPOOL_SIZE_DEFAULT,
            perf_logs_enabled: false,
            r#type: BlockchainType::default(),
            max_blobs_per_block: None,
            precompute_witnesses: false,
            private_mempool: false,
            precompile_cache_enabled: true,
            min_tip_wei: DEFAULT_MIN_TIP_WEI,
            price_bump_percent: DEFAULT_PRICE_BUMP_PERCENT,
            blob_price_bump_percent: DEFAULT_BLOB_PRICE_BUMP_PERCENT,
            max_queued_txs_per_account: DEFAULT_MAX_QUEUED_TXS_PER_ACCOUNT,
            bal_parallel_exec_enabled: true,
            bal_prefetch_enabled: true,
            bal_parallel_trie_enabled: true,
            blob_sampling_enabled: false,
            blob_eager_provider: false,
            max_reorg_depth: None,
            gap_admit_occupancy_threshold: DEFAULT_GAP_ADMIT_OCCUPANCY_THRESHOLD,
            mempool_prewarm_enabled: true,
        }
    }
}

/// Default 10% bump required for non-blob RBF replacements (matches geth
/// `PriceBump`, reth `default_price_bump`, nethermind `PriceBump`,
/// erigon `PriceBump`, besu `DEFAULT_PRICE_BUMP`).
pub const DEFAULT_PRICE_BUMP_PERCENT: u64 = 10;
/// Default 100% bump required for blob RBF replacements (matches geth
/// `blobpool.PriceBump`, reth `replace_blob_tx_price_bump`, nethermind
/// blob comparison, erigon `BlobPriceBump`, besu `DEFAULT_BLOB_PRICE_BUMP`).
pub const DEFAULT_BLOB_PRICE_BUMP_PERCENT: u64 = 100;

/// Default per-account *queued* (future-nonce) tx cap. Matches geth's
/// `AccountQueue` default (64) — a hard cap on the future/queued subpool only;
/// executable txs are uncapped.
pub const DEFAULT_MAX_QUEUED_TXS_PER_ACCOUNT: usize = 64;

#[derive(Debug, Clone)]
pub struct BatchBlockProcessingFailure {
    pub last_valid_hash: H256,
    pub failed_block_hash: H256,
}

fn log_batch_progress(batch_size: u32, current_block: u32) {
    let progress_needed = batch_size > 10;
    const PERCENT_MARKS: [u32; 4] = [20, 40, 60, 80];
    if progress_needed {
        PERCENT_MARKS.iter().for_each(|mark| {
            if (batch_size * mark) / 100 == current_block {
                info!("[SYNCING] {mark}% of batch processed");
            }
        });
    }
}

/// Storage slots carried by [`WorkerRequest::ProcessAccount`]. When the flat state cache is
/// active, batches are frozen into tight `Arc<[AccountUpdate]>` slices on the merkleizer
/// dispatcher thread so shard workers and [`FlatStateCache`] share each account's storage map
/// without cloning it or retaining spare `Vec` capacity.
enum ProcessAccountStorage {
    Empty,
    Owned(SeededHashMap<H256, U256>),
    Shared {
        batch: Arc<[AccountUpdate]>,
        index: usize,
    },
}

impl ProcessAccountStorage {
    fn is_empty(&self) -> bool {
        match self {
            Self::Empty => true,
            Self::Owned(map) => map.is_empty(),
            Self::Shared { batch, index } => batch
                .get(*index)
                .is_none_or(|update| update.added_storage.is_empty()),
        }
    }

    fn as_map(&self) -> Option<&SeededHashMap<H256, U256>> {
        match self {
            Self::Empty => None,
            Self::Owned(map) => Some(map),
            Self::Shared { batch, index } => batch.get(*index).map(|update| &update.added_storage),
        }
    }
}

enum WorkerRequest {
    // From main thread (routed by account bucket)
    ProcessAccount {
        prefix: H256,
        /// Authoritative parent-block `AccountState` from `CachingDatabase` / `FlatStateCache`,
        /// when already cached on first sight of this account; `None` falls back to `state_trie.get()`.
        parent_state: Option<AccountState>,
        info: Option<AccountInfo>,
        storage: ProcessAccountStorage,
        removed: bool,
        removed_storage: bool,
        has_code: bool,
    },
    // From main thread (broadcast to all workers)
    FinishRouting,
    MerklizeAccounts {
        accounts: Vec<H256>,
    },
    CollectState {
        tx: Sender<CollectedStateMsg>,
    },
    // Cross-worker storage messages (routed by storage key bucket)
    MerklizeStorage {
        prefix: H256,
        key: H256,
        value: U256,
        storage_root: H256,
    },
    DeleteStorage(H256),
    // Cross-worker: signals this worker finished routing all MerklizeStorage
    RoutingDone {
        from: u8,
    },
    // Cross-worker storage results (routed by account bucket)
    StorageShard {
        prefix: H256,
        index: u8,
        subroot: Box<BranchNode>,
        nodes: Vec<TrieNode>,
    },
}

struct CollectedStateMsg {
    index: u8,
    subroot: Box<BranchNode>,
    state_nodes: Vec<TrieNode>,
    storage_nodes: Vec<(H256, Vec<TrieNode>)>,
    /// `(hashed address, storage root)` of every account whose storage this worker resolved,
    /// the root it wrote into the account's state trie leaf.
    storage_roots: Vec<(H256, H256)>,
    /// `(hashed address, parent storage root)` of every account this worker removed or whose
    /// storage it cleared, captured from the parent state trie before overwriting it.
    prior_storage_roots: Vec<(H256, H256)>,
    /// `(hashed address, parent code hash)` for accounts whose code changed or carried a code
    /// payload, captured once from the worker's existing parent state-trie read so `code_updates`
    /// can omit bytecodes that round-tripped back to their parent hash without extra DB lookups.
    prior_code_hashes: Vec<(H256, H256)>,
}

/// What the streaming merkleizer returns: the block's trie updates, the updates accumulated
/// for witness generation when asked for, the `(hashed address, storage root)` of every
/// account whose storage it resolved, the `(address, parent storage root)` of every removed
/// or storage-cleared account, and the streamed update batches for [`FlatStateCache`].
type StreamingMerkleOutput = (
    AccountUpdatesList,
    Option<Vec<AccountUpdate>>,
    Vec<(H256, H256)>,
    Vec<(Address, H256)>,
    Vec<Arc<[AccountUpdate]>>,
);

#[derive(Default)]
struct PreMerkelizedAccountState {
    storage_root: Option<Box<BranchNode>>,
    nodes: Vec<TrieNode>,
}

/// Work item for BAL state trie shard workers.
struct BalStateWorkItem {
    account_idx: usize,
    hashed_address: H256,
    nonce: Option<u64>,
    balance: Option<U256>,
    code_hash: Option<H256>,
    /// Pre-computed storage root from Stage B, or None to keep existing.
    storage_root: Option<H256>,
}

/// Whether the block pipeline checks the block body against its header.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BodyCheck {
    /// The header came from elsewhere (a peer, a file, storage, a test), so the
    /// transactions root, withdrawals root and ommers must be checked against
    /// the body.
    Verify,
    /// The header's body commitments were computed from this very body, as the
    /// engine handler does when it assembles a block from a payload, so they
    /// match by construction.
    DerivedFromBody,
}

enum PipelineBlock {
    Raw(Arc<SealedBlock>),
    Decoded(Arc<DecodedBlock>),
}

impl PipelineBlock {
    fn raw(block: Block) -> Self {
        Self::Raw(Arc::new(SealedBlock::new(block)))
    }

    fn sealed(block: SealedBlock) -> Self {
        Self::Raw(Arc::new(block))
    }

    fn block(&self) -> &Block {
        match self {
            Self::Raw(sealed) => sealed.block(),
            Self::Decoded(decoded) => decoded.block(),
        }
    }

    fn build_tx_cache(&self) -> ethrex_vm::backends::levm::BlockTxCache {
        match self {
            Self::Raw(sealed) => {
                ethrex_vm::backends::levm::BlockTxCache::for_sealed_block(Arc::clone(sealed))
            }
            Self::Decoded(decoded) => {
                ethrex_vm::backends::levm::BlockTxCache::for_decoded_block(Arc::clone(decoded))
            }
        }
    }

    fn validate_body(
        &self,
        crypto: &dyn ethrex_crypto::Crypto,
    ) -> Result<(), ethrex_common::types::InvalidBlockBodyError> {
        match self {
            Self::Raw(sealed) => sealed.validate_body(crypto),
            Self::Decoded(decoded) => decoded.validate_body(crypto),
        }
    }

    fn validate_pre_execution(
        &self,
        parent_header: &BlockHeader,
        chain_config: &ethrex_common::types::ChainConfig,
        elasticity_multiplier: u64,
    ) -> Result<(), InvalidBlockError> {
        match self {
            Self::Raw(sealed) => ethrex_common::validation::validate_sealed_block_pre_execution(
                sealed,
                parent_header,
                chain_config,
                elasticity_multiplier,
            ),
            Self::Decoded(decoded) => {
                ethrex_common::validation::validate_decoded_block_pre_execution(
                    decoded,
                    parent_header,
                    chain_config,
                    elasticity_multiplier,
                )
            }
        }
    }

    fn into_block(self) -> Block {
        match self {
            Self::Raw(arc) => match Arc::try_unwrap(arc) {
                Ok(sealed) => sealed.into_block(),
                Err(arc) => arc.block().clone(),
            },
            Self::Decoded(arc) => match Arc::try_unwrap(arc) {
                Ok(decoded) => decoded.into_block(),
                Err(arc) => arc.block().clone(),
            },
        }
    }
}

impl Blockchain {
    /// Build a fresh 17-thread merkleization pool.
    ///
    /// The size is load-bearing, not a tuning knob: 16 shard workers plus one
    /// watcher, and all 16 must be resident at once because they cross-communicate
    /// over channels. A smaller pool deadlocks rather than running slower.
    pub fn build_merkle_pool() -> Arc<rayon::ThreadPool> {
        Arc::new(
            rayon::ThreadPoolBuilder::new()
                .num_threads(17)
                .thread_name(|i| format!("merkle-worker-{i}"))
                .build()
                .expect("Failed to create merkle thread pool"),
        )
    }

    /// This `Blockchain`'s merkleization pool, building it on first use.
    fn merkle_pool(&self) -> &rayon::ThreadPool {
        self.merkle_pool.get_or_init(Self::build_merkle_pool)
    }

    /// Builds the merkleization pool now, unless it is already seeded.
    ///
    /// Node startup calls this so a pool that cannot be created fails the process at
    /// boot, rather than panicking inside the merkleizer during the first block.
    pub fn preinitialize_merkle_pool(&self) {
        let _ = self.merkle_pool();
    }

    /// Whether the merkleization pool has been built yet.
    ///
    /// Exposed so tests can assert that a `Blockchain` which never merkleizes does
    /// not pay for the pool.
    pub fn merkle_pool_initialized(&self) -> bool {
        self.merkle_pool.get().is_some()
    }

    pub fn new(store: Store, blockchain_opts: BlockchainOptions) -> Self {
        let mempool = if blockchain_opts.blob_eager_provider {
            Mempool::new_with_eager_provider(blockchain_opts.max_mempool_size)
        } else if blockchain_opts.blob_sampling_enabled {
            Mempool::new_with_sampling(blockchain_opts.max_mempool_size)
        } else {
            Mempool::new(blockchain_opts.max_mempool_size)
        };
        let flat_state_budget = store.flat_state_cache_budget();
        #[cfg(feature = "metrics")]
        let reorg_overlay_metrics_listener = Self::register_reorg_overlay_metrics_listener(&store);
        Self {
            storage: store,
            mempool,
            is_synced: AtomicBool::new(false),
            snap_syncing: AtomicBool::new(false),
            reorg_in_progress: Arc::new(AtomicBool::new(false)),
            payloads: Arc::new(TokioMutex::new(Vec::new())),
            options: blockchain_opts,
            merkle_pool: OnceLock::new(),
            prewarmed: PrewarmedCache::default(),
            flat_state: Arc::new(FlatStateCache::new(flat_state_budget, true)),
            payload_build_permits: Arc::new(tokio::sync::Semaphore::new(MAX_PAYLOADS)),
            payload_blocking_submissions: Arc::new(tokio::sync::Semaphore::new(MAX_PAYLOADS * 2)),
            fcu_maintenance: Arc::new(FcuPoolMaintenance::default()),
            #[cfg(feature = "metrics")]
            _reorg_overlay_metrics_listener: reorg_overlay_metrics_listener,
        }
    }

    #[cfg(feature = "metrics")]
    fn register_reorg_overlay_metrics_listener(
        store: &Store,
    ) -> ethrex_storage::TrieCommitListenerGuard {
        let handle = store.trie_prefetch_handle();
        let listener_handle = handle.clone();
        let reconciling_overlay = AtomicBool::new(false);
        handle.register_trie_commit_listener(move |generation| {
            if !generation.is_multiple_of(2) {
                if listener_handle.has_reorg_overlay() {
                    reconciling_overlay.store(true, Ordering::Release);
                }
            } else if reconciling_overlay.swap(false, Ordering::AcqRel) {
                crate::fork_choice::publish_reorg_overlay_metrics(|| {
                    listener_handle.reorg_overlay_size_hint()
                });
            }
        })
    }

    /// `Blockchain` for a test harness that builds many short-lived instances.
    ///
    /// Keeps `BlockchainOptions::default()` but disables the mempool prewarmer,
    /// whose threads would otherwise outlive the test that created them. The
    /// merkleization pool is lazy (see the `merkle_pool` field), so an instance
    /// that never merkleizes costs no threads at all.
    ///
    /// Use [`Self::for_test_harness_with_pool`] instead in a harness where every
    /// instance *does* merkleize, so laziness saves nothing.
    pub fn for_test_harness(store: Store) -> Self {
        let flat_state_budget = store.flat_state_cache_budget();
        #[cfg(feature = "metrics")]
        let reorg_overlay_metrics_listener = Self::register_reorg_overlay_metrics_listener(&store);
        Self {
            storage: store,
            mempool: Mempool::new(MAX_MEMPOOL_SIZE_DEFAULT),
            is_synced: AtomicBool::new(false),
            snap_syncing: AtomicBool::new(false),
            reorg_in_progress: Arc::new(AtomicBool::new(false)),
            payloads: Arc::new(TokioMutex::new(Vec::new())),
            options: BlockchainOptions {
                // No test exercises prewarming, and its threads would outlive the
                // test that created them.
                mempool_prewarm_enabled: false,
                ..Default::default()
            },
            merkle_pool: OnceLock::new(),
            prewarmed: PrewarmedCache::default(),
            flat_state: Arc::new(FlatStateCache::new(flat_state_budget, true)),
            payload_build_permits: Arc::new(tokio::sync::Semaphore::new(MAX_PAYLOADS)),
            payload_blocking_submissions: Arc::new(tokio::sync::Semaphore::new(MAX_PAYLOADS * 2)),
            fcu_maintenance: Arc::new(FcuPoolMaintenance::default()),
            #[cfg(feature = "metrics")]
            _reorg_overlay_metrics_listener: reorg_overlay_metrics_listener,
        }
    }

    /// Like [`Self::for_test_harness`], but seeds the merkleization pool with an
    /// externally-owned one rather than leaving it to be built on first use.
    ///
    /// For the ef_tests runners, which build one `Blockchain` per fixture and
    /// merkleize with every one, so a per-instance pool would spawn a pool per
    /// fixture. See their `thread_local!` pools for the accounting.
    ///
    /// SAFETY: the caller must ensure each pool has only one concurrent
    /// `in_place_scope` user at a time. The internal merkle protocol requires all
    /// 16 worker jobs to run concurrently (they cross-communicate via channels), so
    /// sharing a pool between simultaneous callers deadlocks rather than running
    /// slower. Keying the pool by `thread_local!` in the runner, and driving each
    /// pool's blocks from its own thread, is what gives that exclusivity.
    pub fn for_test_harness_with_pool(store: Store, pool: Arc<rayon::ThreadPool>) -> Self {
        let blockchain = Self::for_test_harness(store);
        if blockchain.merkle_pool.set(pool).is_err() {
            unreachable!("a freshly built Blockchain has an empty merkle pool cell");
        }
        blockchain
    }

    /// Test-permissive `Blockchain` constructor. Mirrors `BlockchainOptions::default`
    /// but disables admission-policy gates (e.g. the min-tip floor) so that
    /// unrelated tests don't need to set every mempool option explicitly.
    ///
    /// **Do not use in production.** Despite the name, this is not a "sensible
    /// default" constructor: it deliberately weakens mempool admission. Node
    /// startup builds its `BlockchainOptions` from the CLI instead (see
    /// `cmd/ethrex/initializers.rs`). Every current caller is a test harness.
    pub fn default_with_store(store: Store) -> Self {
        let options = BlockchainOptions {
            min_tip_wei: 0,
            // Every caller is a test harness, so match `for_test_harness`: the
            // prewarmer's threads would outlive the test that created them.
            mempool_prewarm_enabled: false,
            ..BlockchainOptions::default()
        };
        let flat_state_budget = store.flat_state_cache_budget();
        #[cfg(feature = "metrics")]
        let reorg_overlay_metrics_listener = Self::register_reorg_overlay_metrics_listener(&store);
        Self {
            storage: store,
            mempool: Mempool::new(MAX_MEMPOOL_SIZE_DEFAULT),
            is_synced: AtomicBool::new(false),
            snap_syncing: AtomicBool::new(false),
            reorg_in_progress: Arc::new(AtomicBool::new(false)),
            payloads: Arc::new(TokioMutex::new(Vec::new())),
            options,
            merkle_pool: OnceLock::new(),
            prewarmed: PrewarmedCache::default(),
            flat_state: Arc::new(FlatStateCache::new(flat_state_budget, true)),
            payload_build_permits: Arc::new(tokio::sync::Semaphore::new(MAX_PAYLOADS)),
            payload_blocking_submissions: Arc::new(tokio::sync::Semaphore::new(MAX_PAYLOADS * 2)),
            fcu_maintenance: Arc::new(FcuPoolMaintenance::default()),
            #[cfg(feature = "metrics")]
            _reorg_overlay_metrics_listener: reorg_overlay_metrics_listener,
        }
    }

    /// Replaces the flat state cache with an empty one of `budget` that attaches whether or
    /// not the store's flat key-value table is complete. For tests and tools that run blocks
    /// over an in-memory store, whose default budget is zero.
    pub fn with_flat_state_cache(mut self, budget: FlatStateCacheBudget) -> Self {
        self.flat_state = Arc::new(FlatStateCache::new(budget, false));
        self
    }

    /// The flat state cache kept across blocks.
    pub fn flat_state_cache(&self) -> &Arc<FlatStateCache> {
        &self.flat_state
    }

    /// Empties the flat state cache, for when the state it follows is rewound outside block
    /// execution (a deep reorg installing or dropping an overlay).
    pub fn clear_flat_state_cache(&self) {
        self.flat_state.clear();
    }

    /// Whether blocks run with the flat state cache: it has a budget, and the store's flat
    /// key-value table is complete or the cache does not wait for it.
    fn flat_state_active(&self) -> bool {
        self.flat_state.is_enabled()
            && (!self.flat_state.needs_complete_flat_key_values()
                || self.storage.flat_key_values_complete())
    }

    /// The flat state view `block` executes with, moving the cache to the block's parent if
    /// it can (see [`FlatStateCache::attach`]), and the cache's generation its changes are
    /// stamped with (see [`FlatStateCache::attach_with_generation`]). No view while a witness is
    /// collected or the cache is not active; a cache waiting for the flat key-value table is
    /// emptied, so it starts over once the table is complete.
    ///
    /// A parent the cache cannot reach empties it only when the parent is canonical and within
    /// [`flat_state_cache::UNDO_DEPTH`] blocks of the head: the chain moved on without the
    /// cache. A payload forked off an older ancestor runs without it instead, leaving the cache
    /// where the next canonical block expects it.
    fn attach_flat_state(
        &self,
        block: &Block,
        fork: Fork,
        fills: bool,
        collect_witness: bool,
    ) -> (Option<Arc<FlatStateView>>, u64) {
        if collect_witness || !self.flat_state.is_enabled() {
            return (None, self.flat_state.generation());
        }
        if !self.flat_state_active() {
            if self.flat_state.tip().is_some() {
                self.flat_state.clear();
            }
            return (None, self.flat_state.generation());
        }
        let parent_hash = block.header.parent_hash;
        let parent_number = block.header.number.saturating_sub(1);
        self.flat_state
            .attach_with_generation(parent_hash, fork, fills, || {
                let near_head = self.storage.get_latest_block_number().is_ok_and(|head| {
                    parent_number.saturating_add(flat_state_cache::UNDO_DEPTH as u64) >= head
                });
                near_head
                    && self
                        .storage
                        .get_canonical_block_hash_sync(parent_number)
                        .ok()
                        .flatten()
                        == Some(parent_hash)
            })
    }

    /// L1 blocks must not contain L2-only transaction types (`FeeToken` 0x7d,
    /// `Privileged` 0x7e). Both are L2-only types unknown to other L1 clients, so
    /// accepting one on L1 diverges consensus. `Privileged` additionally takes its
    /// sender from an unsigned, caller-chosen `from` (no signature recovery), so it
    /// would also let a block forge a sender. On L2 these types are valid, so this
    /// check only applies to L1.
    fn validate_l1_transaction_types(&self, block: &Block) -> Result<(), ChainError> {
        if !matches!(self.options.r#type, BlockchainType::L1) {
            return Ok(());
        }
        for tx in &block.body.transactions {
            if tx.tx_type().is_l2_only() {
                return Err(ChainError::InvalidBlock(
                    InvalidBlockError::UnsupportedTransactionType(tx.tx_type() as u8),
                ));
            }
        }
        Ok(())
    }

    /// Returns a reference to the underlying [`Store`]. Used by the deep-reorg
    /// orchestrator to drive the storage-side primitives.
    pub fn store(&self) -> &Store {
        &self.storage
    }

    /// Returns `true` while a deep-reorg apply pass is in flight. Set by
    /// [`enter_reorg`](Self::enter_reorg); the engine API's FCU handler should
    /// short-circuit to SYNCING when this is `true`.
    pub fn is_reorg_in_progress(&self) -> bool {
        self.reorg_in_progress.load(Ordering::Acquire)
    }

    /// Attempts to mark the start of a deep-reorg apply pass. Returns a RAII
    /// guard that clears the flag on drop (success, error, or panic) if no other
    /// pass is in flight, or `None` if one already is. This is a test-and-set:
    /// the flag transition `false -> true` is atomic, so two concurrent FCUs
    /// that both reach the deep path can never both acquire the guard. The loser
    /// short-circuits to SYNCING and the CL retries. At most one apply pass runs
    /// at a time.
    pub fn enter_reorg(&self) -> Option<ReorgGuard<'_>> {
        self.reorg_in_progress
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
            .then(|| {
                // Also pause STATE_HISTORY pruning for the whole pass:
                // `Overlay::from_journal` reads entries with no snapshot
                // isolation, and syncer-driven forkchoice updates bypass this
                // mutex, so a concurrent finality advance could otherwise prune
                // the journal out from under overlay construction.
                self.storage.set_journal_pruning_paused(true);
                ReorgGuard { blockchain: self }
            })
    }

    pub(crate) fn enter_reorg_owned(&self) -> Option<OwnedReorgGuard> {
        self.reorg_in_progress
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
            .then(|| {
                self.storage.set_journal_pruning_paused(true);
                OwnedReorgGuard {
                    storage: self.storage.clone(),
                    reorg_in_progress: Arc::clone(&self.reorg_in_progress),
                }
            })
    }

    /// Executes a block withing a new vm instance and state
    fn execute_block(
        &self,
        block: &Block,
    ) -> Result<(BlockExecutionResult, Vec<AccountUpdate>), ChainError> {
        // Validate if it can be the new head and find the parent
        let Ok(parent_header) = find_parent_header(&block.header, &self.storage) else {
            // If the parent is not present, we store it as pending.
            self.storage.add_pending_block(block.clone())?;
            return Err(ChainError::ParentNotFound);
        };

        let chain_config = self.storage.get_chain_config();

        // Validate the block pre-execution
        validate_block_pre_execution(block, &parent_header, &chain_config, ELASTICITY_MULTIPLIER)?;
        self.validate_l1_transaction_types(block)?;

        let vm_db = StoreVmDatabase::new(self.storage.clone(), parent_header)?;
        let mut vm = self.new_evm(vm_db)?;

        let (execution_result, bal) = vm.execute_block(block)?;
        let account_updates = vm.get_state_transitions()?;

        // Validate execution went alright
        if let Err(e) = validate_gas_used(execution_result.block_gas_used, &block.header) {
            ethrex_vm::log_gas_used_mismatch(
                &execution_result.tx_gas_breakdowns,
                block.header.number,
                execution_result.block_gas_used,
                block.header.gas_used,
            );
            return Err(e.into());
        }
        validate_receipts_root_and_logs_bloom(
            &block.header,
            &execution_result.receipts,
            &NativeCrypto,
        )?;
        validate_requests_hash(&block.header, &chain_config, &execution_result.requests)?;
        validate_burned_fees(&block.header, &chain_config, execution_result.burned_fees)?;
        if let Some(bal) = &bal {
            validate_block_access_list_hash(
                &block.header,
                &chain_config,
                bal,
                block.body.transactions.len(),
                &NativeCrypto,
            )?;
        }

        Ok((execution_result, account_updates))
    }

    /// Generates Block Access List by re-executing a block.
    /// Returns None for pre-Amsterdam blocks.
    /// This is used by engine_getPayloadBodiesByHashV2 and engine_getPayloadBodiesByRangeV2.
    pub fn generate_bal_for_block(
        &self,
        block: &Block,
    ) -> Result<Option<BlockAccessList>, ChainError> {
        let chain_config = self.storage.get_chain_config();

        // Pre-Amsterdam blocks don't have BAL
        if !chain_config.is_amsterdam_activated(block.header.timestamp) {
            return Ok(None);
        }

        // Find parent header
        let parent_header = find_parent_header(&block.header, &self.storage)?;

        // Create VM and execute block with BAL recording
        let vm_db = StoreVmDatabase::new(self.storage.clone(), parent_header)?;
        let mut vm = self.new_evm(vm_db)?;

        let (_execution_result, bal) = vm.execute_block(block)?;

        Ok(bal)
    }

    /// Executes a block withing a new vm instance and state
    ///
    /// `body_check` says whether the body still has to be checked against the
    /// header; see [`BodyCheck`].
    #[instrument(
        level = "trace",
        name = "Execute Block",
        skip_all,
        fields(namespace = "block_execution")
    )]
    #[allow(clippy::too_many_arguments)]
    fn execute_block_pipeline(
        &self,
        pipeline_block: &PipelineBlock,
        parent_header: &BlockHeader,
        vm: &mut Evm,
        bal: Option<Arc<BlockAccessList>>,
        collect_witness: bool,
        body_check: BodyCheck,
    ) -> Result<BlockExecutionPipelineResult, ChainError> {
        let block = pipeline_block.block();
        let start_instant = Instant::now();

        let chain_config = self.storage.get_chain_config();

        // Validate the block pre-execution (reusing sealed/decoded per-tx canonical lengths so
        // Osaka block-size validation never re-encodes already-encoded transactions).
        pipeline_block.validate_pre_execution(
            parent_header,
            &chain_config,
            ELASTICITY_MULTIPLIER,
        )?;
        self.validate_l1_transaction_types(block)?;
        match body_check {
            BodyCheck::Verify => pipeline_block
                .validate_body(&NativeCrypto)
                .map_err(|e| ChainError::InvalidBlock(InvalidBlockError::InvalidBody(e)))?,
            // The header's body commitments were computed from this body, so they
            // match by construction. Debug builds still compare them, so a caller
            // that marks a block assembled any other way fails loudly in tests.
            BodyCheck::DerivedFromBody => debug_assert!(
                pipeline_block.validate_body(&NativeCrypto).is_ok(),
                "a block whose header was built from its body does not match that header"
            ),
        }
        let block_validated_instant = Instant::now();

        // Everything the pipeline drives from a supplied BAL (synthesized trie updates, the
        // storage and trie-node prefetches, the warmer, the parallel executor's indices)
        // does work in proportion to the BAL's size rather than to gas. A BAL over the
        // EIP-7928 item cap belongs to an invalid block, but that is only reported after
        // execution so that transaction errors take priority. Run such a block on the
        // sequential path instead, which rebuilds the BAL from execution and rejects the
        // block by its hash, so the work stays bounded by gas.
        let is_amsterdam = chain_config.is_amsterdam_activated(block.header.timestamp);
        let bal = bal.filter(|bal| {
            is_amsterdam
                && validate_block_access_list_size(&block.header, &chain_config, bal).is_ok()
        });

        let exec_merkle_start = Instant::now();
        let queue_length = AtomicUsize::new(0);
        let queue_length_ref = &queue_length;
        let mut max_queue_length = 0;

        // Wrap the store with CachingDatabase so both warming and execution
        // can benefit from shared caching of state lookups. If the mempool
        // prewarmer published a cache built on this block's parent state,
        // seed execution with it when the parent hash and fork match (why
        // both must match: see `PrewarmedCache` and the `CachingDatabase`
        // invariant). Witness collection must start cold — pre-populated
        // entries would hide reads from the witness logger beneath the cache.
        let original_store = vm.db.store.clone();
        let prewarmed = (!collect_witness)
            .then(|| {
                self.prewarmed
                    .0
                    .lock()
                    .ok()
                    .and_then(|mut slot| slot.take())
            })
            .flatten()
            .and_then(|entry| {
                let block_fork = self.storage.get_chain_config().fork(block.header.timestamp);
                (entry.parent_hash == block.header.parent_hash && entry.fork == block_fork)
                    .then_some(entry)
            });
        // Keep discovery enabled even when a mempool prewarmer cache is present:
        // `warm_units_discovering` already skips every unit seeded from `prewarmed`, so only
        // unseeded private/MEV/late-arriving transactions ever run discovery passes, and they
        // need batched `io_uring` `multi_get` prefetch when touching cold NVMe slots.
        #[cfg(feature = "rayon")]
        let discovery = true;
        #[cfg(feature = "rayon")]
        let prewarmed_txs = prewarmed.as_ref().map(|e| e.prewarmed_txs.clone());
        let block_fork = chain_config.fork(block.header.timestamp);
        // The flat state cache keeps account states and slots across blocks (see
        // `FlatStateCache`). Witness collection must see every read reach the logger beneath
        // the block cache, so it runs without it, and a block with an access list reads
        // through it without filling it. The block's changes are applied to the cache once
        // the block is stored, whatever view it ran with (`add_block_pipeline_inner`).
        // The generation is read under the attach's own lock, after any emptying the attach did
        // itself: an emptying after it (a deep reorg), even one landing right after the lock is
        // released, discards the block's changes instead of applying them.
        let (flat_view, flat_generation) =
            self.attach_flat_state(block, block_fork, bal.is_none(), collect_witness);
        // Capture the trie commit generation BEFORE any reads can populate `block_cache` (or
        // reuse the generation captured before the prewarmer populated its cache) so
        // merkleization only trusts `cached_account_state` when no disk commit overlapped.
        let cache_commit_gen = match &prewarmed {
            Some(entry) => entry.commit_generation,
            None => self.storage.trie_commit_generation(),
        };
        let block_cache: Arc<CachingDatabase> = match prewarmed {
            Some(entry) => {
                match (entry.flat_view, flat_view.as_ref()) {
                    // The prewarmer read the state the block reads: keep its view.
                    (Some(prewarmed_view), Some(view))
                        if !view.is_overlay() && prewarmed_view.epoch() == view.epoch() =>
                    {
                        prewarmed_view.set_fills(view.fills());
                    }
                    (None, Some(view)) => {
                        entry.cache.attach_flat_state(view.clone());
                    }
                    // The cache moved after the prewarmer attached, so its view answers
                    // nothing any more; the block reads below it.
                    (Some(prewarmed_view), _) => prewarmed_view.set_fills(false),
                    (None, None) => {}
                }
                entry.cache
            }
            None => {
                let cache = Arc::new(CachingDatabase::new(
                    original_store.clone(),
                    self.options.precompile_cache_enabled,
                ));
                if let Some(view) = &flat_view {
                    cache.attach_flat_state(view.clone());
                }
                cache
            }
        };
        let flat_state_active = self.flat_state_active();
        // Wrap `block_cache` in a consumer-local `DirectFlatView` so execution and its warmer
        // return flat-state hits directly without touching per-block shard locks, while any
        // concurrent prewarmer holding `Arc<CachingDatabase>` keeps copying its own flat hits
        // for `touched_keys_where` undisturbed.
        let caching_store: Arc<dyn ethrex_vm::backends::LevmDatabase> =
            Arc::new(block_cache.direct_flat_view());

        // Block-scoped tx hash/sender cache permanently bound by slice pointer identity to the
        // immutable `Arc<Block>` or `Arc<DecodedBlock>`. Shared across prewarm seeding, parallel
        // sender recovery, warming (including sequential BAL warming), and
        // sequential/BAL/witness/non-Rayon execution so over-cap and frame transactions never
        // re-encode or duplicate ECDSA recovery.
        let block_tx_cache = Arc::new(pipeline_block.build_tx_cache());
        #[cfg(feature = "rayon")]
        let block_tx_cache_ref = block_tx_cache.as_ref();
        // Execution recovers senders one at a time as it reaches them, relying on the warmer
        // to recover them all in parallel first. Witness collection runs no warmer, so recover
        // them in parallel here instead when `rayon` is enabled; without `rayon`, let the
        // sequential executor fill `block_tx_cache` lazily so an early failing transaction does
        // not pay serial ECDSA recovery for the entire tail. A failure is reported by execution.
        #[cfg(feature = "rayon")]
        if collect_witness {
            let _ = block_tx_cache.recover_all_senders(&block.body.transactions, &NativeCrypto);
        }
        // Without a BAL, L1 execution takes the warmer's result for each transaction that read
        // nothing an earlier transaction changed. Witness collection runs no warmer, L2 execution
        // skips `WarmedTxs` because L2 warmers never publish reusable captures, and builds without
        // `rayon` compile out the warmer completely (so skip allocating empty replay slots while
        // still passing `block_tx_cache` independently into `execute_block_pipeline_with_tx_cache`).
        #[cfg(feature = "rayon")]
        let warmed_owned = (bal.is_none()
            && !collect_witness
            && matches!(vm.vm_type, crate::VMType::L1))
        .then(|| {
            ethrex_vm::backends::levm::WarmedTxs::new_with_tx_cache(
                block.body.transactions.len(),
                Arc::clone(&block_tx_cache),
            )
        });
        #[cfg(feature = "rayon")]
        let warmed = warmed_owned.as_ref();
        #[cfg(not(feature = "rayon"))]
        let warmed: Option<&ethrex_vm::backends::levm::WarmedTxs> = None;
        // Register parent store identity synchronously BEFORE spawning the warmer or starting
        // execution so `same_parent_store` is guaranteed true from TX 0 even without prewarm.
        #[cfg(feature = "rayon")]
        if let Some(warmed) = warmed {
            warmed.set_parent_store(&caching_store);
        }
        #[cfg(feature = "rayon")]
        let seeded_trie_hints: Arc<Vec<Arc<ethrex_vm::backends::levm::PrewarmDirtyKeys>>> =
            Arc::new(
                if let (Some(warmed), Some(prewarmed_txs)) = (warmed, prewarmed_txs.as_deref())
                    && block_fork < Fork::Amsterdam
                {
                    let (seeded, hints) = warmed.seed_from_prewarmed_with_trie_hints(
                        &block.body.transactions,
                        &block.header,
                        &chain_config,
                        prewarmed_txs,
                        &NativeCrypto,
                    );
                    if seeded > 0 {
                        debug!(
                            block = block.header.number,
                            seeded,
                            total = block.body.transactions.len(),
                            "Seeded WarmedTxs from mempool prewarmer"
                        );
                    }
                    hints
                } else {
                    Vec::new()
                },
            );
        // Replace the VM's store with the caching version
        vm.db.store = caching_store.clone();

        let cancelled = Arc::new(AtomicBool::new(false));
        #[cfg(feature = "rayon")]
        let trie_warm_control = TrieWarmControl::new();
        #[cfg(feature = "rayon")]
        let _trie_warm_done_guard = TrieWarmDoneGuard(Arc::clone(&trie_warm_control));
        // Set once the block warmer is done; until then merkle workers leave storage slots
        // buffered, so their trie reads don't compete with warming for the disk and cores.
        let warming_done = AtomicBool::new(!cfg!(feature = "rayon"));
        // Witness collection also forces sequential execution: parallel lanes
        // re-read in-block-created state (e.g. a code deployed by an earlier
        // tx) from the logged store, while sequential execution serves it from
        // VM caches — recording accesses the canonical execution never makes.
        let bal_parallel_exec_enabled = self.options.bal_parallel_exec_enabled && !collect_witness;

        // Synthesize BAL updates pre-scope so the merkleizer thread can start
        // trie work immediately, in parallel with execution.
        // `--no-bal-parallel-trie` opts out: leave `optimistic_updates = None` so
        // the merkleizer takes the streaming branch (fed by the EVM-side
        // `bal_to_account_updates` send over the channel below).
        // Witness collection forces the streaming branch too: the sequential
        // executor (see `bal_parallel_exec_enabled` below) streams per-tx
        // updates over the channel, which only the streaming merkleizer
        // consumes — the synthesized path would leave the receiver dropped.
        let optimistic_updates: Option<SeededHashMap<Address, BalSynthesisItem>> =
            if self.options.bal_parallel_trie_enabled && !collect_witness {
                bal.as_deref().map(synthesize_bal_updates)
            } else {
                None
            };

        // Reuse LEVM's exact executor-selection predicate (`rayon` feature, BAL presence,
        // Amsterdam fork, and config flag) for both merkleizer channel selection and Core-0
        // P-core pinning so a pre-Amsterdam supplied BAL always gets a streaming channel.
        let runs_sequential = ethrex_vm::backends::levm::will_run_sequential(
            bal.is_some(),
            chain_config.is_amsterdam_activated(block.header.timestamp),
            bal_parallel_exec_enabled,
        );

        // The merkleizer skips the streaming channel and merkleizes the synthesized updates only
        // when execution runs in parallel and so streams nothing.
        let merkleizes_synthesized_updates = optimistic_updates.is_some() && !runs_sequential;
        // The merkleizer reads either the access list, as its synthesized updates, or the state
        // changes execution streams to it: each transaction's when execution is sequential, or
        // the updates parallel execution derives from the access list, removals included. The
        // flat state cache applies what the merkleizer read, so the state root check that lets
        // the block be stored covers it: an access list that sequential execution ran without
        // checking is never applied. Streamed batches are retained by the merkleizer thread in
        // `Arc`s off Core 0's critical path.
        let bal_for_flat_state = if merkleizes_synthesized_updates {
            bal.clone()
        } else {
            None
        };

        // Synchronously warm all BAL storage slots before the executor thread starts.
        //
        // The warmer and executor share one CachingDatabase; `prefetch_storage`
        // populates the cache only after its whole parallel fetch completes, so when
        // the warmer ran storage concurrently the executor raced it to the trie for
        // SSTORE original values and lost (~22% of CPU on cold-cache import-bench).
        // Doing the storage prefetch up front (parallel, on all cores) lets execution
        // run fully warm and removes the warmer's CPU/lock contention with it.
        //
        // Measured on bal-devnet-7-mainnet-mix-460 (import-bench --with-bal, vs main):
        //   - concurrent storage warming (any ordering/chunking): ~ -7% to -13%
        //   - this synchronous full-storage prefetch:             ~ -24%
        // DO NOT move storage back into the concurrent warmer; the race is the whole
        // problem. DO NOT add account prefetch here too: that regressed (~ +150 ms),
        // because account reads already overlap exec well and a synchronous pass both
        // adds serial latency and double-fetches against the warmer's Phase 1. Slots
        // are warmed in natural account order; an execution-order sort gave no benefit
        // once every slot is warm before exec.
        //
        // Live-node tradeoff: this prefetch is on the critical path before exec, no
        // longer overlapped with it. With a warm cache the reads hit and it is a
        // no-op; on a genuinely cold block (first slot after restart, account-heavy
        // block) it adds serial latency the old overlapped warmer would have hidden.
        // The benchmarks above are cold-cache batch import, not single-block live
        // tail latency; the tradeoff is deliberate and favors throughput.
        //
        // Gated by `--no-bal-prefetch`: when the operator disables BAL-driven
        // prefetching, skip the synchronous storage warm too. The warmer thread
        // below already honors the same toggle.
        // Flat-KV warm for execution (SLOAD and SSTORE original values). Uses the
        // full BAL access set, since execution genuinely reads every accessed slot.
        //
        // Witness collection records every read that reaches the store-backed
        // logger beneath the shared cache. The warmer's speculative reads would
        // be recorded as state accesses the canonical execution never makes,
        // polluting the witness (e.g. `engine_newPayloadWithWitnessV5`), so
        // warming is skipped entirely when a witness is being collected.
        #[cfg(feature = "rayon")]
        if self.options.bal_prefetch_enabled
            && !collect_witness
            && let Some(bal_ref) = bal.as_ref()
        {
            let slots = LEVM::bal_storage_slots(bal_ref);
            if !slots.is_empty() {
                let _ = caching_store.prefetch_storage(&slots);
            }
        }

        // Prepare the trie-node prefetch input: the MERKLE WRITE SET (changed
        // accounts + written slots), which is exactly what the merkleizer walks.
        // `optimistic_updates` (synthesize_bal_updates) already drops read-only
        // accesses and read-only slots, so warming is scoped to nodes the merkleizer
        // will actually read; using the access set instead regressed read-heavy
        // blocks (value-0 CALLs to existing accounts, bloated SLOADs). The prefetch
        // is dispatched asynchronously onto the shared `warm-bg` queue via
        // `dispatch_trie_warm_job` (which fans out onto `shard-read`'s speculative
        // lane and stops early once `trie_warm_done` trips), overlapping execution
        // rather than preceding it. Gated so ordinary
        // merkle-light blocks skip the probe cost; the payoff is on blocks that WRITE
        // many distinct slots or modify many accounts, where merkle walks a large set
        // of scattered, cold nodes. See `BLOATED_BATCH_THRESHOLD`.
        //
        // Unlike the flat-KV warm above, this needs no `!collect_witness` guard:
        // `prefetch_trie_nodes` reads the trie-node CFs directly via
        // `backend.begin_read()`, bypassing the witness-recording caching layer, so
        // it cannot pollute the witness.
        #[cfg(feature = "rayon")]
        let trie_prefetch_input: Option<TriePrefetchInput> = if self.options.bal_prefetch_enabled
            && self.storage.has_read_cache()
            && let Some(updates) = optimistic_updates.as_ref()
        {
            let mut write_slots: Vec<(Address, H256)> = Vec::new();
            let mut write_accounts: Vec<Address> = Vec::new();
            let mut total_writes: usize = 0;
            for (addr, item) in updates {
                total_writes = total_writes
                    .saturating_add(1)
                    .saturating_add(item.added_storage.len());
                if write_accounts.len() < MAX_SPECULATIVE_TRIE_ACCOUNTS {
                    write_accounts.push(*addr);
                }
                if write_slots.len() < MAX_SPECULATIVE_TRIE_SLOTS {
                    for slot in item.added_storage.keys() {
                        if write_slots.len() >= MAX_SPECULATIVE_TRIE_SLOTS {
                            break;
                        }
                        write_slots.push((*addr, *slot));
                    }
                }
                if total_writes >= BLOATED_BATCH_THRESHOLD
                    && write_slots.len() >= MAX_SPECULATIVE_TRIE_SLOTS
                    && write_accounts.len() >= MAX_SPECULATIVE_TRIE_ACCOUNTS
                {
                    break;
                }
            }
            if total_writes >= BLOATED_BATCH_THRESHOLD {
                Some((write_slots, write_accounts))
            } else {
                None
            }
        } else {
            None
        };

        // Each thread that captures `bal` needs its own Arc clone (cheap pointer bump).
        #[cfg(feature = "rayon")]
        let bal_warmer = bal.clone();
        // When warming runs without `WarmedTxs` reuse (such as L2 blocks or BAL sequential
        // warming with `--no-bal-prefetch` + `--no-bal-parallel-exec`), share a standalone block
        // classifier sampler across the warmer and sequential executor and commit it only after
        // both threads finish.
        #[cfg(feature = "rayon")]
        let external_cold_sampler = (!collect_witness
            && warmed.is_none()
            && (bal_warmer.is_none()
                || (!self.options.bal_prefetch_enabled && !bal_parallel_exec_enabled)))
            .then(|| ethrex_vm::backends::levm::ColdBlockSampler::new(block.header.number));
        #[cfg(feature = "rayon")]
        let external_cold_sampler_ref = external_cold_sampler.as_ref();

        let block_cache_ref = block_cache.as_ref();
        let (execution_result, merkleization_result, warmer_duration) = std::thread::scope(
            |s| -> Result<_, ChainError> {
                #[cfg(feature = "rayon")]
                let vm_type = vm.vm_type;
                let cancelled_ref = cancelled.as_ref();
                #[cfg(feature = "rayon")]
                let cancelled_for_warmer = Arc::clone(&cancelled);
                #[cfg(feature = "rayon")]
                let trie_warm_control_for_warmer = Arc::clone(&trie_warm_control);
                let warming_done_ref = &warming_done;
                #[cfg(feature = "rayon")]
                let seeded_trie_hints_ref = &seeded_trie_hints;
                #[cfg(feature = "rayon")]
                let bal_prefetch_enabled = self.options.bal_prefetch_enabled;
                #[cfg(feature = "rayon")]
                let warm_handle = (!collect_witness)
                    .then(|| {
                        std::thread::Builder::new()
                            .name("block_executor_warmer".to_string())
                            .spawn_scoped(s, move || {
                                // Ensure `warming_done` is always signaled and no warmer panic
                                // can escape through `std::thread::scope`'s implicit join (for
                                // example if spawning the merkleizer fails and exits the scope
                                // early before the explicit `warm_handle.join()`).
                                struct WarmingDoneGuard<'a>(&'a AtomicBool);
                                impl Drop for WarmingDoneGuard<'_> {
                                    fn drop(&mut self) {
                                        self.0.store(true, Ordering::Release);
                                    }
                                }
                                let _warming_done_guard = WarmingDoneGuard(warming_done_ref);
                                // Warming uses the same caching store, sharing cached state with execution.
                                // Precompile cache lives inside CachingDatabase, shared automatically.
                                let start = Instant::now();
                                match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                                    if let Some(bal) = bal_warmer {
                                        if bal_prefetch_enabled {
                                            // Amsterdam+: BAL-based precise prefetching (no tx re-execution).
                                            if let Err(e) = LEVM::warm_block_from_bal(
                                                &bal,
                                                caching_store,
                                                cancelled_ref,
                                            ) {
                                                debug!("BAL warming failed (non-fatal): {e}");
                                            }
                                        } else if !bal_parallel_exec_enabled {
                                            // --no-bal-prefetch combined with --no-bal-parallel-exec:
                                            // mirror the pre-Amsterdam setup where a parallel speculative
                                            // warmer races ahead of the serial executor. With parallel
                                            // exec still on, we skip warming instead — two parallel passes
                                            // over the same txs would just fight for cores.
                                            // Warming is best-effort (non-fatal): a warm tx hitting the
                                            // EXECUTE precompile without a validator just fails and is
                                            // logged; the real execution path carries the validator.
                                            if let Err(e) = LEVM::warm_block_with_tx_cache(
                                                block,
                                                caching_store,
                                                vm_type,
                                                &NativeCrypto,
                                                cancelled_ref,
                                                Some(Arc::clone(&cancelled_for_warmer)),
                                                None,
                                                None,
                                                Some(block_tx_cache_ref),
                                                false,
                                                None,
                                                external_cold_sampler_ref,
                                            ) {
                                                debug!("Block warming failed (non-fatal): {e}");
                                            }
                                        }
                                    } else {
                                        // Pre-Amsterdam / P2P sync: speculative tx re-execution.
                                        // Only enable speculative trie-path warming when the
                                        // backend has an external read cache (RocksDB); in-memory
                                        // backends have no disk cache to warm and holding an
                                        // `InMemoryBackend` snapshot across overlapping writes
                                        // would trigger full-DB `Arc::make_mut` clones.
                                        let trie_batch = self.storage.has_read_cache().then(|| {
                                            SpeculativeTrieBatch::new(
                                                self.storage.trie_prefetch_handle(),
                                                trie_warm_control_for_warmer,
                                            )
                                        });
                                        if let Some(ref batch) = trie_batch
                                            && !seeded_trie_hints_ref.is_empty()
                                            && ethrex_vm::backends::levm::should_speculative_trie_prefetch()
                                            && let Some(warmed) = warmed
                                        {
                                            let commit_gen_before =
                                                self.storage.trie_commit_generation();
                                            let (mut slots, mut accounts) = warmed
                                                .collect_seeded_unwarmed_trie_keys_at(
                                                    seeded_trie_hints_ref,
                                                    block.header.coinbase,
                                                    commit_gen_before,
                                                    batch,
                                                    &|| cancelled_ref.load(Ordering::Acquire),
                                                );
                                            let commit_gen_after =
                                                self.storage.trie_commit_generation();
                                            let mut collected_gen = commit_gen_before;
                                            if commit_gen_before.is_multiple_of(2)
                                                && commit_gen_after != commit_gen_before
                                                && !cancelled_ref.load(Ordering::Acquire)
                                            {
                                                // A trie commit started or finished while collecting
                                                // hints; run one bounded rescan with idle coverage
                                                // disabled (`u64::MAX`) so newly persisted disk rows
                                                // are not skipped.
                                                (slots, accounts) = warmed
                                                    .collect_seeded_unwarmed_trie_keys_at(
                                                        seeded_trie_hints_ref,
                                                        block.header.coinbase,
                                                        u64::MAX,
                                                        batch,
                                                        &|| cancelled_ref.load(Ordering::Acquire),
                                                    );
                                                collected_gen = commit_gen_after;
                                            }
                                            batch.record_and_flush_seeded_with_hints(
                                                slots,
                                                accounts,
                                                Arc::downgrade(seeded_trie_hints_ref),
                                                block.header.coinbase,
                                                collected_gen,
                                            );
                                        }
                                        let writes_sink: Option<
                                            &dyn ethrex_vm::backends::levm::WarmWritesSink,
                                        > = trie_batch
                                            .as_ref()
                                            .map(|b| b as &dyn ethrex_vm::backends::levm::WarmWritesSink);
                                        if let Err(e) = LEVM::warm_block_with_tx_cache(
                                            block,
                                            caching_store,
                                            vm_type,
                                            &NativeCrypto,
                                            cancelled_ref,
                                            Some(Arc::clone(&cancelled_for_warmer)),
                                            writes_sink,
                                            warmed,
                                            Some(block_tx_cache_ref),
                                            discovery,
                                            Some(warming_done_ref),
                                            external_cold_sampler_ref,
                                        ) {
                                            debug!("Block warming failed (non-fatal): {e}");
                                        }
                                        if let Some(ref batch) = trie_batch
                                            && !cancelled_ref.load(Ordering::Acquire)
                                        {
                                            batch.flush_remaining();
                                        }
                                    }
                                })) {
                                    Ok(()) => start.elapsed(),
                                    Err(payload) => {
                                        ethrex_vm::backends::levm::dispose_panic_payload(payload);
                                        if let Err(log_payload) = std::panic::catch_unwind(
                                            std::panic::AssertUnwindSafe(|| {
                                                warn!("Warming thread panicked");
                                            }),
                                        ) {
                                            ethrex_vm::backends::levm::dispose_panic_payload(
                                                log_payload,
                                            );
                                        }
                                        Duration::ZERO
                                    }
                                }
                            })
                            .map_err(|e| {
                                ChainError::Custom(format!("Failed to spawn warmer thread: {e}"))
                            })
                    })
                    .transpose()?;
                #[cfg(feature = "rayon")]
                if warm_handle.is_none() {
                    warming_done_ref.store(true, Ordering::Relaxed);
                }
                // Guarantee the warmer (including Wave-2 conflict re-warming) is cancelled and
                // woken if spawning subsequent scoped threads fails, returns early, or panics.
                struct WarmCancelGuard<'a> {
                    cancelled: &'a AtomicBool,
                    warmed: Option<&'a ethrex_vm::backends::levm::WarmedTxs>,
                }
                impl Drop for WarmCancelGuard<'_> {
                    fn drop(&mut self) {
                        self.cancelled.store(true, Ordering::Release);
                        if let Some(warmed) = self.warmed {
                            warmed.finish();
                        }
                    }
                }
                let _warm_cancel_guard = WarmCancelGuard {
                    cancelled: cancelled_ref,
                    warmed,
                };

                // Warm the merkleizer's trie-node reads concurrently on the existing background
                // I/O pool (no per-block OS thread spawn or `.join()` on the critical path).
                #[cfg(feature = "rayon")]
                if let Some((slots, accounts)) = trie_prefetch_input {
                    let _ = dispatch_trie_warm_job(
                        self.storage.trie_prefetch_handle(),
                        slots,
                        accounts,
                        0..=SPECULATIVE_TRIE_PREFETCH_MAX_DEPTH,
                        0..=SPECULATIVE_TRIE_PREFETCH_MAX_DEPTH,
                        Arc::clone(&trie_warm_control.done),
                    );
                }

                let max_queue_length_ref = &mut max_queue_length;
                // Channel is needed whenever the merkleizer takes the streaming
                // branch OR LEVM falls into the sequential path:
                // - sequential LEVM (`!bal_parallel_exec_enabled`) sends per-tx
                //   updates via `send_state_transitions_tx`; errors if Sender is None.
                // - streaming merkleizer (`!bal_parallel_trie_enabled` or no BAL)
                //   reads updates from `rx`.
                // Only the default `bal=Some && parallel_exec && parallel_trie` case, in a
                // build with `rayon`, can skip both: parallel LEVM doesn't stream when its
                // Sender is None, and the merkleizer uses the synthesized optimistic map
                // directly (`merkleizes_synthesized_updates`).
                let (tx, rx_for_merkle) = if merkleizes_synthesized_updates {
                    // Paired with the merkleizer's `rx_for_merkle.expect()` below:
                    // this is the only arm allowed to skip the channel. If a future
                    // refactor lets another branch reach here with `rx == None`, the
                    // merkleizer would panic instead of silently dropping updates.
                    (None, None)
                } else {
                    let (tx, rx) = channel();
                    (Some(tx), Some(rx))
                };

                let parent_header_ref = &parent_header; // Avoid moving to thread
                // Merkleizer returns (list, streaming witness or None on BAL path, resolved storage
                // roots, prior storage roots of removed/cleared accounts, streamed update batches
                // for flat state cache, merkle_start, merkle_end).
                type MerkleResult = Result<
                    (
                        AccountUpdatesList,
                        Option<Vec<AccountUpdate>>,
                        Vec<(H256, H256)>,
                        Vec<(Address, H256)>,
                        Vec<Arc<[AccountUpdate]>>,
                        Instant,
                        Instant,
                    ),
                    StoreError,
                >;
                #[cfg(feature = "rayon")]
                let merkle_trie_warm_control = Arc::clone(&trie_warm_control);
                let merkleize_handle = std::thread::Builder::new()
                    .name("block_executor_merkleizer".to_string())
                    .spawn_scoped(s, move || -> MerkleResult {
                        #[cfg(feature = "rayon")]
                        let _merkle_trie_warm_guard = TrieWarmDoneGuard(merkle_trie_warm_control);
                        let merkle_start_instant = Instant::now();
                        // Merkleizer behavior MUST match the channel-creation decision above:
                        // a channel is created whenever `runs_sequential` or `!optimistic_updates`,
                        // so `rx_for_merkle` is `None` ONLY when parallel execution runs and
                        // streams nothing.
                        let (
                            account_updates_list,
                            streaming_witness,
                            storage_roots,
                            prior_storage_roots,
                            flat_write_batches,
                        ) = match rx_for_merkle {
                            None => {
                                let prepared = optimistic_updates.expect(
                                    "optimistic updates are present when the streaming channel is absent",
                                );
                                let (list, storage_roots) = self
                                    .handle_merkleization_bal_from_updates(
                                        prepared,
                                        parent_header_ref,
                                        flat_state_active,
                                        block_cache_ref,
                                        cache_commit_gen,
                                    )?;
                                (list, None, storage_roots, Vec::new(), Vec::new())
                            }
                            Some(rx) => self.handle_merkleization(
                                rx,
                                parent_header_ref,
                                queue_length_ref,
                                max_queue_length_ref,
                                collect_witness,
                                warming_done_ref,
                                flat_state_active,
                                block_cache_ref,
                                cache_commit_gen,
                            )?,
                        };
                        let merkle_end_instant = Instant::now();
                        Ok((
                            account_updates_list,
                            streaming_witness,
                            storage_roots,
                            prior_storage_roots,
                            flat_write_batches,
                            merkle_start_instant,
                            merkle_end_instant,
                        ))
                    })
                    .map_err(|e| {
                        ChainError::Custom(format!("Failed to spawn merkleizer thread: {e}"))
                    })?;

                // Run canonical block execution directly inline on the `block_executor` thread
                // instead of spawning a fresh OS thread and immediately blocking on `.join()`.
                // Keeps L1/L2 CPU caches and jemalloc thread caches warm across blocks and
                // eliminates one `clone(2)` + stack mmap + scheduler wakeup per block, while
                // preserving the per-block panic boundary so a panic cannot kill the worker.
                let execution_result: Result<_, ChainError> =
                    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        let _exec_cancel_guard = WarmCancelGuard {
                            cancelled: cancelled_ref,
                            warmed,
                        };
                        // Cheap Arc pointer bump: `execute_block_pipeline` takes
                        // ownership, but the header-commitment check below still needs
                        // the input BAL on the parallel path (produced_bal == None).
                        let header_bal = bal.clone();
                        // Pin sequential Core-0 block execution to allowed Intel hybrid P-cores
                        // (after warmer & merkleizer threads are already spawned so they do not
                        // inherit the narrower affinity mask). Restored on drop.
                        // Ensure the process-wide `receipts-hasher` thread is initialized with
                        // the default affinity mask before narrowing this thread to P-cores,
                        // only when sequential execution will actually use it (>= 16 txs).
                        #[cfg(feature = "rayon")]
                        if runs_sequential && block.body.transactions.len() >= 16 {
                            ethrex_vm::backends::levm::init_receipts_hasher();
                        }
                        let _pcore_pin =
                            runs_sequential.then(ethrex_common::utils::HybridPCorePinGuard::enter);
                        #[cfg(feature = "rayon")]
                        let external_exec_scope = external_cold_sampler_ref
                            .map(|_| ethrex_common::utils::backend_read_metrics::Scope::enter());
                        let result = vm.execute_block_pipeline_with_tx_cache(
                            block,
                            tx,
                            queue_length_ref,
                            bal,
                            bal_parallel_exec_enabled,
                            warmed,
                            Some(&block_tx_cache),
                        );
                        #[cfg(feature = "rayon")]
                        if let (Some(sampler), Some(scope)) =
                            (external_cold_sampler_ref, external_exec_scope)
                        {
                            let (disk, total) = scope.take();
                            sampler.record_execution_reads(disk, total);
                        }
                        drop(_pcore_pin);
                        drop(_exec_cancel_guard);
                        let (execution_result, produced_bal) = result?;

                        // Validate execution went alright
                        if let Err(e) =
                            validate_gas_used(execution_result.block_gas_used, &block.header)
                        {
                            ethrex_vm::log_gas_used_mismatch(
                                &execution_result.tx_gas_breakdowns,
                                block.header.number,
                                execution_result.block_gas_used,
                                block.header.gas_used,
                            );
                            return Err(e.into());
                        }
                        if let Some((receipts_root, logs_bloom)) =
                            execution_result.precomputed_receipts_root_and_bloom
                        {
                            if receipts_root != block.header.receipts_root {
                                return Err(InvalidBlockError::ReceiptsRootMismatch.into());
                            }
                            if logs_bloom != block.header.logs_bloom {
                                return Err(InvalidBlockError::LogsBloomMismatch.into());
                            }
                        } else {
                            validate_receipts_root_and_logs_bloom(
                                &block.header,
                                &execution_result.receipts,
                                &NativeCrypto,
                            )?;
                        }
                        validate_requests_hash(
                            &block.header,
                            &chain_config,
                            &execution_result.requests,
                        )?;
                        validate_burned_fees(
                            &block.header,
                            &chain_config,
                            execution_result.burned_fees,
                        )?;
                        // EIP-7928 block_access_list_hash commitment check (see comment in parallel path).
                        if let Some(bal) = &produced_bal {
                            validate_block_access_list_hash(
                                &block.header,
                                &chain_config,
                                bal,
                                block.body.transactions.len(),
                                &NativeCrypto,
                            )?;
                        } else if let Some(header_bal) = header_bal.as_deref()
                            && chain_config.is_amsterdam_activated(block.header.timestamp)
                            && !header_bal.matches_commitment(
                                block.header.block_access_list_hash,
                                &NativeCrypto,
                            )
                        {
                            return Err(InvalidBlockError::BlockAccessListHashMismatch.into());
                        }

                        let exec_end_instant = Instant::now();
                        Ok((execution_result, produced_bal, exec_end_instant))
                    }))
                    .unwrap_or_else(|payload| {
                        ethrex_vm::backends::levm::dispose_panic_payload(payload);
                        Err(ChainError::Custom("execution thread panicked".to_string()))
                    });
                let merkleization_result = merkleize_handle.join().unwrap_or_else(|payload| {
                    ethrex_vm::backends::levm::dispose_panic_payload(payload);
                    Err(StoreError::Custom(
                        "merkleization thread panicked".to_string(),
                    ))
                });
                #[cfg(feature = "rayon")]
                trie_warm_control.cancel();
                #[cfg(feature = "rayon")]
                let warmer_duration = warm_handle
                    .map(|handle| match handle.join() {
                        Ok(duration) => duration,
                        Err(payload) => {
                            ethrex_vm::backends::levm::dispose_panic_payload(payload);
                            if let Err(log_payload) =
                                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                                    warn!("Warming thread panicked");
                                }))
                            {
                                ethrex_vm::backends::levm::dispose_panic_payload(log_payload);
                            }
                            Duration::ZERO
                        }
                    })
                    .unwrap_or(Duration::ZERO);
                #[cfg(feature = "rayon")]
                if let Some(warmed) = warmed {
                    warmed.finish_cold_classifier();
                } else if let Some(sampler) = external_cold_sampler_ref {
                    sampler.finish();
                }
                #[cfg(not(feature = "rayon"))]
                let warmer_duration = Duration::ZERO;
                Ok((execution_result, merkleization_result, warmer_duration))
            },
        )?;
        // Drop the block-scoped strong `Arc` immediately so any expired `warm-bg` job or commit
        // waiter holding a `Weak` reference releases dirty-key summaries right at block end.
        #[cfg(feature = "rayon")]
        drop(seeded_trie_hints);
        // Release `BlockTxCache`'s strong `Arc<Block>` / `Arc<DecodedBlock>` ownership
        // synchronously BEFORE offloading the heavy `WarmedTxs` slot maps to the background drop
        // thread so `store_pipeline_block_with_depth_and_parent_root` always unwraps `DecodedBlock`
        // uniquely with zero cloning or rehashing.
        #[cfg(feature = "rayon")]
        if let Some(mut warmed_owned) = warmed_owned {
            warmed_owned.detach_tx_cache();
            defer_drop(warmed_owned);
        }
        drop(block_tx_cache);
        let (
            account_updates_list,
            streaming_witness,
            storage_roots,
            prior_storage_roots,
            flat_write_batches,
            merkle_start_instant,
            merkle_end_instant,
        ) = merkleization_result?;
        let (execution_result, produced_bal, exec_end_instant) = execution_result?;

        vm.db.store = original_store;
        #[cfg(not(feature = "rayon"))]
        drop(caching_store);
        // What the block changed, for the flat state cache once the block is stored.
        // `prior_storage_roots` came straight from the parent state trie during merkleization,
        // so it cannot be lost to mid-block flat-cache eviction and adds no witness reads.
        let flat_state_changes = flat_state_active.then(|| {
            let changes = match bal_for_flat_state {
                Some(bal) => InternalStateChanges::AccessList(bal),
                None => InternalStateChanges::BatchedUpdates(flat_write_batches),
            };
            InternalBlockStateChanges {
                block_hash: block.hash(),
                parent_hash: block.header.parent_hash,
                fork: block_fork,
                generation: flat_generation,
                changes,
                storage_roots,
                prior_storage_roots,
            }
        });
        // The per-block maps can be large: free them off the critical path.
        defer_drop(block_cache);

        // Witness collection forces the streaming merkleizer (synthesized
        // updates are disabled above), so the streaming witness is the only
        // possible source of accumulated updates.
        let accumulated_updates = streaming_witness;

        let exec_merkle_end_instant = Instant::now();

        Ok((
            execution_result,
            account_updates_list,
            accumulated_updates,
            produced_bal,
            max_queue_length,
            [
                start_instant,
                block_validated_instant,
                exec_merkle_start,
                merkle_start_instant,
                exec_end_instant,
                merkle_end_instant,
                exec_merkle_end_instant,
            ],
            warmer_duration,
            flat_state_changes,
        ))
    }

    #[instrument(
        level = "trace",
        name = "Trie update",
        skip_all,
        fields(namespace = "block_execution")
    )]
    #[allow(clippy::too_many_arguments)]
    fn handle_merkleization(
        &self,
        rx: Receiver<Vec<AccountUpdate>>,
        parent_header: &BlockHeader,
        queue_length: &AtomicUsize,
        max_queue_length: &mut usize,
        collect_witness: bool,
        warming_done: &AtomicBool,
        report_storage_roots: bool,
        block_cache: &CachingDatabase,
        cache_commit_gen: u64,
    ) -> Result<StreamingMerkleOutput, StoreError> {
        self.handle_merkleization_inner(
            rx,
            parent_header,
            queue_length,
            max_queue_length,
            collect_witness,
            warming_done,
            report_storage_roots,
            block_cache,
            cache_commit_gen,
            #[cfg(test)]
            None,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn handle_merkleization_inner(
        &self,
        rx: Receiver<Vec<AccountUpdate>>,
        parent_header: &BlockHeader,
        queue_length: &AtomicUsize,
        max_queue_length: &mut usize,
        collect_witness: bool,
        warming_done: &AtomicBool,
        report_storage_roots: bool,
        block_cache: &CachingDatabase,
        cache_commit_gen: u64,
        #[cfg(test)] test_counters: Option<&SubtrieTestCounters>,
    ) -> Result<StreamingMerkleOutput, StoreError> {
        let parent_state_root = parent_header.state_root;
        let trie_ctx = self.storage.open_trie_read_context(parent_state_root)?;

        // Create 16 worker channels (crossbeam for select! support)
        let mut workers_tx = Vec::with_capacity(16);
        let mut workers_rx = Vec::with_capacity(16);
        for _ in 0..16 {
            let (tx, rx) = cb::unbounded();
            workers_tx.push(tx);
            workers_rx.push(rx);
        }

        // Shutdown channel: dropping shutdown_tx signals all workers to exit.
        let (shutdown_tx, shutdown_rx) = cb::bounded::<()>(0);
        // Done channel: workers report completion status.
        let (done_tx, done_rx) = cb::unbounded::<Result<(), StoreError>>();

        // On hybrid/low-core hosts (`<= 12` fast CPUs, e.g. 6P+8E NUCs), cap the number of
        // merkle shards actively crunching trie I/O & Keccak *while execution is still streaming*
        // (`!routing_complete`) so Core 0 never gets preempted or pushed onto an E-core.
        // Once `FinishRouting` arrives (`merkle_drain`), all 16 shards run completely ungated.
        // Permits are only ever held around non-blocking local trie work (never across `recv`),
        // so deadlock between the 16 cross-communicating shards is impossible.
        let fast_cpus = ethrex_common::utils::effective_fast_cpus();
        let merkle_exec_gate =
            (fast_cpus <= 12).then(|| MerkleExecGate::new((fast_cpus / 2).clamp(2, 6)));
        let merkle_exec_gate_ref = merkle_exec_gate.as_ref();

        // Run workers + coordination on the persistent pool.
        // Workers and watcher are spawned as pool tasks; the coordination logic
        // (dispatching messages, collecting results) runs on the calling thread
        // via in_place_scope, so it executes concurrently with the pool tasks.
        let watcher_error: Arc<std::sync::Mutex<Option<StoreError>>> = Default::default();
        let result = self.merkle_pool().in_place_scope(|s| {
            // Spawn 16 unified workers (each gets clone of all 16 senders and shared read ctx)
            for (i, rx) in workers_rx.into_iter().enumerate() {
                let all_senders = workers_tx.clone();
                let worker_trie_ctx = trie_ctx.clone();
                let shutdown_rx = shutdown_rx.clone();
                let done_tx = done_tx.clone();
                s.spawn(move |_| {
                    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        handle_subtrie_inner(
                            worker_trie_ctx,
                            rx,
                            i as u8,
                            all_senders,
                            shutdown_rx,
                            warming_done,
                            merkle_exec_gate_ref,
                            report_storage_roots,
                            #[cfg(test)]
                            test_counters,
                        )
                    }));
                    let result = match result {
                        Ok(r) => r,
                        Err(_) => Err(StoreError::Custom(format!("shard worker {i} panicked"))),
                    };
                    if let Err(cb::SendError(Err(e))) = done_tx.send(result) {
                        error!("Failed to send worker {i} error to watcher: {e}");
                    }
                });
            }
            drop(done_tx); // Only workers hold senders
            drop(shutdown_rx); // Only workers hold receivers

            // Watcher task: drops shutdown_tx on first worker error to signal
            // all remaining workers, preventing deadlock on gatherer_rx.
            let watcher_error = watcher_error.clone();
            s.spawn(move |_| {
                let _shutdown = shutdown_tx;
                for result in done_rx {
                    if let Err(e) = result {
                        // Store error for the caller, then drop _shutdown to signal workers.
                        *watcher_error.lock().expect("watcher mutex poisoned") = Some(e);
                        return;
                    }
                }
            });

            // Coordination runs on the calling thread, concurrently with pool tasks.
            // Track the final deployed bytecode per account so an intra-block code set followed
            // by a clear/removal (e.g. an EIP-7702 delegation set then cleared in a later tx)
            // matches the BAL paths, which retain only each account's final code change.
            let mut latest_code_by_account: SeededHashMap<Address, (H256, Code)> =
                Default::default();
            let mut record_account_code =
                |address: Address,
                 removed: bool,
                 info: Option<&AccountInfo>,
                 code: Option<Code>| {
                    if removed {
                        if !latest_code_by_account.is_empty() {
                            latest_code_by_account.remove(&address);
                        }
                        return;
                    }
                    if let Some(info) = info {
                        if info.code_hash == *EMPTY_KECCAK_HASH {
                            if !latest_code_by_account.is_empty() {
                                latest_code_by_account.remove(&address);
                            }
                        } else if let Some(code) = code {
                            latest_code_by_account.insert(address, (info.code_hash, code));
                        } else if let Some((prev_hash, _)) = latest_code_by_account.get(&address)
                            && *prev_hash != info.code_hash
                        {
                            latest_code_by_account.remove(&address);
                        }
                    }
                };
            let mut hashed_address_cache: SeededHashMap<Address, H256> = Default::default();
            let mut has_storage: FxHashSet<H256> = Default::default();

            let mut accumulator: Option<SeededHashMap<Address, AccountUpdate>> =
                collect_witness.then(SeededHashMap::default);
            let mut flat_write_batches: Option<Vec<Arc<[AccountUpdate]>>> =
                report_storage_roots.then(Vec::new);

            for mut updates in rx {
                let current_length = queue_length.fetch_sub(1, Ordering::Acquire);
                *max_queue_length = current_length.max(*max_queue_length);
                if updates.is_empty() {
                    continue;
                }
                // Accumulate updates for witness generation if enabled
                if let Some(acc) = &mut accumulator {
                    for update in updates.clone() {
                        match acc.entry(update.address) {
                            Entry::Vacant(e) => {
                                e.insert(update);
                            }
                            Entry::Occupied(mut e) => {
                                e.get_mut().merge(update);
                            }
                        }
                    }
                }

                if let Some(batches) = &mut flat_write_batches {
                    // Extract deployed bytecode before freezing into a tight `Arc<[AccountUpdate]>`:
                    // `FlatStateCache` never reads `code`, and `Arc::from(Vec)` sheds any spare
                    // vector capacity left over from LEVM's dirty-account preallocation.
                    let mut update_has_code = Vec::with_capacity(updates.len());
                    for update in &mut updates {
                        let code = update.code.take();
                        update_has_code.push(code.is_some());
                        record_account_code(
                            update.address,
                            update.removed,
                            update.info.as_ref(),
                            code,
                        );
                    }
                    let batch: Arc<[AccountUpdate]> = Arc::from(updates);
                    batches.push(Arc::clone(&batch));

                    for (index, (update, has_code)) in batch.iter().zip(update_has_code).enumerate()
                    {
                        let (hashed_address, parent_state) =
                            match hashed_address_cache.entry(update.address) {
                                Entry::Occupied(e) => (*e.get(), None),
                                Entry::Vacant(e) => {
                                    let hashed = keccak(update.address);
                                    e.insert(hashed);
                                    (
                                        hashed,
                                        ethrex_vm::backends::LevmDatabase::cached_account_state(
                                            block_cache,
                                            update.address,
                                        )
                                        .filter(|_| {
                                            trie_ctx.live_reads_consistent_since(cache_commit_gen)
                                        }),
                                    )
                                }
                            };

                        let (info, storage) = if update.removed {
                            (Some(Default::default()), ProcessAccountStorage::Empty)
                        } else if update.added_storage.is_empty() {
                            (update.info.clone(), ProcessAccountStorage::Empty)
                        } else {
                            (
                                update.info.clone(),
                                ProcessAccountStorage::Shared {
                                    batch: Arc::clone(&batch),
                                    index,
                                },
                            )
                        };

                        if update.removed || update.removed_storage || !storage.is_empty() {
                            has_storage.insert(hashed_address);
                        }

                        let bucket = hashed_address.as_fixed_bytes()[0] >> 4;
                        workers_tx[bucket as usize]
                            .send(WorkerRequest::ProcessAccount {
                                prefix: hashed_address,
                                parent_state,
                                info,
                                storage,
                                removed: update.removed,
                                removed_storage: update.removed_storage,
                                has_code,
                            })
                            .map_err(|e| StoreError::Custom(format!("send error: {e}")))?;
                    }
                } else {
                    for update in updates {
                        let (hashed_address, parent_state) =
                            match hashed_address_cache.entry(update.address) {
                                Entry::Occupied(e) => (*e.get(), None),
                                Entry::Vacant(e) => {
                                    let hashed = keccak(update.address);
                                    e.insert(hashed);
                                    (
                                        hashed,
                                        ethrex_vm::backends::LevmDatabase::cached_account_state(
                                            block_cache,
                                            update.address,
                                        )
                                        .filter(|_| {
                                            trie_ctx.live_reads_consistent_since(cache_commit_gen)
                                        }),
                                    )
                                }
                            };

                        let (info, code, storage) = if update.removed {
                            (Some(Default::default()), None, ProcessAccountStorage::Empty)
                        } else if update.added_storage.is_empty() {
                            (update.info, update.code, ProcessAccountStorage::Empty)
                        } else {
                            (
                                update.info,
                                update.code,
                                ProcessAccountStorage::Owned(update.added_storage),
                            )
                        };

                        let has_code = code.is_some();
                        record_account_code(update.address, update.removed, info.as_ref(), code);

                        if update.removed || update.removed_storage || !storage.is_empty() {
                            has_storage.insert(hashed_address);
                        }

                        let bucket = hashed_address.as_fixed_bytes()[0] >> 4;
                        workers_tx[bucket as usize]
                            .send(WorkerRequest::ProcessAccount {
                                prefix: hashed_address,
                                parent_state,
                                info,
                                storage,
                                removed: update.removed,
                                removed_storage: update.removed_storage,
                                has_code,
                            })
                            .map_err(|e| StoreError::Custom(format!("send error: {e}")))?;
                    }
                }
            }

            // Execution has finished streaming updates: lift the NUC merkle concurrency gate
            // immediately and wake any waiting shard workers so queued drain work runs at full
            // 16-shard parallelism without waiting for the `RoutingDone` barrier.
            if let Some(gate) = merkle_exec_gate_ref {
                gate.release_all();
            }

            // Send FinishRouting — workers self-synchronize via RoutingDone exchange.
            for tx in &workers_tx {
                tx.send(WorkerRequest::FinishRouting)
                    .map_err(|e| StoreError::Custom(format!("send error: {e}")))?;
            }

            // Send MerklizeAccounts for no-storage accounts.
            let mut early_batches: [Vec<H256>; 16] = Default::default();
            for hashed_account in hashed_address_cache.values() {
                if !has_storage.contains(hashed_account) {
                    let bucket = hashed_account.as_fixed_bytes()[0] >> 4;
                    early_batches[bucket as usize].push(*hashed_account);
                }
            }
            for (i, batch) in early_batches.into_iter().enumerate() {
                if !batch.is_empty() {
                    workers_tx[i]
                        .send(WorkerRequest::MerklizeAccounts { accounts: batch })
                        .map_err(|e| StoreError::Custom(format!("send error: {e}")))?;
                }
            }

            // Send CollectState immediately — workers defer until collection is done.
            let mut storage_updates: Vec<(H256, Vec<TrieNode>)> = Default::default();
            let (gatherer_tx, gatherer_rx) = channel();
            for tx in &workers_tx {
                tx.send(WorkerRequest::CollectState {
                    tx: gatherer_tx.clone(),
                })
                .map_err(|e| StoreError::Custom(format!("send error: {e}")))?;
            }
            drop(gatherer_tx);
            drop(workers_tx);

            let mut root = BranchNode::default();
            let mut collected: Vec<CollectedStateMsg> = Vec::with_capacity(16);
            let mut total_state_nodes = 0usize;
            let mut total_storage_nodes = 0usize;
            for msg in gatherer_rx {
                total_state_nodes += msg.state_nodes.len();
                total_storage_nodes += msg.storage_nodes.len();
                collected.push(msg);
            }
            let mut state_updates = Vec::with_capacity(total_state_nodes + 1);
            storage_updates.reserve(total_storage_nodes);
            let mut storage_roots = Vec::new();
            let mut hashed_prior_storage_roots = Vec::new();
            let mut prior_code_by_hashed: FxHashMap<H256, H256> = Default::default();
            for CollectedStateMsg {
                index,
                subroot,
                state_nodes,
                storage_nodes,
                storage_roots: worker_roots,
                prior_storage_roots: worker_prior_roots,
                prior_code_hashes: worker_prior_codes,
            } in collected
            {
                storage_updates.extend(storage_nodes);
                state_updates.extend(state_nodes);
                storage_roots.extend(worker_roots);
                hashed_prior_storage_roots.extend(worker_prior_roots);
                prior_code_by_hashed.extend(worker_prior_codes);
                root.choices[index as usize] = subroot.choices[index as usize].clone();
            }

            let prior_storage_roots = if hashed_prior_storage_roots.is_empty() {
                Vec::new()
            } else {
                let hash_to_addr: FxHashMap<H256, Address> = hashed_address_cache
                    .iter()
                    .map(|(&addr, &hashed)| (hashed, addr))
                    .collect();
                hashed_prior_storage_roots
                    .into_iter()
                    .filter_map(|(hashed, root)| {
                        hash_to_addr.get(&hashed).copied().map(|addr| (addr, root))
                    })
                    .collect()
            };

            let collapsed = collapse_root_node(&trie_ctx, None, root)?;
            let state_trie_hash = if let Some(root) = collapsed {
                let mut root = NodeRef::from(root);
                let hash =
                    root.commit_sequential(Nibbles::default(), &mut state_updates, &NativeCrypto);
                defer_drop(root);
                hash.finalize(&NativeCrypto)
            } else {
                state_updates.push((Nibbles::default(), vec![RLP_NULL]));
                *EMPTY_TRIE_HASH
            };

            let accumulated_updates = accumulator.map(|acc| acc.into_values().collect());
            let mut code_updates: Vec<(H256, Code)> =
                Vec::with_capacity(latest_code_by_account.len());
            for (addr, (code_hash, code)) in latest_code_by_account {
                let unchanged_from_parent = hashed_address_cache
                    .get(&addr)
                    .and_then(|hashed| prior_code_by_hashed.get(hashed))
                    .is_some_and(|&prior| prior == code_hash);
                if !unchanged_from_parent {
                    code_updates.push((code_hash, code));
                }
            }

            Ok((
                AccountUpdatesList {
                    state_trie_hash,
                    state_updates,
                    storage_updates,
                    code_updates,
                },
                accumulated_updates,
                storage_roots,
                prior_storage_roots,
                flat_write_batches.unwrap_or_default(),
            ))
        });

        // Surface any worker errors captured by the watcher task.
        if let Some(err) = watcher_error.lock().expect("watcher mutex poisoned").take() {
            return Err(err);
        }

        result
    }

    /// Validation path synthesizes `BalSynthesisItem`s from the input BAL pre-execution and
    /// merkleizes optimistically in parallel with EVM execution. Two gates guard the result:
    /// (1) the EIP-7928 `block_access_list_hash` commitment check, and
    /// (2) the downstream `state_root` comparison against the block header. The parallel
    /// path returns `produced_bal = None` (the header BAL drives execution rather than being
    /// rebuilt), so gate (1) compares `keccak(rlp(header_bal))` against the header commitment
    /// directly in the execution thread; the sequential path runs the same gate against the
    /// rebuilt BAL. On any mismatch the optimistic merkle output is discarded via `?` on the
    /// execution thread's join result.
    #[instrument(
        level = "trace",
        name = "Trie update (BAL)",
        skip_all,
        fields(namespace = "block_execution")
    )]
    fn handle_merkleization_bal_from_updates(
        &self,
        prepared: SeededHashMap<Address, BalSynthesisItem>,
        parent_header: &BlockHeader,
        report_storage_roots: bool,
        block_cache: &CachingDatabase,
        cache_commit_gen: u64,
    ) -> Result<(AccountUpdatesList, Vec<(H256, H256)>), StoreError> {
        self.handle_merkleization_bal_from_updates_inner(
            prepared,
            parent_header,
            report_storage_roots,
            block_cache,
            cache_commit_gen,
            #[cfg(test)]
            None,
        )
    }

    fn handle_merkleization_bal_from_updates_inner(
        &self,
        prepared: SeededHashMap<Address, BalSynthesisItem>,
        parent_header: &BlockHeader,
        report_storage_roots: bool,
        block_cache: &CachingDatabase,
        cache_commit_gen: u64,
        #[cfg(test)] test_counters: Option<&BalCacheTestCounters>,
    ) -> Result<(AccountUpdatesList, Vec<(H256, H256)>), StoreError> {
        const NUM_WORKERS: usize = 16;
        // Accounts with at least this many storage slot updates are sharded
        // across 16 workers inside `compute_sharded_storage_root` instead of
        // being handled by Stage B. When hot_indices is empty the Stage B path
        // is unchanged.
        const STORAGE_SHARD_THRESHOLD: usize = 2048;
        let parent_state_root = parent_header.state_root;
        let trie_ctx = self.storage.open_trie_read_context(parent_state_root)?;

        // Batch-hash addresses via SIMD Keccak-256. Bytecode updates are collected in
        // Stage C from the shard workers' existing parent state-trie reads so no extra
        // serial parent-account lookups are issued.
        let accounts: Vec<(Address, H256, BalSynthesisItem)> = prepared
            .into_iter()
            .map(|(addr, item)| (addr, keccak(addr), item))
            .collect();

        // === Stage B: Parallel per-account storage root computation ===

        // Partition accounts: those with >= STORAGE_SHARD_THRESHOLD slots are
        // handled after Stage B via `compute_sharded_storage_root` (hot_indices).
        // The rest follow the normal Stage B greedy bin-packing path (normal_indices).
        // When hot_indices is empty the behavior is byte-identical to the previous code.
        let mut normal_indices: Vec<usize> = Vec::new();
        let mut hot_indices: Vec<usize> = Vec::new();
        for (i, (_, _, item)) in accounts.iter().enumerate() {
            if item.added_storage.len() >= STORAGE_SHARD_THRESHOLD {
                hot_indices.push(i);
            } else {
                normal_indices.push(i);
            }
        }

        // Sort by storage weight (descending) for greedy bin packing.
        // Every item with real Stage B work MUST have weight >= 1: the greedy
        // algorithm does `bin_weights[min] += weight`, so weight-0 items never
        // change the bin weight and `min_by_key` keeps returning the same bin,
        // piling ALL of them into a single worker.
        // Synthesis never sets `removed`/`removed_storage`, so weight is purely
        // based on storage slot count.
        let mut work_indices: Vec<(usize, usize)> = normal_indices
            .iter()
            .map(|&i| {
                let item = &accounts[i].2;
                let weight = if !item.added_storage.is_empty() {
                    1.max(item.added_storage.len())
                } else {
                    0
                };
                (i, weight)
            })
            .collect();
        work_indices.sort_unstable_by_key(|a| std::cmp::Reverse(a.1));

        // Greedy bin packing into NUM_WORKERS bins
        let mut bins: Vec<Vec<usize>> = (0..NUM_WORKERS).map(|_| Vec::new()).collect();
        let mut bin_weights: Vec<usize> = vec![0; NUM_WORKERS];
        for (idx, weight) in work_indices {
            let min_bin = bin_weights
                .iter()
                .enumerate()
                .min_by_key(|(_, w)| **w)
                .expect("bin_weights is non-empty")
                .0;
            bins[min_bin].push(idx);
            bin_weights[min_bin] += weight;
        }

        // Compute storage roots in parallel on the persistent `merkle_pool` (avoiding per-block OS
        // thread spawns) with SIMD batched storage-key Keccak-256.
        let mut storage_roots: Vec<Option<H256>> = vec![None; accounts.len()];
        let mut storage_updates: Vec<(H256, Vec<TrieNode>)> = Vec::new();

        let active_bins: Vec<Vec<usize>> = bins.into_iter().filter(|b| !b.is_empty()).collect();
        if !active_bins.is_empty() {
            use rayon::prelude::*;
            let accounts_ref = &accounts;
            let trie_ctx_ref = &trie_ctx;
            let bin_results: Vec<Vec<(usize, H256, Vec<TrieNode>)>> =
                self.merkle_pool().install(|| {
                    active_bins
                        .into_par_iter()
                        .map(
                            |bin| -> Result<Vec<(usize, H256, Vec<TrieNode>)>, StoreError> {
                                let mut results: Vec<(usize, H256, Vec<TrieNode>)> = Vec::new();
                                // Lazily open one state trie per worker only if an account misses
                                // `block_cache` / `FlatStateCache`.
                                let mut state_trie: Option<Trie> = None;
                                for idx in bin {
                                    let (addr, hashed_address, item) = &accounts_ref[idx];
                                    if item.added_storage.is_empty() {
                                        continue;
                                    }

                                    let storage_root = match ethrex_vm::backends::LevmDatabase::cached_account_state(
                                        block_cache,
                                        *addr,
                                    )
                                    .filter(|_| {
                                        trie_ctx_ref.live_reads_consistent_since(cache_commit_gen)
                                    }) {
                                        Some(cached) => {
                                            #[cfg(test)]
                                            if let Some(c) = test_counters {
                                                c.stage_b_hits.fetch_add(1, Ordering::Release);
                                            }
                                            cached.storage_root
                                        }
                                        None => {
                                            #[cfg(test)]
                                            if let Some(c) = test_counters {
                                                c.stage_b_fallbacks.fetch_add(1, Ordering::Release);
                                            }
                                            let st = match state_trie.as_ref() {
                                                Some(st) => st,
                                                None => state_trie.insert(trie_ctx_ref.open_state_trie()?),
                                            };
                                            match st.get(hashed_address.as_bytes())? {
                                                Some(rlp) => AccountState::decode(&rlp)?.storage_root,
                                                None => *EMPTY_TRIE_HASH,
                                            }
                                        }
                                    };
                                    let mut trie = trie_ctx_ref
                                        .open_storage_trie(*hashed_address, storage_root)?;

                                    // Pre-hash (SIMD batched when >= 2 slots) and sort by trie path
                                    // so per-slot inserts walk the node arena in order.
                                    let mut hashed_storage: Vec<(H256, U256)> = item
                                        .added_storage
                                        .iter()
                                        .map(|(k, v)| (keccak(k), *v))
                                        .collect();
                                    hashed_storage.sort_unstable_by_key(|a| a.0);

                                    if hashed_storage.len() >= STORAGE_PREFETCH_THRESHOLD {
                                        let paths: Vec<Nibbles> = hashed_storage
                                            .iter()
                                            .map(|(k, _)| Nibbles::from_bytes(k.as_bytes()))
                                            .collect();
                                        trie.prefetch_sorted(&paths)?;
                                    }

                                    for (hashed_key, value) in &hashed_storage {
                                        if value.is_zero() {
                                            trie.remove(hashed_key.as_bytes())?;
                                        } else {
                                            trie.insert(
                                                hashed_key.as_bytes().to_vec(),
                                                value.encode_to_vec(),
                                            )?;
                                        }
                                    }

                                    let (root_hash, nodes) =
                                        trie.collect_changes_since_last_hash(&NativeCrypto);
                                    results.push((idx, root_hash, nodes));
                                }
                                Ok(results)
                            },
                        )
                        .collect::<Result<Vec<_>, _>>()
                })?;

            for results in bin_results {
                for (idx, root_hash, nodes) in results {
                    storage_roots[idx] = Some(root_hash);
                    storage_updates.push((accounts[idx].1, nodes));
                }
            }
        }

        // === Stage B.5: Sharded storage root for hot accounts ===
        // Each call to compute_sharded_storage_root already saturates 16 cores,
        // so we process hot accounts sequentially. A parallel outer loop is a
        // future option if multi-hot-account blocks appear.
        // Skip the state-trie open entirely on the common path (no hot accounts).
        if !hot_indices.is_empty() {
            let mut state_trie: Option<Trie> = None;
            for idx in &hot_indices {
                let idx = *idx;
                let (addr, hashed_address, item) = &accounts[idx];
                let storage_root = match ethrex_vm::backends::LevmDatabase::cached_account_state(
                    block_cache,
                    *addr,
                )
                .filter(|_| trie_ctx.live_reads_consistent_since(cache_commit_gen))
                {
                    Some(cached) => {
                        #[cfg(test)]
                        if let Some(c) = test_counters {
                            c.stage_b5_hits.fetch_add(1, Ordering::Release);
                        }
                        cached.storage_root
                    }
                    None => {
                        #[cfg(test)]
                        if let Some(c) = test_counters {
                            c.stage_b5_fallbacks.fetch_add(1, Ordering::Release);
                        }
                        let st = match state_trie.as_ref() {
                            Some(st) => st,
                            None => state_trie.insert(trie_ctx.open_state_trie()?),
                        };
                        match st.get(hashed_address.as_bytes())? {
                            Some(rlp) => AccountState::decode(&rlp)?.storage_root,
                            None => *EMPTY_TRIE_HASH,
                        }
                    }
                };
                // Slots are sorted by hashed key inside compute_sharded_storage_root
                // to match Stage B's insert order (cache locality + identical node set).
                let hashed_storage: Vec<(H256, U256)> = item
                    .added_storage
                    .iter()
                    .map(|(k, v)| (keccak(k), *v))
                    .collect();
                let (root_hash, nodes) = compute_sharded_storage_root_with_ctx(
                    &trie_ctx,
                    *hashed_address,
                    storage_root,
                    &hashed_storage,
                )?;
                storage_roots[idx] = Some(root_hash);
                storage_updates.push((*hashed_address, nodes));
            }
        }

        // The roots written into the leaves of the accounts whose storage changed, for the
        // flat state cache.
        let reported_storage_roots: Vec<(H256, H256)> = if report_storage_roots {
            accounts
                .iter()
                .zip(&storage_roots)
                .filter_map(|((_, hashed_address, _), root)| {
                    root.map(|root| (*hashed_address, root))
                })
                .collect()
        } else {
            Vec::new()
        };

        // === Stage C: State trie update via 16 shard workers ===

        // Build per-shard work items
        let mut shards: Vec<Vec<BalStateWorkItem>> = (0..NUM_WORKERS).map(|_| Vec::new()).collect();
        for (idx, (_, hashed_address, item)) in accounts.iter().enumerate() {
            let bucket = (hashed_address.as_fixed_bytes()[0] >> 4) as usize;
            shards[bucket].push(BalStateWorkItem {
                account_idx: idx,
                hashed_address: *hashed_address,
                nonce: item.nonce,
                balance: item.balance,
                code_hash: item.code_hash,
                storage_root: storage_roots[idx],
            });
        }

        let mut root = BranchNode::default();
        let mut state_updates = Vec::new();

        // All 16 shard tasks must run on the persistent `merkle_pool`, even for empty shards:
        // each worker opens the parent state trie and returns its existing subtree so the root
        // can be correctly assembled via `collect_trie`.
        type BalShardResult = (Box<BranchNode>, Vec<TrieNode>, Vec<usize>);
        let shard_results: Vec<BalShardResult> = {
            use rayon::prelude::*;
            let trie_ctx_ref = &trie_ctx;
            self.merkle_pool().install(|| {
                shards
                    .into_par_iter()
                    .enumerate()
                    .map(
                        |(index, shard_items)| -> Result<BalShardResult, StoreError> {
                            let mut state_trie = trie_ctx_ref.open_state_trie()?;
                            let mut changed_code_indices = Vec::new();

                            if shard_items.len() >= STATE_SHARD_PREFETCH_THRESHOLD {
                                let mut addrs: Vec<H256> =
                                    shard_items.iter().map(|i| i.hashed_address).collect();
                                addrs.sort_unstable();
                                let paths: Vec<Nibbles> = addrs
                                    .iter()
                                    .map(|a| Nibbles::from_bytes(a.as_bytes()))
                                    .collect();
                                state_trie.prefetch_sorted(&paths)?;
                            }

                            for item in &shard_items {
                                let path = item.hashed_address.as_bytes();

                                // Load existing account state
                                let (mut account_state, existing_rlp) =
                                    match state_trie.get(path)? {
                                        Some(rlp) => {
                                            let state = AccountState::decode(&rlp)?;
                                            (state, Some(rlp))
                                        }
                                        None => (AccountState::default(), None),
                                    };
                                let prior_code_hash = account_state.code_hash;

                                if let Some(n) = item.nonce {
                                    account_state.nonce = n;
                                }
                                if let Some(b) = item.balance {
                                    account_state.balance = b;
                                }
                                if let Some(ch) = item.code_hash {
                                    account_state.code_hash = ch;
                                    if ch != *EMPTY_KECCAK_HASH && ch != prior_code_hash {
                                        changed_code_indices.push(item.account_idx);
                                    }
                                }
                                if let Some(storage_root) = item.storage_root {
                                    account_state.storage_root = storage_root;
                                }

                                // EIP-161: remove empty accounts (zero nonce, zero balance,
                                // empty code, empty storage) from the state trie.
                                if account_state != AccountState::default() {
                                    state_trie
                                        .insert(path.to_vec(), account_state.encode_to_vec())?;
                                } else {
                                    if let Some(rlp) = existing_rlp {
                                        // Materialize the trie path before removal so
                                        // collect_changes_since_last_hash records the diff.
                                        state_trie.insert(path.to_vec(), rlp)?;
                                    }
                                    state_trie.remove(path)?;
                                }
                            }

                            let (subroot, state_nodes) = collect_trie(index as u8, state_trie)
                                .map_err(|e| StoreError::Custom(format!("{e}")))?;
                            Ok((subroot, state_nodes, changed_code_indices))
                        },
                    )
                    .collect::<Result<Vec<_>, _>>()
            })?
        };

        let mut code_updates: Vec<(H256, Code)> = Vec::new();
        for (i, (subroot, state_nodes, shard_code_indices)) in shard_results.into_iter().enumerate()
        {
            state_updates.extend(state_nodes);
            root.choices[i] = subroot.choices[i].clone();
            for idx in shard_code_indices {
                let (_, _, item) = &accounts[idx];
                if let Some(ch) = item.code_hash
                    && let Some(ref code) = item.code
                {
                    code_updates.push((ch, code.clone()));
                }
            }
        }

        // === Stage D: Finalize root ===
        let state_trie_hash = if let Some(root) = collapse_root_node(&trie_ctx, None, root)? {
            let mut root = NodeRef::from(root);
            let hash =
                root.commit_sequential(Nibbles::default(), &mut state_updates, &NativeCrypto);
            defer_drop(root);
            hash.finalize(&NativeCrypto)
        } else {
            state_updates.push((Nibbles::default(), vec![RLP_NULL]));
            *EMPTY_TRIE_HASH
        };

        Ok((
            AccountUpdatesList {
                state_trie_hash,
                state_updates,
                storage_updates,
                code_updates,
            },
            reported_storage_roots,
        ))
    }

    pub async fn generate_witness_for_blocks(
        &self,
        blocks: &[Block],
    ) -> Result<ExecutionWitness, ChainError> {
        self.generate_witness_for_blocks_with_fee_configs(blocks, None)
            .await
    }

    pub async fn generate_witness_for_blocks_with_fee_configs(
        &self,
        blocks: &[Block],
        fee_configs: Option<&[FeeConfig]>,
    ) -> Result<ExecutionWitness, ChainError> {
        let (witness, _bals) = self
            .generate_witness_and_bal_for_blocks_with_fee_configs(blocks, fee_configs)
            .await?;
        Ok(witness)
    }

    pub async fn generate_witness_and_bal_for_blocks_with_fee_configs(
        &self,
        blocks: &[Block],
        fee_configs: Option<&[FeeConfig]>,
    ) -> Result<(ExecutionWitness, Vec<Option<BlockAccessList>>), ChainError> {
        let first_block_header = &blocks
            .first()
            .ok_or(ChainError::WitnessGeneration(
                "Empty block batch".to_string(),
            ))?
            .header;

        // Get state at previous block
        let trie = self
            .storage
            .state_trie(first_block_header.parent_hash)
            .map_err(|_| ChainError::ParentStateNotFound)?
            .ok_or(ChainError::ParentStateNotFound)?;
        let initial_state_root = trie.hash_no_commit(&NativeCrypto);

        let (mut current_trie_witness, mut trie) = TrieLogger::open_trie(trie);

        // For each block, a new TrieLogger will be opened, each containing the
        // witness accessed during the block execution. We need to accumulate
        // all the nodes accessed during the entire batch execution.
        let mut accumulated_state_trie_witness = current_trie_witness
            .lock()
            .map_err(|_| {
                ChainError::WitnessGeneration("Failed to lock state trie witness".to_string())
            })?
            .clone();

        let mut touched_account_storage_slots = BTreeMap::new();
        // This will become the state trie + storage trie
        let mut used_trie_nodes = Vec::new();

        // Store the root node in case the block is empty and the witness does not record any nodes
        let root_node = trie.root_node().map_err(|_| {
            ChainError::WitnessGeneration("Failed to get root state node".to_string())
        })?;

        let mut blockhash_opcode_references = HashMap::new();
        let mut codes = Vec::new();
        let mut block_access_lists: Vec<Option<BlockAccessList>> = Vec::with_capacity(blocks.len());

        for (i, block) in blocks.iter().enumerate() {
            let parent_hash = block.header.parent_hash;
            let parent_header = self
                .storage
                .get_block_header_by_hash(parent_hash)
                .map_err(ChainError::StoreError)?
                .ok_or(ChainError::ParentNotFound)?;

            // This assumes that the user has the necessary state stored already,
            // so if the user only has the state previous to the first block, it
            // will fail in the second iteration of this for loop. To ensure this,
            // doesn't fail, later in this function we store the new state after
            // re-execution.
            let vm_db: DynVmDatabase =
                Box::new(StoreVmDatabase::new(self.storage.clone(), parent_header)?);

            let logger = Arc::new(DatabaseLogger::new(Arc::new(vm_db)));

            let mut vm = match self.options.r#type {
                BlockchainType::L1 => {
                    Evm::new_from_db_for_l1(logger.clone(), ethrex_crypto::native_crypto_arc())
                }
                BlockchainType::L2(_) => {
                    let l2_config = match fee_configs {
                        Some(fee_configs) => {
                            fee_configs.get(i).ok_or(ChainError::WitnessGeneration(
                                "FeeConfig not found for witness generation".to_string(),
                            ))?
                        }
                        None => Err(ChainError::WitnessGeneration(
                            "L2Config not found for witness generation".to_string(),
                        ))?,
                    };
                    Evm::new_from_db_for_l2(
                        logger.clone(),
                        *l2_config,
                        ethrex_crypto::native_crypto_arc(),
                    )
                }
            };
            // I2: witness-gen must attach the stateless validator too, so
            // re-executing an L1 block that itself contains an EXECUTE call
            // (native-rollup advance) does not fail with "requires a
            // StatelessValidator". Mirrors the sibling paths at the other
            // `new_from_db_for_l1` sites (block import + witness gen).
            attach_stateless_validator(&mut vm);

            // Re-execute block with logger
            let (execution_result, bal) = vm.execute_block(block)?;
            block_access_lists.push(bal);

            // Gather account updates
            let account_updates = vm.get_state_transitions()?;

            let mut state_accessed = logger
                .state_accessed
                .lock()
                .map_err(|_e| {
                    ChainError::WitnessGeneration("Failed to execute with witness".to_string())
                })?
                .clone();

            // Deduplicate storage keys while preserving access order
            for keys in state_accessed.values_mut() {
                let mut seen = HashSet::new();
                keys.retain(|k| seen.insert(*k));
            }

            for (account, acc_keys) in state_accessed.iter() {
                let slots: &mut Vec<H256> =
                    touched_account_storage_slots.entry(*account).or_default();
                slots.extend(acc_keys.iter().copied());
            }

            // Get the used block hashes from the logger
            let logger_block_hashes = logger
                .block_hashes_accessed
                .lock()
                .map_err(|_e| {
                    ChainError::WitnessGeneration("Failed to get block hashes".to_string())
                })?
                .clone();

            blockhash_opcode_references.extend(logger_block_hashes);

            // Access all the accounts needed for withdrawals
            if let Some(withdrawals) = block.body.withdrawals.as_ref() {
                for withdrawal in withdrawals {
                    trie.get(&hash_address(&withdrawal.address)).map_err(|_e| {
                        ChainError::Custom("Failed to access account from trie".to_string())
                    })?;
                }
            }

            let mut used_storage_tries = HashMap::new();

            // Access all the accounts from the initial trie
            // Record all the storage nodes for the initial state
            for (account, acc_keys) in state_accessed.iter() {
                // Access the account from the state trie to record the nodes used to access it
                trie.get(&hash_address(account)).map_err(|_e| {
                    ChainError::WitnessGeneration("Failed to access account from trie".to_string())
                })?;
                // Get storage trie at before updates
                if !acc_keys.is_empty()
                    && let Ok(Some(storage_trie)) = self.storage.storage_trie(parent_hash, *account)
                {
                    let (storage_trie_witness, storage_trie) = TrieLogger::open_trie(storage_trie);
                    // Access all the keys
                    for storage_key in acc_keys {
                        let hashed_key = hash_key(storage_key);
                        storage_trie.get(&hashed_key).map_err(|_e| {
                            ChainError::WitnessGeneration(
                                "Failed to access storage key".to_string(),
                            )
                        })?;
                    }
                    // Store the tries to reuse when applying account updates
                    used_storage_tries.insert(*account, (storage_trie_witness, storage_trie));
                }
            }

            // Store all the accessed evm bytecodes, each once.
            let accessed_codes =
                unique_code_hashes(&logger.code_accessed.lock().map_err(|_e| {
                    ChainError::WitnessGeneration("Failed to gather used bytecodes".to_string())
                })?);
            for code_hash in &accessed_codes {
                let code = self
                    .storage
                    .get_account_code(*code_hash)
                    .map_err(|_e| {
                        ChainError::WitnessGeneration("Failed to get account code".to_string())
                    })?
                    .ok_or(ChainError::WitnessGeneration(
                        "Failed to get account code".to_string(),
                    ))?;
                codes.push(code.code().to_vec());
            }

            // Apply account updates to the trie recording all the necessary nodes to do so
            let (storage_tries_after_update, account_updates_list) =
                self.storage.apply_account_updates_from_trie_with_witness(
                    trie,
                    &account_updates,
                    used_storage_tries,
                )?;

            // We cannot ensure that the users of this function have the necessary
            // state stored, so in order for it to not assume anything, we update
            // the storage with the new state after re-execution
            self.store_block(block.clone(), account_updates_list, execution_result)?;

            for (address, (witness, _storage_trie)) in storage_tries_after_update {
                let mut witness = witness.lock().map_err(|_| {
                    ChainError::WitnessGeneration("Failed to lock storage trie witness".to_string())
                })?;
                let witness = std::mem::take(&mut *witness);
                let witness = witness.into_values().collect::<Vec<_>>();
                used_trie_nodes.extend_from_slice(&witness);
                touched_account_storage_slots.entry(address).or_default();
            }

            let (new_state_trie_witness, updated_trie) = TrieLogger::open_trie(
                self.storage
                    .state_trie(block.header.hash())
                    .map_err(|_| ChainError::ParentStateNotFound)?
                    .ok_or(ChainError::ParentStateNotFound)?,
            );

            // Use the updated state trie for the next block
            trie = updated_trie;

            for state_trie_witness in current_trie_witness
                .lock()
                .map_err(|_| {
                    ChainError::WitnessGeneration("Failed to lock state trie witness".to_string())
                })?
                .iter()
            {
                accumulated_state_trie_witness
                    .insert(*state_trie_witness.0, state_trie_witness.1.clone());
            }

            current_trie_witness = new_state_trie_witness;
        }

        used_trie_nodes.extend_from_slice(&Vec::from_iter(
            accumulated_state_trie_witness.into_values(),
        ));

        // If the witness is empty at least try to store the root
        if used_trie_nodes.is_empty()
            && let Some(root) = root_node
        {
            used_trie_nodes.push((*root).clone());
        }

        // - We now need necessary block headers, these go from the first block referenced (via BLOCKHASH or just the first block to execute) up to the parent of the last block to execute.
        let mut block_headers_bytes = Vec::new();

        let first_blockhash_opcode_number = blockhash_opcode_references.keys().min();
        let first_needed_block_hash = first_blockhash_opcode_number
            .and_then(|n| {
                (*n < first_block_header.number.saturating_sub(1))
                    .then(|| blockhash_opcode_references.get(n))?
                    .copied()
            })
            .unwrap_or(first_block_header.parent_hash);

        // At the beginning this is the header of the last block to execute.
        let mut current_header = blocks
            .last()
            .ok_or_else(|| ChainError::WitnessGeneration("Empty batch".to_string()))?
            .header
            .clone();

        // Headers from latest - 1 until we reach first block header we need.
        // We do it this way because we want to fetch headers by hash, not by number
        while current_header.hash() != first_needed_block_hash {
            let parent_hash = current_header.parent_hash;
            let current_number = current_header.number - 1;

            current_header = self
                .storage
                .get_block_header_by_hash(parent_hash)?
                .ok_or_else(|| {
                    ChainError::WitnessGeneration(format!(
                        "Failed to get block {current_number} header"
                    ))
                })?;

            block_headers_bytes.push(current_header.encode_to_vec());
        }

        // Get initial state trie root and embed the rest of the trie into it
        let nodes: BTreeMap<H256, Node> = used_trie_nodes
            .into_iter()
            .map(|node| {
                (
                    node.compute_hash(&NativeCrypto).finalize(&NativeCrypto),
                    node,
                )
            })
            .collect();
        let state_trie_root = if let NodeRef::Node(state_trie_root, _) =
            Trie::get_embedded_root(&nodes, initial_state_root)?
        {
            Some((*state_trie_root).clone())
        } else {
            None
        };

        // Get all initial storage trie roots and embed the rest of the trie into it
        let state_trie = if let Some(state_trie_root) = &state_trie_root {
            Trie::new_temp_with_root(state_trie_root.clone().into())
        } else {
            Trie::new_temp()
        };
        let mut storage_trie_roots = BTreeMap::new();
        for address in touched_account_storage_slots.keys() {
            let hashed_address = hash_address(address);
            let hashed_address_h256 = H256::from_slice(&hashed_address);
            let Some(encoded_account) = state_trie.get(&hashed_address)? else {
                continue; // empty account, doesn't have a storage trie
            };
            let storage_root_hash = AccountState::decode(&encoded_account)?.storage_root;
            if storage_root_hash == *EMPTY_TRIE_HASH {
                continue; // empty storage trie
            }
            if !nodes.contains_key(&storage_root_hash) {
                continue; // storage trie isn't relevant to this execution
            }
            let node = Trie::get_embedded_root(&nodes, storage_root_hash)?;
            let NodeRef::Node(node, _) = node else {
                return Err(ChainError::Custom(
                    "execution witness does not contain non-empty storage trie".to_string(),
                ));
            };
            storage_trie_roots.insert(hashed_address_h256, (*node).clone());
        }

        Ok((
            ExecutionWitness {
                codes,
                block_headers_bytes,
                first_block_number: first_block_header.number,
                chain_config: self.storage.get_chain_config(),
                state_trie_root,
                storage_trie_roots,
            },
            block_access_lists,
        ))
    }

    pub fn generate_witness_from_account_updates(
        &self,
        account_updates: Vec<AccountUpdate>,
        block: &Block,
        parent_header: BlockHeader,
        logger: &DatabaseLogger,
    ) -> Result<ExecutionWitness, ChainError> {
        // Get state at previous block
        let trie = self
            .storage
            .state_trie(parent_header.hash())
            .map_err(|_| ChainError::ParentStateNotFound)?
            .ok_or(ChainError::ParentStateNotFound)?;
        let initial_state_root = trie.hash_no_commit(&NativeCrypto);

        let (trie_witness, trie) = TrieLogger::open_trie(trie);

        let mut touched_account_storage_slots = BTreeMap::new();
        // This will become the state trie + storage trie
        let mut used_trie_nodes = Vec::new();

        // Store the root node in case the block is empty and the witness does not record any nodes
        let root_node = trie.root_node().map_err(|_| {
            ChainError::WitnessGeneration("Failed to get root state node".to_string())
        })?;

        let mut codes = Vec::new();

        for account_update in &account_updates {
            touched_account_storage_slots.insert(
                account_update.address,
                account_update
                    .added_storage
                    .keys()
                    .cloned()
                    .collect::<Vec<H256>>(),
            );
        }

        // Get the used block hashes from the logger
        let blockhash_opcode_references = logger
            .block_hashes_accessed
            .lock()
            .map_err(|_e| ChainError::WitnessGeneration("Failed to get block hashes".to_string()))?
            .clone();

        // Access all the accounts needed for withdrawals
        if let Some(withdrawals) = block.body.withdrawals.as_ref() {
            for withdrawal in withdrawals {
                trie.get(&hash_address(&withdrawal.address)).map_err(|_e| {
                    ChainError::Custom("Failed to access account from trie".to_string())
                })?;
            }
        }

        let mut used_storage_tries = HashMap::new();

        // Access all the accounts from the initial trie
        // Record all the storage nodes for the initial state
        for (account, acc_keys) in logger
            .state_accessed
            .lock()
            .map_err(|_e| {
                ChainError::WitnessGeneration("Failed to execute with witness".to_string())
            })?
            .iter()
        {
            // Access the account from the state trie to record the nodes used to access it
            trie.get(&hash_address(account)).map_err(|_e| {
                ChainError::WitnessGeneration("Failed to access account from trie".to_string())
            })?;
            // Get storage trie at before updates
            if !acc_keys.is_empty()
                && let Ok(Some(storage_trie)) =
                    self.storage.storage_trie(parent_header.hash(), *account)
            {
                let (storage_trie_witness, storage_trie) = TrieLogger::open_trie(storage_trie);
                // Access all the keys
                for storage_key in acc_keys {
                    let hashed_key = hash_key(storage_key);
                    storage_trie.get(&hashed_key).map_err(|_e| {
                        ChainError::WitnessGeneration("Failed to access storage key".to_string())
                    })?;
                }
                // Store the tries to reuse when applying account updates
                used_storage_tries.insert(*account, (storage_trie_witness, storage_trie));
            }
        }

        // Store all the accessed evm bytecodes, each once.
        let accessed_codes = unique_code_hashes(&logger.code_accessed.lock().map_err(|_e| {
            ChainError::WitnessGeneration("Failed to gather used bytecodes".to_string())
        })?);
        for code_hash in &accessed_codes {
            let code = self
                .storage
                .get_account_code(*code_hash)
                .map_err(|_e| {
                    ChainError::WitnessGeneration("Failed to get account code".to_string())
                })?
                .ok_or(ChainError::WitnessGeneration(
                    "Failed to get account code".to_string(),
                ))?;
            codes.push(code.code().to_vec());
        }

        // Apply account updates to the trie recording all the necessary nodes to do so
        let (storage_tries_after_update, _account_updates_list) =
            self.storage.apply_account_updates_from_trie_with_witness(
                trie,
                &account_updates,
                used_storage_tries,
            )?;

        for (address, (witness, _storage_trie)) in storage_tries_after_update {
            let mut witness = witness.lock().map_err(|_| {
                ChainError::WitnessGeneration("Failed to lock storage trie witness".to_string())
            })?;
            let witness = std::mem::take(&mut *witness);
            let witness = witness.into_values().collect::<Vec<_>>();
            used_trie_nodes.extend_from_slice(&witness);
            touched_account_storage_slots.entry(address).or_default();
        }

        used_trie_nodes.extend_from_slice(&Vec::from_iter(
            trie_witness
                .lock()
                .map_err(|_| {
                    ChainError::WitnessGeneration("Failed to lock state trie witness".to_string())
                })?
                .clone()
                .into_values(),
        ));

        // If the witness is empty at least try to store the root
        if used_trie_nodes.is_empty()
            && let Some(root) = root_node
        {
            used_trie_nodes.push((*root).clone());
        }

        // - We now need necessary block headers, these go from the first block referenced (via BLOCKHASH or just the first block to execute) up to the parent of the last block to execute.
        let mut block_headers_bytes = Vec::new();

        let first_blockhash_opcode_number = blockhash_opcode_references.keys().min();
        let first_needed_block_hash = first_blockhash_opcode_number
            .and_then(|n| {
                (*n < block.header.number.saturating_sub(1))
                    .then(|| blockhash_opcode_references.get(n))?
                    .copied()
            })
            .unwrap_or(block.header.parent_hash);

        let mut current_header = block.header.clone();

        // Headers from latest - 1 until we reach first block header we need.
        // We do it this way because we want to fetch headers by hash, not by number
        while current_header.hash() != first_needed_block_hash {
            let parent_hash = current_header.parent_hash;
            let current_number = current_header.number - 1;

            current_header = self
                .storage
                .get_block_header_by_hash(parent_hash)?
                .ok_or_else(|| {
                    ChainError::WitnessGeneration(format!(
                        "Failed to get block {current_number} header"
                    ))
                })?;

            block_headers_bytes.push(current_header.encode_to_vec());
        }

        // Get initial state trie root and embed the rest of the trie into it
        let nodes: BTreeMap<H256, Node> = used_trie_nodes
            .into_iter()
            .map(|node| {
                (
                    node.compute_hash(&NativeCrypto).finalize(&NativeCrypto),
                    node,
                )
            })
            .collect();
        let state_trie_root = if let NodeRef::Node(state_trie_root, _) =
            Trie::get_embedded_root(&nodes, initial_state_root)?
        {
            Some((*state_trie_root).clone())
        } else {
            None
        };

        // Get all initial storage trie roots and embed the rest of the trie into it
        let state_trie = if let Some(state_trie_root) = &state_trie_root {
            Trie::new_temp_with_root(state_trie_root.clone().into())
        } else {
            Trie::new_temp()
        };
        let mut storage_trie_roots = BTreeMap::new();
        for address in touched_account_storage_slots.keys() {
            let hashed_address = hash_address(address);
            let hashed_address_h256 = H256::from_slice(&hashed_address);
            let Some(encoded_account) = state_trie.get(&hashed_address)? else {
                continue; // empty account, doesn't have a storage trie
            };
            let storage_root_hash = AccountState::decode(&encoded_account)?.storage_root;
            if storage_root_hash == *EMPTY_TRIE_HASH {
                continue; // empty storage trie
            }
            if !nodes.contains_key(&storage_root_hash) {
                continue; // storage trie isn't relevant to this execution
            }
            let node = Trie::get_embedded_root(&nodes, storage_root_hash)?;
            let NodeRef::Node(node, _) = node else {
                return Err(ChainError::Custom(
                    "execution witness does not contain non-empty storage trie".to_string(),
                ));
            };
            storage_trie_roots.insert(hashed_address_h256, (*node).clone());
        }

        Ok(ExecutionWitness {
            codes,
            block_headers_bytes,
            first_block_number: block.header.number,
            chain_config: self.storage.get_chain_config(),
            state_trie_root,
            storage_trie_roots,
        })
    }

    #[instrument(
        level = "trace",
        name = "Block DB update",
        skip_all,
        fields(namespace = "block_execution")
    )]
    pub fn store_block(
        &self,
        block: Block,
        account_updates_list: AccountUpdatesList,
        execution_result: BlockExecutionResult,
    ) -> Result<(), ChainError> {
        // Live path: commit by the canonical safe-commit gate (see `commit_depth`).
        self.store_block_with_depth(block, account_updates_list, execution_result, None)
    }

    /// Like [`Self::store_block`] but with an explicit trie-layer commit strategy.
    ///
    /// `commit_depth`:
    /// - `None`: live block-by-block execution (`newPayload`); commit by the canonical
    ///   `head - DB_COMMIT_THRESHOLD` safe-commit root so non-canonical state is never persisted.
    /// - `Some(depth)`: single-canonical-chain execution (batch import, full sync, startup
    ///   state regeneration); commit every layer deeper than `depth`, bounding in-memory layers.
    pub fn store_block_with_depth(
        &self,
        block: Block,
        account_updates_list: AccountUpdatesList,
        execution_result: BlockExecutionResult,
        commit_depth: Option<usize>,
    ) -> Result<(), ChainError> {
        self.store_block_with_depth_and_parent_root(
            block,
            account_updates_list,
            execution_result,
            commit_depth,
            None,
        )
    }

    fn store_pipeline_block_with_depth_and_parent_root(
        &self,
        block: PipelineBlock,
        account_updates_list: AccountUpdatesList,
        execution_result: BlockExecutionResult,
        commit_depth: Option<usize>,
        parent_state_root: Option<H256>,
        expected_reorg_epoch: Option<u64>,
    ) -> Result<(), ChainError> {
        // Check state root matches the one in block header
        validate_state_root(&block.block().header, account_updates_list.state_trie_hash)?;

        match block {
            PipelineBlock::Decoded(arc) => match Arc::try_unwrap(arc) {
                Ok(decoded) => {
                    let update_batch = UpdateBatch {
                        account_updates: account_updates_list.state_updates,
                        storage_updates: account_updates_list.storage_updates,
                        receipts: vec![(decoded.block().hash(), execution_result.receipts)],
                        blocks: Vec::new(),
                        code_updates: account_updates_list.code_updates,
                        commit_depth,
                        wait_for_flush: false,
                    };
                    self.storage
                        .store_decoded_block_updates_with_reorg_epoch(
                            update_batch,
                            decoded,
                            parent_state_root,
                            expected_reorg_epoch,
                        )
                        .map_err(|e| e.into())
                }
                Err(arc) => self.store_block_with_depth_and_parent_root_and_reorg_epoch(
                    arc.block().clone(),
                    account_updates_list,
                    execution_result,
                    commit_depth,
                    parent_state_root,
                    expected_reorg_epoch,
                ),
            },
            PipelineBlock::Raw(arc) => match Arc::try_unwrap(arc) {
                Ok(sealed) => {
                    let update_batch = UpdateBatch {
                        account_updates: account_updates_list.state_updates,
                        storage_updates: account_updates_list.storage_updates,
                        receipts: vec![(sealed.block().hash(), execution_result.receipts)],
                        blocks: Vec::new(),
                        code_updates: account_updates_list.code_updates,
                        commit_depth,
                        wait_for_flush: false,
                    };
                    self.storage
                        .store_sealed_block_updates_with_reorg_epoch(
                            update_batch,
                            sealed,
                            parent_state_root,
                            expected_reorg_epoch,
                        )
                        .map_err(|e| e.into())
                }
                Err(arc) => self.store_block_with_depth_and_parent_root_and_reorg_epoch(
                    arc.block().clone(),
                    account_updates_list,
                    execution_result,
                    commit_depth,
                    parent_state_root,
                    expected_reorg_epoch,
                ),
            },
        }
    }

    fn store_block_with_depth_and_parent_root(
        &self,
        block: Block,
        account_updates_list: AccountUpdatesList,
        execution_result: BlockExecutionResult,
        commit_depth: Option<usize>,
        parent_state_root: Option<H256>,
    ) -> Result<(), ChainError> {
        self.store_block_with_depth_and_parent_root_and_reorg_epoch(
            block,
            account_updates_list,
            execution_result,
            commit_depth,
            parent_state_root,
            None,
        )
    }

    fn store_block_with_depth_and_parent_root_and_reorg_epoch(
        &self,
        block: Block,
        account_updates_list: AccountUpdatesList,
        execution_result: BlockExecutionResult,
        commit_depth: Option<usize>,
        parent_state_root: Option<H256>,
        expected_reorg_epoch: Option<u64>,
    ) -> Result<(), ChainError> {
        // Check state root matches the one in block header
        validate_state_root(&block.header, account_updates_list.state_trie_hash)?;

        let update_batch = UpdateBatch {
            account_updates: account_updates_list.state_updates,
            storage_updates: account_updates_list.storage_updates,
            receipts: vec![(block.hash(), execution_result.receipts)],
            blocks: vec![block],
            code_updates: account_updates_list.code_updates,
            commit_depth,
            // Per-block path: stage inline and flush asynchronously so the next block's
            // execution overlaps this block's flush without waiting on in-flight commits.
            wait_for_flush: false,
        };

        match parent_state_root {
            Some(root) => self
                .storage
                .store_block_updates_with_parent_state_root_and_reorg_epoch(
                    update_batch,
                    root,
                    expected_reorg_epoch,
                ),
            None => self.storage.store_block_updates(update_batch),
        }
        .map_err(|e| e.into())
    }

    pub fn add_block(&self, block: Block) -> Result<(), ChainError> {
        let since = Instant::now();
        let (res, updates) = self.execute_block(&block)?;
        let executed = Instant::now();

        // Apply the account updates over the last block's state and compute the new state root
        let account_updates_list = self
            .storage
            .apply_account_updates_batch(block.header.parent_hash, &updates)?
            .ok_or(ChainError::ParentStateNotFound)?;

        let (gas_used, gas_limit, block_number, transactions_count) = (
            block.header.gas_used,
            block.header.gas_limit,
            block.header.number,
            block.body.transactions.len(),
        );

        let merkleized = Instant::now();
        let result = self.store_block(block, account_updates_list, res);
        let stored = Instant::now();

        if self.options.perf_logs_enabled {
            Self::print_add_block_logs(
                gas_used,
                gas_limit,
                block_number,
                transactions_count,
                since,
                executed,
                merkleized,
                stored,
            );
        }
        result
    }

    pub fn add_block_pipeline(
        &self,
        block: Block,
        bal: Option<Arc<BlockAccessList>>,
    ) -> Result<(), ChainError> {
        let (_, _, result) = self.add_block_pipeline_inner(
            PipelineBlock::raw(block),
            bal,
            false,
            None,
            None,
            BodyCheck::Verify,
            None,
        )?;
        result
    }

    /// Same as [`add_block_pipeline`] but for single-canonical-chain re-execution
    /// (startup state regeneration, full-sync block-by-block, block import): commits
    /// trie layers by depth (`commit_depth`) instead of the canonical safe-commit gate,
    /// bounding in-memory layers to ~`commit_depth`. Only sound because these paths extend
    /// a single canonical chain with no competing forks. Must NOT be used for live
    /// `newPayload`. Returns the BAL produced during execution (see
    /// [`add_block_pipeline_bal`]). A BAL validation failure is retried once without the
    /// supplied list so the sequential path determines the block's verdict.
    pub fn add_block_pipeline_bounded(
        &self,
        block: Block,
        bal: Option<Arc<BlockAccessList>>,
        commit_depth: usize,
    ) -> Result<Option<BlockAccessList>, ChainError> {
        self.add_sealed_block_pipeline_bounded(SealedBlock::new(block), bal, commit_depth)
    }

    /// Same as [`add_block_pipeline_bounded`]; always validates the sealed body before import so
    /// a raw `Block` with stale public caches cannot bypass body commitment checks. Callers that
    /// already validated an immutable [`SealedBlock`] via [`SealedBlock::new_validated`] can use
    /// [`Self::add_sealed_block_pipeline_bounded`] to avoid rebuilding the transactions trie.
    pub fn add_block_pipeline_bounded_verified(
        &self,
        block: Block,
        bal: Option<Arc<BlockAccessList>>,
        commit_depth: usize,
    ) -> Result<Option<BlockAccessList>, ChainError> {
        self.add_sealed_block_pipeline_bounded(SealedBlock::new(block), bal, commit_depth)
    }

    /// Bounded pipeline import for a [`SealedBlock`], skipping body re-validation only when the
    /// immutable [`SealedBlock`] itself carries a [`SealedBlock::new_validated`] proof, and
    /// reusing its private canonical transaction encodings across hashing and storage persistence.
    /// Returns the store's current parity-encoded reorg flush generation so full-sync batch
    /// callers can snapshot it before executing a batch and pass it to
    /// [`Self::add_block_pipeline_bounded_with_reorg_epoch`].
    pub fn reorg_flush_epoch(&self) -> u64 {
        self.storage.reorg_flush_epoch()
    }

    /// Same as [`add_block_pipeline_bounded`], pinning the entire import to a pre-captured
    /// [`Store::reorg_flush_epoch`] so a multi-block full-sync batch aborts immediately if a
    /// concurrent reorg switches branches mid-batch.
    pub fn add_block_pipeline_bounded_with_reorg_epoch(
        &self,
        block: Block,
        bal: Option<Arc<BlockAccessList>>,
        commit_depth: usize,
        expected_reorg_epoch: u64,
    ) -> Result<Option<BlockAccessList>, ChainError> {
        self.add_sealed_block_pipeline_bounded_with_reorg_epoch(
            SealedBlock::new(block),
            bal,
            commit_depth,
            Some(expected_reorg_epoch),
        )
    }

    pub fn add_sealed_block_pipeline_bounded(
        &self,
        block: SealedBlock,
        bal: Option<Arc<BlockAccessList>>,
        commit_depth: usize,
    ) -> Result<Option<BlockAccessList>, ChainError> {
        self.add_sealed_block_pipeline_bounded_with_reorg_epoch(block, bal, commit_depth, None)
    }

    fn add_sealed_block_pipeline_bounded_with_reorg_epoch(
        &self,
        block: SealedBlock,
        bal: Option<Arc<BlockAccessList>>,
        commit_depth: usize,
        expected_reorg_epoch: Option<u64>,
    ) -> Result<Option<BlockAccessList>, ChainError> {
        let body_check = if block.is_body_verified() {
            BodyCheck::DerivedFromBody
        } else {
            BodyCheck::Verify
        };
        let fallback_block = bal.as_ref().map(|_| block.clone());
        let (produced_bal, _, result) = match self.add_block_pipeline_inner(
            PipelineBlock::sealed(block),
            bal,
            false,
            Some(commit_depth),
            None,
            body_check,
            expected_reorg_epoch,
        ) {
            Ok(outcome) => outcome,
            Err(ChainError::EvmError(EvmError::Custom(_))) if fallback_block.is_some() => {
                let (produced_bal, _, result) = self.add_block_pipeline_inner(
                    PipelineBlock::sealed(
                        fallback_block.expect("fallback block was checked above"),
                    ),
                    None,
                    false,
                    Some(commit_depth),
                    None,
                    body_check,
                    expected_reorg_epoch,
                )?;
                result?;
                return Ok(produced_bal);
            }
            Err(error) => return Err(error),
        };
        result?;
        Ok(produced_bal)
    }

    /// Same as [`add_block_pipeline`] but also returns the BAL produced during execution.
    /// A BAL only exists from Amsterdam onward. On the parallel validation path the BAL
    /// comes from the header and drives execution rather than being rebuilt, so the
    /// returned value is `None`; the sequential path (block production or
    /// `--no-bal-parallel-exec`) rebuilds it and returns `Some(bal)`. Pre-Amsterdam blocks
    /// never record a BAL, so the returned value is always `None`.
    pub fn add_block_pipeline_bal(
        &self,
        block: Block,
        bal: Option<Arc<BlockAccessList>>,
    ) -> Result<Option<BlockAccessList>, ChainError> {
        let (produced_bal, _, result) = self.add_block_pipeline_inner(
            PipelineBlock::raw(block),
            bal,
            false,
            None,
            None,
            BodyCheck::Verify,
            None,
        )?;
        result?;
        Ok(produced_bal)
    }

    /// Pipeline entry for payload callers passing a raw [`Block`]: the caller has already looked
    /// the parent up, so it is passed in instead of read again. Returns the witness only when one
    /// was requested.
    ///
    /// Because a raw mutable [`Block`] carries no type-level proof that its header commitments
    /// were derived from its body, this entry point always runs full [`BodyCheck::Verify`].
    /// Engine RPC callers wanting to reuse decode-time hashes and skip re-hashing the derived
    /// transactions/withdrawals tries should pass a sealed [`DecodedBlock`] to
    /// [`Self::add_block_pipeline_from_decoded_payload`].
    pub fn add_block_pipeline_from_payload(
        &self,
        block: Block,
        bal: Option<Arc<BlockAccessList>>,
        parent_header: Option<BlockHeader>,
        collect_witness: bool,
    ) -> Result<Option<ExecutionWitness>, ChainError> {
        let (_, witness, result) = self.add_block_pipeline_inner(
            PipelineBlock::raw(block),
            bal,
            collect_witness,
            None,
            parent_header,
            BodyCheck::Verify,
            None,
        )?;
        result?;
        if !collect_witness {
            return Ok(None);
        }
        witness.map(Some).ok_or_else(|| {
            ChainError::Custom("Block executed with witness collection but produced none".into())
        })
    }

    /// Same as [`add_block_pipeline_from_payload`] for a sealed immutable [`DecodedBlock`],
    /// preserving decode-time verified transaction hashes across prewarm seeding, sender
    /// recovery, execution, and storage staging without allowing caller-supplied mismatched hints.
    ///
    /// Skips re-hashing the transactions/withdrawals tries ONLY when `decoded_block` was built via
    /// [`DecodedBlock::from_header_and_derived_body_with_trie`], which derives those commitments
    /// directly from the exact body it seals; publicly constructed `DecodedBlock::new` blocks
    /// always undergo full [`BodyCheck::Verify`].
    pub fn add_block_pipeline_from_decoded_payload(
        &self,
        decoded_block: DecodedBlock,
        bal: Option<Arc<BlockAccessList>>,
        parent_header: Option<BlockHeader>,
        collect_witness: bool,
    ) -> Result<Option<ExecutionWitness>, ChainError> {
        let body_check = if decoded_block.body_commitments_derived() {
            BodyCheck::DerivedFromBody
        } else {
            BodyCheck::Verify
        };
        let (_, witness, result) = self.add_block_pipeline_inner(
            PipelineBlock::Decoded(Arc::new(decoded_block)),
            bal,
            collect_witness,
            None,
            parent_header,
            body_check,
            None,
        )?;
        result?;
        if !collect_witness {
            return Ok(None);
        }
        witness.map(Some).ok_or_else(|| {
            ChainError::Custom("Block executed with witness collection but produced none".into())
        })
    }

    /// Same as [`add_block_pipeline`] but returns the execution witness produced
    /// while importing the block.
    pub fn add_block_pipeline_with_witness(
        &self,
        block: Block,
        bal: Option<Arc<BlockAccessList>>,
    ) -> Result<ExecutionWitness, ChainError> {
        let (_, witness, result) = self.add_block_pipeline_inner(
            PipelineBlock::raw(block),
            bal,
            true,
            None,
            None,
            BodyCheck::Verify,
            None,
        )?;
        result?;
        witness.ok_or_else(|| {
            ChainError::WitnessGeneration(
                "forced witness collection completed without producing a witness".to_string(),
            )
        })
    }

    /// Runs the full block pipeline (execute + merkleize + store).
    ///
    /// Returns a two-level Result:
    /// - Outer `Err`: pipeline couldn't start (e.g. parent header not found).
    /// - Inner `Result`: block storage outcome. The produced BAL is returned
    ///   even when storage fails, so callers like `add_block_pipeline_bal` can
    ///   retrieve it. Note: if *execution* itself fails (outer `Result`), the
    ///   BAL is not available.
    #[allow(clippy::too_many_arguments)]
    fn add_block_pipeline_inner(
        &self,
        pipeline_block: PipelineBlock,
        bal: Option<Arc<BlockAccessList>>,
        force_witness: bool,
        commit_depth: Option<usize>,
        parent_header: Option<BlockHeader>,
        body_check: BodyCheck,
        expected_reorg_epoch: Option<u64>,
    ) -> Result<AddBlockPipelineInnerResult, ChainError> {
        // For depth-based (`commit_depth: Some(_)`) imports, snapshot `reorg_flush_epoch` BEFORE
        // reading state or executing the block so a concurrent reorg that commits while the block
        // executes causes persistence to reject the superseded branch instead of stamping it with
        // the post-reorg epoch. Rejected/rolled-back `SYNCING` FCUs do not bump this epoch.
        let pre_exec_reorg_epoch = commit_depth
            .map(|_| expected_reorg_epoch.unwrap_or_else(|| self.storage.reorg_flush_epoch()));
        if let Some(epoch) = pre_exec_reorg_epoch
            && self.storage.reorg_flush_epoch() != epoch
        {
            return Err(StoreError::Custom(
                "depth-based block import superseded by concurrent reorg".to_string(),
            )
            .into());
        }
        // Validate if it can be the new head and find the parent. The engine path has
        // already read the parent while deciding whether the block is executable, so
        // it hands it over rather than having it read again here; recompute the supplied
        // parent header's digest directly from its current fields (bypassing any stale
        // cached `header.hash` OnceCell) before trusting it, and fall back to storage on
        // mismatch.
        let parent_header = match parent_header.and_then(|mut header| {
            header.hash = Default::default();
            (header.hash() == pipeline_block.block().header.parent_hash).then_some(header)
        }) {
            Some(header) => header,
            None => match find_parent_header(&pipeline_block.block().header, &self.storage) {
                Ok(header) => header,
                Err(_) => {
                    // If the parent is not present, we store it as pending.
                    self.storage
                        .add_pending_block(pipeline_block.into_block())?;
                    return Err(ChainError::ParentNotFound);
                }
            },
        };
        let block = pipeline_block.block();

        // Decided before execution because `parent_header` is moved below; the banner
        // itself is only logged once the block is stored.
        let parent_state_root = parent_header.state_root;
        let is_first_amsterdam_block = matches!(self.options.r#type, BlockchainType::L1)
            && !glamsterdam::shown()
            && glamsterdam::is_first_amsterdam_block(
                &self.storage.get_chain_config(),
                parent_header.timestamp,
                block.header.timestamp,
            );

        let should_store_witness = self.options.precompute_witnesses && self.is_synced();
        let collect_witness = should_store_witness || force_witness;

        let (mut vm, logger) = if collect_witness {
            // If witness pre-generation is enabled, we wrap the db with a logger
            // to track state access (block hashes, storage keys, codes) during execution
            // avoiding the need to re-execute the block later.
            let vm_db: DynVmDatabase = Box::new(StoreVmDatabase::new_with_unshared_state_view(
                self.storage.clone(),
                parent_header.clone(),
            )?);

            let logger = Arc::new(DatabaseLogger::new(Arc::new(vm_db)));

            let mut vm = match self.options.r#type.clone() {
                BlockchainType::L1 => {
                    Evm::new_from_db_for_l1(logger.clone(), ethrex_crypto::native_crypto_arc())
                }
                BlockchainType::L2(l2_config) => Evm::new_from_db_for_l2(
                    logger.clone(),
                    *l2_config.fee_config.read().map_err(|_| {
                        EvmError::Custom("Fee config lock was poisoned".to_string())
                    })?,
                    ethrex_crypto::native_crypto_arc(),
                ),
            };
            attach_stateless_validator(&mut vm);
            (vm, Some(logger))
        } else {
            let vm_db = StoreVmDatabase::new_with_unshared_state_view(
                self.storage.clone(),
                parent_header.clone(),
            )?;
            let vm = self.new_evm(vm_db)?;
            (vm, None)
        };

        // Keep a copy of the input BAL Arc for the post-execution BAL store call below.
        // `execute_block_pipeline` takes ownership; this clone is a cheap pointer bump.
        let input_bal = bal.clone();
        let (
            res,
            account_updates_list,
            accumulated_updates,
            produced_bal,
            merkle_queue_length,
            instants,
            warmer_duration,
            flat_state_changes,
        ) = {
            self.execute_block_pipeline(
                &pipeline_block,
                &parent_header,
                &mut vm,
                bal,
                collect_witness,
                body_check,
            )?
        };

        let (gas_used, gas_limit, block_number, transactions_count) = (
            block.header.gas_used,
            block.header.gas_limit,
            block.header.number,
            block.body.transactions.len(),
        );
        let block_hash = block.hash();

        let mut witness = None;
        if let Some(logger) = logger
            && let Some(account_updates) = accumulated_updates
        {
            let block_hash = block.hash();
            let generated_witness = self.generate_witness_from_account_updates(
                account_updates,
                block,
                parent_header,
                &logger,
            )?;
            match (should_store_witness, force_witness) {
                (true, true) => {
                    witness = Some(generated_witness.clone());
                    self.storage
                        .store_witness(block_hash, block_number, generated_witness)?;
                }
                (true, false) => {
                    self.storage
                        .store_witness(block_hash, block_number, generated_witness)?;
                }
                (false, true) => {
                    witness = Some(generated_witness);
                }
                (false, false) => {}
            }
        };

        // Store the block's BAL so peers can request it later without re-execution.
        // On the parallel Amsterdam validation path the BAL is supplied via the header
        // and `produced_bal` is None, so fall back to the validated incoming `bal`.
        // Pre-Amsterdam blocks have no BAL on either source, so nothing is stored.
        // Encode the BAL once: the same bytes are written to storage and sized for
        // the metric below, instead of encoding (and re-sorting) it a second time
        // just to measure it.
        let effective_bal = self
            .storage
            .get_chain_config()
            .is_amsterdam_activated(block.header.timestamp)
            .then(|| produced_bal.as_ref().or(input_bal.as_deref()))
            .flatten();
        let mut _bal_size_bytes = 0usize;
        if let Some(bal) = effective_bal {
            let encoded = bal.encode_to_vec();
            _bal_size_bytes = encoded.len();
            if let Err(err) = self
                .storage
                .store_block_access_list_encoded(block_hash, encoded)
            {
                warn!("Failed to store block access list for block {block_hash}: {err}");
            }
        }

        let result = self.store_pipeline_block_with_depth_and_parent_root(
            pipeline_block,
            account_updates_list,
            res,
            commit_depth,
            Some(parent_state_root),
            pre_exec_reorg_epoch,
        );
        // Only a block whose state root checked out moves the flat state cache.
        if result.is_ok()
            && let Some(changes) = flat_state_changes
        {
            self.flat_state.enqueue_internal(changes);
        }

        let stored = Instant::now();

        let instants = std::array::from_fn(move |i| {
            if i < instants.len() {
                instants[i]
            } else {
                stored
            }
        });

        if self.options.perf_logs_enabled {
            Self::print_add_block_pipeline_logs(
                gas_used,
                gas_limit,
                block_number,
                block_hash,
                transactions_count,
                merkle_queue_length,
                warmer_duration,
                instants,
            );
        }

        // After the block's own performance log, so the banner follows the block it marks.
        if is_first_amsterdam_block && result.is_ok() {
            glamsterdam::log_once(block_number, block_hash);
        }

        metrics!(if let Some(bal_ref) = effective_bal {
            let account_count = bal_ref.accounts().len() as u64;
            let slot_count = bal_ref.item_count().saturating_sub(account_count);
            let size_bytes = _bal_size_bytes as f64;
            METRICS_BAL.blocks_total.inc();
            METRICS_BAL.size_bytes.set(size_bytes);
            METRICS_BAL.size_bytes_histogram.observe(size_bytes);
            METRICS_BAL.account_count.set(account_count as i64);
            METRICS_BAL.slot_count.set(slot_count as i64);
        });

        Ok((produced_bal, witness, result))
    }

    #[allow(clippy::too_many_arguments)]
    fn print_add_block_logs(
        gas_used: u64,
        gas_limit: u64,
        block_number: u64,
        transactions_count: usize,
        since: Instant,
        executed: Instant,
        merkleized: Instant,
        stored: Instant,
    ) {
        let interval = stored.duration_since(since).as_millis() as f64;
        if interval != 0f64 {
            let as_gigas = gas_used as f64 / 10_f64.powf(9_f64);
            let throughput = as_gigas / interval * 1000_f64;

            metrics!(
                METRICS_BLOCKS.set_block_number(block_number);
                METRICS_BLOCKS.set_latest_gas_used(gas_used as f64);
                METRICS_BLOCKS.set_latest_block_gas_limit(gas_limit as f64);
                METRICS_BLOCKS.set_latest_gigagas(throughput);
                METRICS_BLOCKS.set_execution_ms(executed.duration_since(since).as_secs_f64() * 1000.0);
                METRICS_BLOCKS.set_merkle_ms(merkleized.duration_since(executed).as_secs_f64() * 1000.0);
                METRICS_BLOCKS.set_store_ms(stored.duration_since(merkleized).as_secs_f64() * 1000.0);
                METRICS_BLOCKS.set_transaction_count(transactions_count as i64);
            );

            let base_log = format!(
                "[METRIC] BLOCK EXECUTION THROUGHPUT ({}): {:.3} Ggas/s TIME SPENT: {:.0} ms. Gas Used: {:.3} ({:.0}%), #Txs: {}.",
                block_number,
                throughput,
                interval,
                as_gigas,
                (gas_used as f64 / gas_limit as f64) * 100.0,
                transactions_count
            );

            fn percentage(init: Instant, end: Instant, total: f64) -> f64 {
                (end.duration_since(init).as_millis() as f64 / total * 100.0).round()
            }
            let extra_log = if as_gigas > 0.0 {
                format!(
                    " exec: {}% merkle: {}% store: {}%",
                    percentage(since, executed, interval),
                    percentage(executed, merkleized, interval),
                    percentage(merkleized, stored, interval)
                )
            } else {
                "".to_string()
            };
            info!("{}{}", base_log, extra_log);
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn print_add_block_pipeline_logs(
        gas_used: u64,
        gas_limit: u64,
        block_number: u64,
        block_hash: H256,
        transactions_count: usize,
        merkle_queue_length: usize,
        warmer_duration: Duration,
        [
            start_instant,
            block_validated_instant,
            exec_merkle_start,
            merkle_start_instant,
            exec_end_instant,
            merkle_end_instant,
            exec_merkle_end_instant,
            stored_instant,
        ]: [Instant; 8],
    ) {
        let total_ms = stored_instant.duration_since(start_instant).as_secs_f64() * 1000.0;
        if total_ms == 0.0 {
            return;
        }

        let as_mgas = gas_used as f64 / 1e6;
        let throughput = (gas_used as f64 / 1e9) / (total_ms / 1000.0);

        // Calculate phase durations in ms
        let validate_ms = block_validated_instant
            .duration_since(start_instant)
            .as_secs_f64()
            * 1000.0;
        let exec_ms = exec_end_instant
            .duration_since(exec_merkle_start)
            .as_secs_f64()
            * 1000.0;
        let store_ms = stored_instant
            .duration_since(exec_merkle_end_instant)
            .as_secs_f64()
            * 1000.0;
        let warmer_ms = warmer_duration.as_secs_f64() * 1000.0;

        // Calculate merkle breakdown
        // merkle_end_instant marks when merkle thread finished (may be before or after exec)
        // exec_merkle_end_instant marks when both exec and merkle are done
        let _merkle_total_ms = exec_merkle_end_instant
            .duration_since(exec_merkle_start)
            .as_secs_f64()
            * 1000.0;

        // Concurrent merkle time: the portion of merkle that ran while exec was running
        let merkle_concurrent_ms = (merkle_end_instant
            .duration_since(exec_merkle_start)
            .as_secs_f64()
            * 1000.0)
            .min(exec_ms);

        // Drain time: time spent finishing merkle after exec completed
        let merkle_drain_ms = exec_merkle_end_instant
            .saturating_duration_since(exec_end_instant)
            .as_secs_f64()
            * 1000.0;

        // Overlap percentage: how much of merkle work was done concurrently
        let actual_merkle_ms = merkle_concurrent_ms + merkle_drain_ms;
        let overlap_pct = if actual_merkle_ms > 0.0 {
            (merkle_concurrent_ms / actual_merkle_ms) * 100.0
        } else {
            0.0
        };

        // Calculate warmer effectiveness (positive = finished early)
        let warmer_early_ms = exec_ms - warmer_ms;

        // Determine bottleneck (effective time for each phase)
        // For merkle, only count the drain time (concurrent time overlaps with exec)
        let phases = [
            ("validate", validate_ms),
            ("exec", exec_ms),
            ("merkle", merkle_drain_ms),
            ("store", store_ms),
        ];
        let bottleneck = phases
            .iter()
            .max_by(|(_, a), (_, b)| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal))
            .map(|(name, _)| *name)
            .unwrap_or("exec");

        // Helper for percentage
        let pct = |ms: f64| (ms / total_ms * 100.0).round() as u64;

        // Format output
        let header = format!(
            "[METRIC] BLOCK {} {:#x} | {:.3} Ggas/s | {:.2} ms | {} txs | {:.0} Mgas ({}%)",
            block_number,
            block_hash,
            throughput,
            total_ms,
            transactions_count,
            as_mgas,
            (gas_used as f64 / gas_limit as f64 * 100.0).round() as u64
        );

        let bottleneck_marker = |name: &str| {
            if name == bottleneck {
                " << BOTTLENECK"
            } else {
                ""
            }
        };

        let warmer_relation = if warmer_early_ms >= 0.0 {
            "before exec"
        } else {
            "after exec"
        };

        let merkle_start_delay_ms = merkle_start_instant
            .duration_since(exec_merkle_start)
            .as_secs_f64()
            * 1000.0;

        info!("{}", header);
        info!(
            "  |- validate: {:>7.2} ms  ({:>2}%){}",
            validate_ms,
            pct(validate_ms),
            bottleneck_marker("validate")
        );
        info!(
            "  |- exec:     {:>7.2} ms  ({:>2}%){}",
            exec_ms,
            pct(exec_ms),
            bottleneck_marker("exec")
        );
        info!(
            "  |- merkle:   {:>7.2} ms  ({:>2}%){}  [concurrent: {:.2} ms, drain: {:.2} ms, overlap: {:.0}%, queue: {}, start_delay: {:.2} ms]",
            merkle_drain_ms,
            pct(merkle_drain_ms),
            bottleneck_marker("merkle"),
            merkle_concurrent_ms,
            merkle_drain_ms,
            overlap_pct,
            merkle_queue_length,
            merkle_start_delay_ms,
        );
        info!(
            "  |- store:    {:>7.2} ms  ({:>2}%){}",
            store_ms,
            pct(store_ms),
            bottleneck_marker("store")
        );
        info!(
            "  `- warmer:   {:>7.2} ms         [finished: {:.2} ms {}]",
            warmer_ms,
            warmer_early_ms.abs(),
            warmer_relation,
        );

        // Set prometheus metrics
        metrics!(
            METRICS_BLOCKS.set_block_number(block_number);
            METRICS_BLOCKS.set_latest_gas_used(gas_used as f64);
            METRICS_BLOCKS.set_latest_block_gas_limit(gas_limit as f64);
            METRICS_BLOCKS.set_latest_gigagas(throughput);
            METRICS_BLOCKS.set_transaction_count(transactions_count as i64);
            METRICS_BLOCKS.set_validate_ms(validate_ms);
            METRICS_BLOCKS.set_execution_ms(exec_ms);
            METRICS_BLOCKS.set_merkle_concurrent_ms(merkle_concurrent_ms);
            METRICS_BLOCKS.set_merkle_drain_ms(merkle_drain_ms);
            METRICS_BLOCKS.set_merkle_ms(_merkle_total_ms);
            METRICS_BLOCKS.set_merkle_overlap_pct(overlap_pct);
            METRICS_BLOCKS.set_store_ms(store_ms);
            METRICS_BLOCKS.set_warmer_ms(warmer_ms);
            METRICS_BLOCKS.set_warmer_early_ms(warmer_early_ms);
        );
    }

    /// Adds multiple consecutive blocks in a batch during full sync.
    ///
    /// Each block is routed through the same per-block-validated pipeline that live blocks use
    /// (via [`add_block_pipeline_bounded`], the depth-gated entry point) instead of the bespoke
    /// "execute all, apply once, validate only the last state root" path. This:
    ///
    /// - closes the intermediate-state-root gap (every block's state root is validated),
    /// - reuses the pipeline's BAL-driven parallel execution + precompile cache and its per-block
    ///   BAL persistence for eth/71 serving, and
    /// - deletes the duplicated `execute_block_from_state`, manual VM/BLOCKHASH cache, and
    ///   peer-BAL-persistence code.
    ///
    /// This trades the single-trie-materialization amortization (one root for the whole batch) for
    /// per-block roots; trie layers commit by depth (`DB_COMMIT_THRESHOLD`) so the in-memory layer
    /// backlog stays bounded during bulk sync.
    ///
    /// If an error occurs, returns a tuple containing:
    /// - The error type ([`ChainError`]).
    /// - [`BatchBlockProcessingFailure`] (if the error was caused by block processing), carrying
    ///   the failed block hash and the last successfully-imported block hash.
    ///
    /// `bals` holds the per-block Block Access Lists fetched during sync, aligned by index with
    /// `blocks`. Pass an empty slice when no BALs are available (e.g. block import from RLP); the
    /// pipeline then rebuilds each BAL. Only a BAL matching its block's header commitment is used.
    pub async fn add_blocks_in_batch(
        &self,
        blocks: Vec<Block>,
        bals: &[Option<BlockAccessList>],
        cancellation_token: CancellationToken,
    ) -> Result<(), (ChainError, Option<BatchBlockProcessingFailure>)> {
        self.add_blocks_in_batch_lazy(
            blocks,
            bals,
            cancellation_token,
            None,
            |b| b.header.parent_hash,
            SealedBlock::new,
        )
        .await
    }

    /// Same as [`Self::add_blocks_in_batch`], pinning the batch to a caller-captured
    /// [`Store::reorg_flush_epoch`] so the caller can pass the same epoch into its subsequent
    /// [`Self::forkchoice_update_with_pool_fence_and_reorg_epoch`] call.
    pub async fn add_blocks_in_batch_with_reorg_epoch(
        &self,
        blocks: Vec<Block>,
        bals: &[Option<BlockAccessList>],
        cancellation_token: CancellationToken,
        expected_reorg_epoch: u64,
    ) -> Result<(), (ChainError, Option<BatchBlockProcessingFailure>)> {
        self.add_blocks_in_batch_lazy(
            blocks,
            bals,
            cancellation_token,
            Some(expected_reorg_epoch),
            |b| b.header.parent_hash,
            SealedBlock::new,
        )
        .await
    }

    /// Same as [`add_blocks_in_batch`]; raw mutable `Block` inputs always undergo full body
    /// commitment verification so a caller cannot bypass `transactions_root` / `withdrawals_root`
    /// checks in release builds. Callers that already validated immutable [`SealedBlock`]s via
    /// [`SealedBlock::new_validated`] should call [`Self::add_sealed_blocks_in_batch`] to skip
    /// rebuilding the transactions trie.
    pub async fn add_blocks_in_batch_verified(
        &self,
        blocks: Vec<Block>,
        bals: &[Option<BlockAccessList>],
        cancellation_token: CancellationToken,
    ) -> Result<(), (ChainError, Option<BatchBlockProcessingFailure>)> {
        self.add_blocks_in_batch_lazy(
            blocks,
            bals,
            cancellation_token,
            None,
            |b| b.header.parent_hash,
            SealedBlock::new,
        )
        .await
    }

    /// Batch pipeline import for [`SealedBlock`]s, skipping redundant body commitment checks ONLY
    /// for blocks constructed via [`SealedBlock::new_validated`].
    pub async fn add_sealed_blocks_in_batch(
        &self,
        blocks: Vec<SealedBlock>,
        bals: &[Option<BlockAccessList>],
        cancellation_token: CancellationToken,
    ) -> Result<(), (ChainError, Option<BatchBlockProcessingFailure>)> {
        self.add_blocks_in_batch_lazy(
            blocks,
            bals,
            cancellation_token,
            None,
            |b| b.block().header.parent_hash,
            |b| b,
        )
        .await
    }

    async fn add_blocks_in_batch_lazy<B>(
        &self,
        blocks: Vec<B>,
        bals: &[Option<BlockAccessList>],
        cancellation_token: CancellationToken,
        expected_reorg_epoch: Option<u64>,
        parent_hash_of: impl Fn(&B) -> BlockHash,
        mut into_sealed: impl FnMut(B) -> SealedBlock,
    ) -> Result<(), (ChainError, Option<BatchBlockProcessingFailure>)> {
        debug_assert!(
            bals.is_empty() || bals.len() == blocks.len(),
            "bals must be empty or aligned with blocks (bals={}, blocks={})",
            bals.len(),
            blocks.len(),
        );

        let batch_reorg_epoch =
            expected_reorg_epoch.unwrap_or_else(|| self.storage.reorg_flush_epoch());
        let mut last_valid_hash = blocks.first().map(&parent_hash_of).unwrap_or_default();
        let blocks_len = blocks.len();
        let mut total_gas_used = 0u64;
        let mut transactions_count = 0usize;
        let mut last_block_number = 0u64;
        let mut last_block_gas_limit = 0u64;
        let interval = Instant::now();

        for (i, block) in blocks.into_iter().enumerate() {
            if cancellation_token.is_cancelled() {
                info!("Received shutdown signal, aborting");
                return Err((ChainError::Custom(String::from("shutdown signal")), None));
            }
            // Seal raw blocks lazily after checking cancellation so a cancelled batch never pays
            // upfront header hashing or per-transaction cell allocation for unreached blocks.
            let block = into_sealed(block);

            let block_hash = block.block().hash();
            let block_number = block.block().header.number;
            let block_gas_limit = block.block().header.gas_limit;
            let block_gas_used = block.block().header.gas_used;
            let block_tx_count = block.block().body.transactions.len();

            // Pass the peer-provided BAL only if it is the one the header commits to, in
            // canonical order: on the pipeline path it drives parallel execution and is
            // persisted for eth/71 serving. A missing or invalid BAL yields `None`, and the
            // pipeline rebuilds it.
            let bal = bals
                .get(i)
                .and_then(|bal| bal.as_ref())
                .filter(|bal| {
                    validate_supplied_block_access_list(
                        bal,
                        block.block().header.block_access_list_hash,
                        &NativeCrypto,
                    )
                    .is_ok()
                })
                .cloned()
                .map(Arc::new);

            // Single canonical chain: commit trie layers by depth so the in-memory backlog
            // stays bounded (~DB_COMMIT_THRESHOLD) instead of growing with the sync range.
            // The now per-block granularity is why this uses DB_COMMIT_THRESHOLD (128), not
            // the batch-layer threshold.
            if let Err(err) = self.add_sealed_block_pipeline_bounded_with_reorg_epoch(
                block,
                bal,
                DB_COMMIT_THRESHOLD,
                Some(batch_reorg_epoch),
            ) {
                return Err((
                    err,
                    Some(BatchBlockProcessingFailure {
                        failed_block_hash: block_hash,
                        last_valid_hash,
                    }),
                ));
            }

            last_valid_hash = block_hash;
            last_block_number = block_number;
            last_block_gas_limit = block_gas_limit;
            total_gas_used += block_gas_used;
            transactions_count += block_tx_count;

            log_batch_progress(blocks_len as u32, i as u32);
            tokio::task::yield_now().await;
        }

        let elapsed_seconds = interval.elapsed().as_secs_f64();
        let throughput = if elapsed_seconds > 0.0 && total_gas_used != 0 {
            (total_gas_used as f64 / 1e9) / elapsed_seconds
        } else {
            0.0
        };

        metrics!(
            METRICS_BLOCKS.set_block_number(last_block_number);
            METRICS_BLOCKS.set_latest_block_gas_limit(last_block_gas_limit as f64);
            METRICS_BLOCKS.set_latest_gas_used(if blocks_len > 0 {
                total_gas_used as f64 / blocks_len as f64
            } else {
                0.0
            });
            METRICS_BLOCKS.set_latest_gigagas(throughput);
        );

        if self.options.perf_logs_enabled {
            info!(
                "[METRICS] Executed and stored (unified pipeline): Range: {}, Last block num: {}, Last block gas limit: {}, Total transactions: {}, Total Gas: {}, Throughput: {} Gigagas/s",
                blocks_len,
                last_block_number,
                last_block_gas_limit,
                transactions_count,
                total_gas_used,
                throughput
            );
        }

        Ok(())
    }

    /// Add a blob transaction and its blobs bundle to the mempool checking that the transaction is valid.
    ///
    /// This is the P2P entry point: the transaction's hash is queued for
    /// broadcast to peers regardless of `BlockchainOptions::private_mempool`.
    /// For the local-RPC path that honors `private_mempool`, use
    /// [`Self::add_local_blob_transaction_to_pool`].
    #[cfg(feature = "c-kzg")]
    pub async fn add_blob_transaction_to_pool(
        &self,
        transaction: EIP4844Transaction,
        blobs_bundle: BlobsBundle,
    ) -> Result<H256, MempoolError> {
        self.add_blob_transaction_to_pool_inner(transaction, blobs_bundle, true)
            .await
    }

    /// Local-RPC counterpart of [`Self::add_blob_transaction_to_pool`].
    /// When `BlockchainOptions::private_mempool` is `true`, the transaction
    /// is added to the mempool but is NOT queued for P2P broadcast — it
    /// stays available only for blocks built locally.
    #[cfg(feature = "c-kzg")]
    pub async fn add_local_blob_transaction_to_pool(
        &self,
        transaction: EIP4844Transaction,
        blobs_bundle: BlobsBundle,
    ) -> Result<H256, MempoolError> {
        let broadcast = !self.options.private_mempool;
        self.add_blob_transaction_to_pool_inner(transaction, blobs_bundle, broadcast)
            .await
    }

    #[cfg(feature = "c-kzg")]
    async fn add_blob_transaction_to_pool_inner(
        &self,
        transaction: EIP4844Transaction,
        blobs_bundle: BlobsBundle,
        broadcast: bool,
    ) -> Result<H256, MempoolError> {
        let fork = self.current_fork()?;

        let verified_tx = VerifiedTransaction::new(Transaction::EIP4844Transaction(transaction));
        let hash = verified_tx.hash();
        if self.mempool.contains_tx(hash)? {
            if !broadcast {
                warn!(%hash, "tx already public; --mempool.private cannot retroactively un-broadcast");
            }
            return Ok(hash);
        }

        // Wire-wrapper size cap for blob txs. Matches geth `txMaxSize = 1 MiB`
        // (blobpool) and nethermind `MaxBlobTxSize`, which both bound the
        // wire-wrapper form including the sidecar. ethrex stores the core tx
        // and the bundle in separate structs, so sum the two encoded sizes
        // (the ±few bytes of outer list framing are rounding error at this
        // scale).
        let wrapper_len = verified_tx.transaction().encode_canonical_len() + blobs_bundle.length();
        if wrapper_len > MAX_BLOB_TX_SIZE {
            return Err(MempoolError::TxSizeExceeded {
                actual: wrapper_len,
                limit: MAX_BLOB_TX_SIZE,
            });
        }

        // Validate blobs bundle after checking if it's already added.
        // Run cheap structural checks inline, then offload synchronous C-KZG proof verification
        // (which can take 30–130 ms on Fulu/Osaka 128-cell proofs) to `spawn_blocking` under a
        // bounded concurrency semaphore so Tokio workers never stall Auth-RPC or P2P tasks and a
        // burst of blob txs cannot saturate all CPU cores.
        let blobs_bundle = if let Transaction::EIP4844Transaction(transaction) =
            verified_tx.transaction()
        {
            // eth/72 elided bundles carry commitments + cell proofs but no blobs;
            // full KZG verification is deferred until cells are fetched via GetCells.
            if blobs_bundle.blobs.is_empty() && !blobs_bundle.commitments.is_empty() {
                blobs_bundle.validate_elided(transaction, fork)?;
                blobs_bundle
            } else {
                blobs_bundle.validate_cheap(transaction, fork)?;
                kzg_verify_limiter()
                    .run_blocking(move || {
                        blobs_bundle.verify_kzg_proofs()?;
                        Ok::<_, ethrex_common::types::BlobsBundleError>(blobs_bundle)
                    })
                    .await
                    .map_err(|err| match err {
                        KzgVerifyRunError::Acquire(KzgVerifyAcquireError::Overloaded)
                        | KzgVerifyRunError::SpawnFailed => MempoolError::KzgVerificationOverloaded,
                        other => MempoolError::StoreError(StoreError::Custom(other.to_string())),
                    })??
            }
        } else {
            blobs_bundle
        };

        let sender = verified_tx.transaction().sender(&NativeCrypto)?;

        // Re-check for a concurrent duplicate that landed while KZG verification was
        // running off-thread, before `validate_transaction` counts the pooled copy
        // against the sender's cumulative balance.
        if self.mempool.contains_tx(hash)? {
            if !broadcast {
                warn!(%hash, "tx already public; --mempool.private cannot retroactively un-broadcast");
            }
            return Ok(hash);
        }

        // Validate transaction. The returned `sender_admission` carries the
        // per-sender gate inputs, re-checked atomically inside `add_blob_transaction`,
        // which also re-checks duplicate hashes and inserts the blobs bundle + tx
        // under a single write lock so concurrent submissions cannot strip the sidecar.
        let (frame_reservation, sender_admission) = match self
            .validate_transaction_with_hash(verified_tx.transaction(), sender, Some(hash))
            .await
        {
            Ok(validated) => validated,
            Err(err) => {
                if self.mempool.contains_tx(hash)? {
                    if !broadcast {
                        warn!(%hash, "tx already public; --mempool.private cannot retroactively un-broadcast");
                    }
                    return Ok(hash);
                }
                return Err(err);
            }
        };

        let mempool_tx = verified_tx.into_mempool_transaction(sender);
        if broadcast {
            self.mempool.add_blob_transaction(
                hash,
                sender,
                mempool_tx,
                blobs_bundle,
                frame_reservation,
                sender_admission,
            )?;
        } else {
            self.mempool.add_blob_transaction_no_broadcast(
                hash,
                sender,
                mempool_tx,
                blobs_bundle,
                frame_reservation,
                sender_admission,
            )?;
        }
        Ok(hash)
    }

    /// Add a transaction to the mempool checking that the transaction is valid.
    ///
    /// This is the P2P entry point: the transaction's hash is queued for
    /// broadcast to peers regardless of `BlockchainOptions::private_mempool`.
    /// For the local-RPC path that honors `private_mempool`, use
    /// [`Self::add_local_transaction_to_pool`].
    pub async fn add_transaction_to_pool(
        &self,
        transaction: Transaction,
    ) -> Result<H256, MempoolError> {
        self.add_transaction_to_pool_inner(transaction, true).await
    }

    /// Equivalent of `add_transaction_to_pool` for transactions submitted via
    /// this node's local RPC. When `BlockchainOptions::private_mempool` is
    /// `true`, the transaction is added to the mempool but is NOT queued for
    /// P2P broadcast — it stays available only for blocks built locally.
    pub async fn add_local_transaction_to_pool(
        &self,
        transaction: Transaction,
    ) -> Result<H256, MempoolError> {
        let broadcast = !self.options.private_mempool;
        self.add_transaction_to_pool_inner(transaction, broadcast)
            .await
    }

    async fn add_transaction_to_pool_inner(
        &self,
        transaction: Transaction,
        broadcast: bool,
    ) -> Result<H256, MempoolError> {
        // Blob transactions should be submitted via add_blob_transaction along with the corresponding blobs bundle
        if matches!(transaction, Transaction::EIP4844Transaction(_)) {
            return Err(MempoolError::BlobTxNoBlobsBundle);
        }
        // Wire size cap: run before sender recovery so oversized txs don't
        // force secp256k1 work. Matches geth's `txMaxSize` admission order
        // (size-checked at `ValidateTransaction` entry, well before any
        // crypto). The same check sits in `validate_transaction` so direct
        // callers (tests, L2 paths) keep the guarantee.
        let encoded_len = transaction.encode_canonical_len();
        if encoded_len > MAX_TX_SIZE {
            return Err(MempoolError::TxSizeExceeded {
                actual: encoded_len,
                limit: MAX_TX_SIZE,
            });
        }
        let verified_tx = VerifiedTransaction::new(transaction);
        let hash = verified_tx.hash();
        if self.mempool.contains_tx(hash)? {
            if !broadcast {
                warn!(%hash, "tx already public; --mempool.private cannot retroactively un-broadcast");
            }
            return Ok(hash);
        }
        let sender = verified_tx.transaction().sender(&NativeCrypto)?;
        // Validate transaction. The returned `sender_admission` carries the
        // per-sender gate inputs, re-checked atomically inside `add_transaction`,
        // which also removes whatever occupies the sender's nonce slot (any tx
        // type) under the same lock, so replacement detection, the gates, the
        // removal, and the insert are one atomic scope (#6938). For a frame tx
        // the removal happens only after the locked paymaster re-check, so a
        // rejected fee-bump leaves the original pending tx intact.
        let (frame_reservation, sender_admission) = self
            .validate_transaction_with_hash(verified_tx.transaction(), sender, Some(hash))
            .await?;

        // Add transaction to storage
        let mempool_tx = verified_tx.into_mempool_transaction(sender);
        if broadcast {
            self.mempool.add_transaction(
                hash,
                sender,
                mempool_tx,
                frame_reservation,
                sender_admission,
            )?;
        } else {
            self.mempool.add_transaction_no_broadcast(
                hash,
                sender,
                mempool_tx,
                frame_reservation,
                sender_admission,
            )?;
        }

        Ok(hash)
    }

    /// Remove a transaction from the mempool
    pub fn remove_transaction_from_pool(&self, hash: &H256) -> Result<(), StoreError> {
        self.mempool.remove_transaction(hash)
    }

    /// Remove all transactions in the executed block from the pool (if we have them), and note
    /// them as included so peers that announced them are not expected to still serve them.
    pub fn remove_block_transactions_from_pool(&self, block: &Block) -> Result<(), StoreError> {
        let hashes: Vec<H256> = block
            .body
            .transactions
            .iter()
            .map(|tx| tx.hash(&NativeCrypto))
            .collect();
        self.mempool.remove_included_transactions(hashes)
    }

    /// Same as [`Self::remove_block_transactions_from_pool`], but guarded against a newer
    /// committed fork-choice transition (`expected_generation`) without blocking on a
    /// concurrent FCU DB commit.
    ///
    /// Returns:
    /// - [`FcuTxRemovalOutcome::Removed`] if the transactions were removed for this generation;
    /// - [`FcuTxRemovalOutcome::Superseded`] if a newer FCU already committed;
    /// - [`FcuTxRemovalOutcome::CommitInFlight`] if a newer FCU is mid-commit so an async
    ///   Auth-RPC worker does not block on the DB commit.
    pub fn remove_block_transactions_from_pool_for_generation(
        &self,
        block: &Block,
        expected_generation: u64,
    ) -> Result<FcuTxRemovalOutcome, StoreError> {
        let mut cached_hashes = None;
        let block_hash = block.hash();
        Ok(self
            .remove_tx_hashes_from_pool_for_generation_cached(
                Some(block),
                block_hash,
                expected_generation,
                &mut cached_hashes,
            )?
            .0)
    }

    /// Async counterpart to [`Self::remove_block_transactions_from_pool_for_generation`] for
    /// payload-building FCU callers: if a newer FCU commit is momentarily in flight, awaits its
    /// completion asynchronously (without blocking a Tokio worker thread or consuming a
    /// `spawn_blocking` slot) so neither a rolled-back concurrent FCU nor a duplicate FCU
    /// repeating the same canonical head can cause the payload builder to snapshot already-mined
    /// transactions.
    ///
    /// Returns `Ok(Some(active_generation))` if the transactions were removed while `block` is
    /// still the canonical head, or `Ok(None)` if a newer FCU committed a different head and
    /// superseded `expected_generation`.
    pub async fn wait_and_remove_block_transactions_from_pool_for_generation(
        self: &Arc<Blockchain>,
        block: &Block,
        expected_generation: u64,
    ) -> Result<Option<u64>, StoreError> {
        let hashes: Vec<H256> = block
            .body
            .transactions
            .iter()
            .map(|tx| tx.hash(&NativeCrypto))
            .collect();
        self.wait_and_remove_tx_hashes_from_pool_for_generation(
            block.hash(),
            &hashes,
            expected_generation,
        )
        .await
    }

    /// Waits for any in-flight FCU commit to settle (never reading an optimistically flipped
    /// uncommitted head header) and returns whether `expected_generation` (or a same-head refresh
    /// on `head_hash`) is still the active canonical head for starting a payload build.
    pub async fn wait_is_fcu_generation_active_for_head(
        &self,
        head_hash: BlockHash,
        expected_generation: u64,
    ) -> bool {
        loop {
            let commit_notified = self.fcu_maintenance.commit_notify().notified();
            tokio::pin!(commit_notified);
            commit_notified.as_mut().enable();

            let active = {
                let state = self.fcu_maintenance.lock_state();
                if state.is_committing() {
                    None
                } else {
                    Some(
                        state.matches_generation_or_head(head_hash, expected_generation)
                            && self.storage.get_latest_block_header().hash() == head_hash,
                    )
                }
            };
            match active {
                Some(is_active) => return is_active,
                None => commit_notified.await,
            }
        }
    }

    /// Like [`Self::wait_and_remove_block_transactions_from_pool_for_generation`], taking the
    /// head hash and pre-verified transaction hashes directly so buffered blocks avoid cloning
    /// full bodies, transactions, or digest snapshots on the FCU path.
    ///
    /// Never blocks the calling Tokio worker thread on either an in-flight FCU commit, the
    /// eviction fence (`eviction_lock`), or the mempool's blocking write lock (which can contend
    /// with a concurrent payload builder's full-pool read scan): FCU commits are awaited via
    /// `commit_notify`, and the fenced mempool removal runs on `tokio::task::spawn_blocking`.
    pub async fn wait_and_remove_tx_hashes_from_pool_for_generation(
        self: &Arc<Blockchain>,
        block_hash: BlockHash,
        tx_hashes: &[H256],
        expected_generation: u64,
    ) -> Result<Option<u64>, StoreError> {
        enum PreCheck {
            Ready,
            EmptyDone(u64),
            Superseded,
            CommitInFlight,
        }
        let mut cached_hashes = Some(tx_hashes.to_vec());
        loop {
            let commit_notified = self.fcu_maintenance.commit_notify.notified();
            tokio::pin!(commit_notified);
            // Register before inspecting `state.committing` so an `abort_commit` / `finish_commit`
            // completing after our check cannot miss this waiter.
            commit_notified.as_mut().enable();

            let pre = {
                let state = self
                    .fcu_maintenance
                    .state
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if state.generation != expected_generation
                    && state.committed_head != Some(block_hash)
                {
                    PreCheck::Superseded
                } else if state.committing {
                    PreCheck::CommitInFlight
                } else if self.storage.get_latest_block_header().hash() != block_hash {
                    PreCheck::Superseded
                } else if cached_hashes.as_ref().is_none_or(Vec::is_empty) {
                    PreCheck::EmptyDone(state.generation)
                } else {
                    PreCheck::Ready
                }
            };
            match pre {
                PreCheck::Superseded => return Ok(None),
                PreCheck::EmptyDone(active_generation) => return Ok(Some(active_generation)),
                PreCheck::CommitInFlight => {
                    commit_notified.await;
                    continue;
                }
                PreCheck::Ready => {}
            }

            let blockchain = Arc::clone(self);
            let hashes = cached_hashes.take().unwrap_or_default();
            let (outcome, returned_hashes) = tokio::task::spawn_blocking(move || {
                let mut hashes_slot = Some(hashes);
                let res = blockchain.remove_tx_hashes_from_pool_for_generation_cached(
                    None,
                    block_hash,
                    expected_generation,
                    &mut hashes_slot,
                );
                (res, hashes_slot)
            })
            .await
            .map_err(|err| {
                StoreError::Custom(format!("FCU mempool removal task panicked: {err}"))
            })?;
            cached_hashes = returned_hashes;

            match outcome? {
                (FcuTxRemovalOutcome::Removed, Some(active_generation)) => {
                    return Ok(Some(active_generation));
                }
                (FcuTxRemovalOutcome::Removed, None) | (FcuTxRemovalOutcome::Superseded, _) => {
                    return Ok(None);
                }
                (FcuTxRemovalOutcome::CommitInFlight, _) => {
                    commit_notified.await;
                }
            }
        }
    }

    fn remove_tx_hashes_from_pool_for_generation_cached(
        &self,
        block: Option<&Block>,
        block_hash: BlockHash,
        expected_generation: u64,
        cached_hashes: &mut Option<Vec<H256>>,
    ) -> Result<(FcuTxRemovalOutcome, Option<u64>), StoreError> {
        {
            let state = self
                .fcu_maintenance
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if state.generation != expected_generation && state.committed_head != Some(block_hash) {
                return Ok((FcuTxRemovalOutcome::Superseded, None));
            }
            if state.committing {
                return Ok((FcuTxRemovalOutcome::CommitInFlight, None));
            }
            // Check the live store head ONLY after verifying no FCU commit is in flight: a
            // committing FCU optimistically publishes its tentative header before `txn.commit()`,
            // and if it rolls back we must wait and complete cleanup for the still-canonical head
            // rather than falsely treating it as superseded.
            if self.storage.get_latest_block_header().hash() != block_hash {
                return Ok((FcuTxRemovalOutcome::Superseded, None));
            }
        }
        if cached_hashes.is_none() {
            *cached_hashes = Some(
                block
                    .map(|b| {
                        b.body
                            .transactions
                            .iter()
                            .map(|tx| tx.hash(&NativeCrypto))
                            .collect()
                    })
                    .unwrap_or_default(),
            );
        }
        let _evict = self.fcu_maintenance.lock_eviction();
        let active_generation = {
            let state = self
                .fcu_maintenance
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if state.generation != expected_generation && state.committed_head != Some(block_hash) {
                return Ok((FcuTxRemovalOutcome::Superseded, None));
            }
            if state.committing {
                return Ok((FcuTxRemovalOutcome::CommitInFlight, None));
            }
            // Check the live store head ONLY after verifying no FCU commit is in flight: a
            // committing FCU optimistically publishes its tentative header before `txn.commit()`,
            // and if it rolls back we must wait and complete cleanup for the still-canonical head
            // rather than falsely treating it as superseded.
            if self.storage.get_latest_block_header().hash() != block_hash {
                return Ok((FcuTxRemovalOutcome::Superseded, None));
            }
            state.generation
        };
        let hashes = cached_hashes.take().unwrap_or_default();
        self.mempool.remove_included_transactions(hashes)?;
        Ok((FcuTxRemovalOutcome::Removed, Some(active_generation)))
    }

    /// Advances the FCU mempool-maintenance generation immediately upon a canonical head
    /// transition (holding `eviction_lock` so any in-flight sweep from an older head cannot
    /// evict transactions after a reorg) and drops any stale queued maintenance work.
    pub fn invalidate_fcu_pool_maintenance(&self) -> u64 {
        loop {
            {
                let mut state = self
                    .fcu_maintenance
                    .state
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                while state.committing {
                    state = self
                        .fcu_maintenance
                        .commit_condvar
                        .wait(state)
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                }
            }
            let _evict = self.fcu_maintenance.lock_eviction();
            let mut state = self
                .fcu_maintenance
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if state.committing {
                continue;
            }
            state.generation = state.generation.wrapping_add(1);
            state.committed_head = None;
            state.pending = None;
            return state.generation;
        }
    }

    pub(crate) fn fcu_pool_maintenance_handle(&self) -> Arc<FcuPoolMaintenance> {
        Arc::clone(&self.fcu_maintenance)
    }

    /// Runs [`Store::forkchoice_update_with_hook`] fenced against [`FcuPoolMaintenance`] so
    /// non-Engine callers that advance the canonical head (such as full sync) atomically drain
    /// in-flight mempool sweeps and advance the FCU generation across the canonical head flip.
    pub async fn forkchoice_update_with_pool_fence(
        &self,
        new_canonical_blocks: Vec<(BlockNumber, BlockHash)>,
        head_number: BlockNumber,
        head_hash: BlockHash,
        safe: Option<BlockNumber>,
        finalized: Option<BlockNumber>,
    ) -> Result<(), StoreError> {
        self.forkchoice_update_with_pool_fence_and_reorg_epoch(
            new_canonical_blocks,
            head_number,
            head_hash,
            safe,
            finalized,
            None,
        )
        .await
        .map(|_| ())
    }

    /// Variant of [`Self::forkchoice_update_with_pool_fence`] carrying a pre-cycle
    /// [`Store::reorg_flush_epoch`] snapshot verified under `fcu_lock` and returning the
    /// post-commit epoch observed before `fcu_lock` is released, preventing a full-sync cycle
    /// superseded by a concurrent Engine reorg from overwriting the newer canonical branch.
    pub async fn forkchoice_update_with_pool_fence_and_reorg_epoch(
        &self,
        new_canonical_blocks: Vec<(BlockNumber, BlockHash)>,
        head_number: BlockNumber,
        head_hash: BlockHash,
        safe: Option<BlockNumber>,
        finalized: Option<BlockNumber>,
        expected_reorg_epoch: Option<u64>,
    ) -> Result<u64, StoreError> {
        let pool_maint_start = self.fcu_pool_maintenance_handle();
        let pool_maint = Arc::clone(&pool_maint_start);
        let storage_for_start = self.storage.clone();
        // Only engage the eviction fence and advance the FCU generation when `on_start` actually
        // runs under `fcu_lock` AND the canonical head changes — a no-op or same-head full-sync
        // FCU must never discard queued mempool maintenance for the already-current head.
        let head_changed = Arc::new(AtomicBool::new(false));
        let head_changed_finish = Arc::clone(&head_changed);
        let commit_hook = ethrex_storage::FcuCommitHook::with_start(
            move || {
                if storage_for_start.get_latest_block_header().hash() != head_hash {
                    head_changed.store(true, Ordering::Release);
                    pool_maint_start.begin_commit();
                }
            },
            move |committed| {
                if !head_changed_finish.load(Ordering::Acquire) {
                    return;
                }
                if committed {
                    let _ = pool_maint.finish_commit(Some(head_hash), None);
                } else {
                    pool_maint.abort_commit();
                }
            },
            None,
        );
        self.storage
            .forkchoice_update_with_hook_and_reorg_epoch(
                new_canonical_blocks,
                head_number,
                head_hash,
                safe,
                finalized,
                Some(commit_hook),
                expected_reorg_epoch,
            )
            .await
    }

    /// Removes `tx_hash` from the mempool during payload building ONLY while `parent_hash` is
    /// still the store's current canonical head and `abort_token` (when provided) has not been
    /// cancelled, fenced under `eviction_lock` (and awaiting any in-flight Engine FCU commit) so a
    /// superseded or evicted payload builder — whether superseded by an Engine FCU, cancelled on
    /// eviction, or superseded by a store-only head update such as `debug_setHead` — cannot stay
    /// parked holding its build permit or evict transactions that remain valid on the live head.
    pub(crate) fn remove_transaction_from_pool_for_parent_head(
        &self,
        tx_hash: &H256,
        parent_hash: BlockHash,
        abort_token: Option<&CancellationToken>,
    ) -> Result<(), StoreError> {
        loop {
            if abort_token.is_some_and(CancellationToken::is_cancelled) {
                return Ok(());
            }
            {
                let mut state = self
                    .fcu_maintenance
                    .state
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                while state.committing {
                    if abort_token.is_some_and(CancellationToken::is_cancelled) {
                        return Ok(());
                    }
                    state = if abort_token.is_some() {
                        self.fcu_maintenance
                            .commit_condvar
                            .wait_timeout(state, Duration::from_millis(5))
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .0
                    } else {
                        self.fcu_maintenance
                            .commit_condvar
                            .wait(state)
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                    };
                }
                if abort_token.is_some_and(CancellationToken::is_cancelled) {
                    return Ok(());
                }
                if self.storage.get_latest_block_header().hash() != parent_hash {
                    return Ok(());
                }
            }
            let _evict = self.fcu_maintenance.lock_eviction();
            let state = self
                .fcu_maintenance
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if abort_token.is_some_and(CancellationToken::is_cancelled) {
                return Ok(());
            }
            if state.committing {
                continue;
            }
            if self.storage.get_latest_block_header().hash() != parent_hash {
                return Ok(());
            }
            drop(state);
            return self.mempool.remove_transaction(tx_hash);
        }
    }

    /// Runs `evict` under `eviction_lock` only if `expected_generation` is still the current
    /// committed FCU generation AND `expected_head_hash` is still the store's canonical head,
    /// waiting outside `eviction_lock` whenever an FCU commit is momentarily in flight so no
    /// caller ever holds `eviction_lock` across a DB commit.
    fn run_eviction_for_generation<T>(
        &self,
        expected_generation: u64,
        expected_head_hash: BlockHash,
        evict: impl FnOnce() -> Result<T, StoreError>,
    ) -> Result<Option<T>, StoreError> {
        loop {
            {
                let mut state = self
                    .fcu_maintenance
                    .state
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                while state.committing {
                    state = self
                        .fcu_maintenance
                        .commit_condvar
                        .wait(state)
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                }
                if state.generation != expected_generation
                    || self.storage.get_latest_block_header().hash() != expected_head_hash
                {
                    return Ok(None);
                }
            }
            let _evict = self.fcu_maintenance.lock_eviction();
            let state = self
                .fcu_maintenance
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if state.committing {
                continue;
            }
            if state.generation != expected_generation
                || self.storage.get_latest_block_header().hash() != expected_head_hash
            {
                return Ok(None);
            }
            drop(state);
            return evict().map(Some);
        }
    }

    /// Schedules best-effort post-FCU mempool housekeeping (`remove_stale_txs` and EIP-8141
    /// frame-tx revalidation) on a single coalesced background blocking worker for the head
    /// transition identified by `generation` (obtained from the FCU commit hook or
    /// [`Self::invalidate_fcu_pool_maintenance`]).
    ///
    /// Ignores stale generations so an older enqueue can never overwrite a newer head, and
    /// guarantees at most one worker is ever running concurrently.
    pub fn enqueue_fcu_pool_maintenance(self: &Arc<Self>, generation: u64, header: BlockHeader) {
        self.enqueue_fcu_pool_maintenance_work(
            generation,
            FcuMaintenanceWork::Header(Box::new(header)),
        );
    }

    /// [`Self::enqueue_fcu_pool_maintenance`] for head `head_hash`, whose block the
    /// background pass reads, removing its transactions from the pool before the rest of
    /// the housekeeping, so the FCU itself neither reads the block nor locks the pool.
    /// See [`FcuMaintenanceWork::DeferredHash`] for a pass superseded before it runs.
    pub fn enqueue_fcu_pool_maintenance_by_hash(
        self: &Arc<Self>,
        generation: u64,
        head_hash: BlockHash,
    ) {
        self.enqueue_fcu_pool_maintenance_work(
            generation,
            FcuMaintenanceWork::DeferredHash(head_hash),
        );
    }

    fn enqueue_fcu_pool_maintenance_work(
        self: &Arc<Self>,
        generation: u64,
        work: FcuMaintenanceWork,
    ) {
        let should_spawn = {
            let mut state = self
                .fcu_maintenance
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if state.generation != generation {
                return;
            }
            state.pending = Some((generation, work));
            if state.running {
                false
            } else {
                state.running = true;
                true
            }
        };
        if should_spawn {
            spawn_fcu_maintenance_worker(Arc::clone(self));
        }
    }

    fn current_fcu_generation(&self) -> u64 {
        self.fcu_maintenance
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .generation
    }

    fn run_fcu_pool_maintenance_loop(self: Arc<Self>) {
        struct RunningPanicGuard<'a> {
            state: &'a std::sync::Mutex<FcuMaintenanceState>,
            disarmed: bool,
        }
        impl Drop for RunningPanicGuard<'_> {
            fn drop(&mut self) {
                if !self.disarmed {
                    let mut state = self
                        .state
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    state.running = false;
                }
            }
        }
        let mut guard = RunningPanicGuard {
            state: &self.fcu_maintenance.state,
            disarmed: false,
        };

        loop {
            let next = {
                let mut state = self
                    .fcu_maintenance
                    .state
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                match state.pending.take() {
                    Some(item) => Some(item),
                    None => {
                        state.running = false;
                        guard.disarmed = true;
                        None
                    }
                }
            };
            let Some((generation, work)) = next else {
                return;
            };
            let header = match work {
                FcuMaintenanceWork::Header(header) => *header,
                FcuMaintenanceWork::DeferredHash(head_hash) => {
                    match self.remove_head_transactions_for_generation(head_hash, generation) {
                        Ok(Some(header)) => header,
                        Ok(None) => continue,
                        Err(err) => {
                            warn!(
                                "Failed to remove the head block's transactions from the mempool after fork choice: {err}"
                            );
                            continue;
                        }
                    }
                }
            };

            if let Err(err) = self.remove_stale_txs_for_generation(&header, Some(generation)) {
                warn!("Failed to prune stale txs from mempool after fork choice: {err}");
            }
            if self.current_fcu_generation() != generation {
                continue;
            }
            if let Err(err) = self.revalidate_frame_txs_for_generation(&header, Some(generation)) {
                warn!(
                    "Failed to revalidate pending frame txs from mempool after fork choice: {err}"
                );
            }
        }
    }

    /// Reads head block `head_hash` and removes its transactions from the pool, as
    /// [`Self::remove_block_transactions_from_pool`] does, unless the head changed since
    /// `generation`. Returns the header, or `None` when it is not stored (expected in a
    /// reconstructed network) or the head changed.
    fn remove_head_transactions_for_generation(
        &self,
        head_hash: BlockHash,
        generation: u64,
    ) -> Result<Option<BlockHeader>, StoreError> {
        if self.current_fcu_generation() != generation {
            return Ok(None);
        }
        let Some((header, tx_hashes)) = self
            .storage
            .get_header_and_tx_hashes_by_hash_sync(head_hash)?
        else {
            warn!(
                "Couldn't get block by hash to remove transactions from the mempool. This is expected in a reconstruted network"
            );
            return Ok(None);
        };
        let hashes = tx_hashes.to_vec();
        if self
            .run_eviction_for_generation(generation, head_hash, || {
                self.mempool.remove_included_transactions(hashes)
            })?
            .is_none()
        {
            return Ok(None);
        }
        Ok(Some(header))
    }

    /// Drop pool txs with nonce below the sender's on-chain nonce at `head`.
    /// Per-block pruning only removes the head block's txs by hash, so txs mined
    /// in non-head canonical blocks (the head jumped more than one block) and
    /// txs that lost to a same-nonce replacement stay pooled, can never be
    /// included, and fill the pool until it rejects gapped-nonce txs (blob txs
    /// are also pinned by value/nonce eviction). Resetting against on-chain
    /// nonces clears them.
    ///
    /// L1 only: L2 privileged txs don't use the account nonce, so their nonce
    /// says nothing about whether they are stale.
    pub fn remove_stale_txs(&self, head: &BlockHeader) -> Result<(), StoreError> {
        self.remove_stale_txs_for_generation(head, None)
    }

    fn remove_stale_txs_for_generation(
        &self,
        head: &BlockHeader,
        expected_generation: Option<u64>,
    ) -> Result<(), StoreError> {
        if let Some(expected_gen) = expected_generation
            && self.current_fcu_generation() != expected_gen
        {
            return Ok(());
        }
        let lowest_nonces = self.mempool.lowest_nonce_by_sender()?;
        if lowest_nonces.is_empty() {
            return Ok(());
        }
        let senders: Vec<Address> = lowest_nonces.iter().map(|(sender, _)| *sender).collect();
        let accounts = self
            .storage
            .get_account_states_batch_by_root(head.state_root, &senders)?;
        // Only take the pool's write lock for senders that hold stale txs. A
        // missing account has nonce 0, so none of its txs are stale.
        let stale: Vec<(Address, u64)> = lowest_nonces
            .into_iter()
            .zip(accounts)
            .filter_map(|((sender, lowest_nonce), account)| {
                let account_nonce = account?.nonce;
                (lowest_nonce < account_nonce).then_some((sender, account_nonce))
            })
            .collect();
        if stale.is_empty() {
            return Ok(());
        }
        if let Some(expected_gen) = expected_generation {
            let _ = self.run_eviction_for_generation(expected_gen, head.hash(), || {
                self.mempool.remove_txs_below_nonce(&stale)
            })?;
            return Ok(());
        }
        self.mempool.remove_txs_below_nonce(&stale)
    }

    /// Re-simulate pending frame transactions (EIP-8141) whose validity may have
    /// changed because of a newly canonical `block`, evicting any that no longer
    /// pass. A local peer policy: it never affects consensus or block-building.
    ///
    /// Included frame txs are already released by
    /// `remove_block_transactions_from_pool`, so this only revisits txs that are
    /// still pending. To bound the work, it builds the set of accounts the block
    /// could have mutated (every tx's sender and `Call` target, the block's
    /// coinbase, and every withdrawal recipient) and re-simulates a pending frame
    /// tx only when its sender, one of its touched sender storage slots' owning
    /// account (the sender, since SLOAD/SSTORE are sender-restricted), or its
    /// referenced paymaster falls in that set. When no frame tx is pending the
    /// whole pass is a no-op.
    ///
    /// Evictions go through the normal removal path
    /// (`remove_transaction_with_lock`), which cleans every reservation map.
    ///
    /// Reorg re-add of reservations for re-queued txs is OUT OF SCOPE: txs from a
    /// re-orged-out block are not re-admitted here, so their reservations are not
    /// reconstructed (ties to existing TODO #797). A subsequent re-submission
    /// re-runs full admission and re-reserves.
    pub fn revalidate_frame_txs_after_block(&self, block: &Block) -> Result<(), StoreError> {
        self.revalidate_frame_txs_for_generation(&block.header, None)
    }

    fn revalidate_frame_txs_for_generation(
        &self,
        header: &BlockHeader,
        expected_generation: Option<u64>,
    ) -> Result<(), StoreError> {
        let pending = self.mempool.pending_frame_txs()?;
        // No-op when no frame tx is pending.
        if pending.is_empty() {
            return Ok(());
        }

        // Re-simulate every pending frame tx against the new head. We do NOT try
        // to narrow the set to "accounts the block touched": a pending tx's
        // sender storage can change via an internal CALL from an unrelated block
        // tx, so a candidate set derived from tx envelopes (senders, Call
        // targets) would miss those and under-evict. Frame txs are bounded to
        // ~one per sender, so an unconditional rescan is cheap, and the policy's
        // invariant (never under-reject) takes precedence over the optimization.
        //
        // TODO: when frame-tx volume warrants it, replace the unconditional
        // rescan with a sound per-tx input-check: snapshot each tx's validation
        // read-set at admission (sender account, touched sender storage slots
        // with values, paymaster account) and here re-read only those at the new
        // head, re-simulating just the txs whose inputs changed. This needs the
        // validation observer to record slot values (not only keys). The block's
        // AccountUpdates are not available at this FCU hook (they are produced
        // during a prior newPayload execution), so an AccountUpdates-derived set
        // is not an option here without new per-block persistence.
        //
        // The head to simulate against is the just-applied block (its header
        // carries the post-execution state root). Build the read-through state
        // view once for the whole pass; `new_evm` gives each tx its own mutable
        // cache, so the per-tx simulations stay isolated. If the head state can't
        // be opened we keep the simulation step disabled (None) but still apply
        // the expiry and structural drops below, which don't need state.
        let vm_db = match StoreVmDatabase::new(self.storage.clone(), header.clone()) {
            Ok(vm_db) => Some(vm_db),
            Err(err) => {
                warn!("Failed to build head-state VM for frame-tx revalidation: {err}");
                None
            }
        };

        let block_hash = header.hash();
        let remove_if_current = |hash: &H256| -> Result<bool, StoreError> {
            if let Some(expected_gen) = expected_generation {
                Ok(self
                    .run_eviction_for_generation(expected_gen, block_hash, || {
                        self.mempool.remove_transaction(hash)
                    })?
                    .is_some())
            } else {
                self.mempool.remove_transaction(hash)?;
                Ok(true)
            }
        };

        for (hash, _sender, paymaster) in pending {
            if let Some(expected_gen) = expected_generation
                && self.current_fcu_generation() != expected_gen
            {
                return Ok(());
            }
            let Some(mempool_tx) = self.mempool.get_mempool_transaction_by_hash(hash)? else {
                continue;
            };
            let tx = mempool_tx.transaction().clone();
            let Transaction::FrameTransaction(frame_tx) = &tx else {
                continue;
            };

            // Drop a tx whose expiry deadline is now behind the new head.
            if frame_tx
                .expiry_deadline()
                .is_some_and(|deadline| deadline < header.timestamp)
            {
                if !remove_if_current(&hash)? {
                    return Ok(());
                }
                continue;
            }

            // Re-derive the prefix and re-simulate against the new head state.
            let prefix = match frame_tx.validation_prefix() {
                Ok(prefix) => prefix,
                Err(_) => {
                    // Structurally invalid against the current rules: evict.
                    if !remove_if_current(&hash)? {
                        return Ok(());
                    }
                    continue;
                }
            };

            // Without a head-state view we cannot re-simulate; keep the tx
            // (don't under-reject on a transient state-read failure). The
            // expiry and structural drops above already ran.
            let Some(vm_db) = &vm_db else {
                continue;
            };
            let evict = match self.new_evm(vm_db.clone()) {
                Ok(mut vm) => {
                    match vm.simulate_frame_validation_prefix(&tx, header, &prefix, None) {
                        // Simulation passed for this tx in isolation. The
                        // per-tx validation prefix only catches a single-tx
                        // drain (its own APPROVE underflows). N txs sharing one
                        // paymaster each simulate against the full post-block
                        // balance, so collectively they can exceed it; we must
                        // also re-check the aggregate availability invariant
                        // that admission enforces. Per tx the needed condition
                        // is `balance - (reserved - this_cost) >= this_cost`,
                        // i.e. `balance >= reserved_pending_cost(paymaster)`.
                        // Because evicting a tx decrements
                        // `reserved_pending_cost` (single removal path), the
                        // pass converges to `reserved <= balance` per paymaster
                        // and never under-evicts. (All paymasters are
                        // non-canonical today (OQ1); the per-paymaster pending
                        // COUNT limit cannot be exceeded by a block, so only
                        // the balance/reserved aggregate needs re-checking.)
                        Ok(outcome) if outcome.passed => {
                            // Best-effort post-block balance read. A read error
                            // is treated as "keep the tx" (consistent with the
                            // transient-failure handling above); never panic,
                            // never fail the FCU.
                            let balance = match vm_db.get_account_state(paymaster) {
                                Ok(Some(state)) => state.balance,
                                Ok(None) => U256::zero(),
                                Err(_) => {
                                    // Keep the tx on a transient read failure.
                                    continue;
                                }
                            };
                            // `reserved_pending_cost` is read live, not from the
                            // snapshot: a tx admitted after the snapshot can raise
                            // it above `balance` and over-evict a snapshotted tx.
                            // That is benign for a best-effort mempool policy (the
                            // newcomer passed its own locked availability check).
                            balance < self.mempool.reserved_pending_cost(paymaster)?
                        }
                        // Simulation passed flag is false: evict.
                        Ok(_) => true,
                        // A simulation error means the prefix can no longer be
                        // validated against the new state: evict (conservative).
                        Err(_) => true,
                    }
                }
                Err(_) => true,
            };

            if evict && !remove_if_current(&hash)? {
                return Ok(());
            }
        }

        Ok(())
    }

    /*

    SOME VALIDATIONS THAT WE COULD INCLUDE
    Stateless validations
    1. This transaction is valid on current mempool
        -> Depends on mempool transaction filtering logic
    2. Ensure the maxPriorityFeePerGas is high enough to cover the requirement of the calling pool (the minimum to be included in)
        -> Depends on mempool transaction filtering logic
    3. Transaction's encoded size is smaller than maximum allowed
        -> I think that this is not in the spec, but it may be a good idea
    4. Make sure the transaction is signed properly
    5. Ensure a Blob Transaction comes with its sidecar (Done! - All blob validations have been moved to `common/types/blobs_bundle.rs`):
      1. Validate number of BlobHashes is positive (Done!)
      2. Validate number of BlobHashes is less than the maximum allowed per block,
         which may be computed as `maxBlobGasPerBlock / blobTxBlobGasPerBlob`
      3. Ensure number of BlobHashes is equal to:
        - The number of blobs (Done!)
        - The number of commitments (Done!)
        - The number of proofs (Done!)
      4. Validate that the hashes matches with the commitments, performing a `kzg4844` hash. (Done!)
      5. Verify the blob proofs with the `kzg4844` (Done!)
    Stateful validations
    1. Ensure transaction nonce is higher than the `from` address stored nonce
    2. Certain pools do not allow for nonce gaps. Ensure a gap is not produced (that is, the transaction nonce is exactly the following of the stored one)
    3. Ensure the transactor has enough funds to cover transaction cost:
        - Transaction cost is calculated as `(gas * gasPrice) + (blobGas * blobGasPrice) + value`
    4. In case of transaction reorg, ensure the transactor has enough funds to cover for transaction replacements without overdrafts.
    - This is done by comparing the total spent gas of the transactor from all pooled transactions, and accounting for the necessary gas spenditure if any of those transactions is replaced.
    5. Ensure the transactor is able to add a new transaction. The number of transactions sent by an account may be limited by a certain configured value

    */
    /// Returns the paymaster reservation to apply on insert for frame
    /// transactions (EIP-8141), plus the per-sender admission guard re-checked
    /// atomically inside `add_transaction`. The reservation is computed here but
    /// applied in the locked section of `add_transaction`, so a frame tx that
    /// fails any later admission check never leaks a reservation. Any same-nonce
    /// tx being replaced is detected and removed live under that write lock, so
    /// its hash is not returned here.
    pub async fn validate_transaction(
        &self,
        tx: &Transaction,
        sender: Address,
    ) -> Result<(Option<FramePaymasterReservation>, Option<SenderAdmission>), MempoolError> {
        self.validate_transaction_with_hash(tx, sender, None).await
    }

    async fn validate_transaction_with_hash(
        &self,
        tx: &Transaction,
        sender: Address,
        tx_hash: Option<H256>,
    ) -> Result<(Option<FramePaymasterReservation>, Option<SenderAdmission>), MempoolError> {
        let nonce = tx.nonce();

        // On an L1 node, reject L2-only transaction types (FeeToken 0x7d,
        // PrivilegedL2 0x7e). They are valid only on L2; admitting them to an L1
        // pool diverges from other L1 clients. The block-import path rejects them
        // via the same `is_l2_only()` guard (#6752); this is the mempool-ingress
        // side. Gated on L1 so the shared admission path still serves L2.
        if matches!(self.options.r#type, BlockchainType::L1) && tx.tx_type().is_l2_only() {
            return Err(MempoolError::L2OnlyTransactionType);
        }

        if matches!(tx, &Transaction::PrivilegedL2Transaction(_)) {
            return Ok((None, None));
        }

        // Frame transactions: skip balance/EOA checks (payer unknown until execution)
        let is_frame_tx = matches!(tx, Transaction::FrameTransaction(_));

        let header_no = self.storage.get_latest_block_number()?;
        let header = self
            .storage
            .get_block_header(header_no)?
            .ok_or(MempoolError::NoBlockHeaderError)?;
        let config = self.storage.get_chain_config();

        // Every fork gate below must resolve the fork exactly like execution does,
        // i.e. through the fork ordinal. A per-field activation check
        // (`is_amsterdam_activated`) is not equivalent: on a chain that schedules a
        // fork after Amsterdam without setting an explicit `amsterdamTime`, the
        // ordinal is already `>= Fork::Amsterdam` while the field is unset, so a
        // field-based gate diverges from execution in whichever direction the gate
        // points, over-rejecting transactions execution accepts or admitting ones it
        // rejects.
        let fork = config.fork(header.timestamp);

        // EIP-8141 fork gating: reject frame transactions before Hegota activates.
        // Prevents FrameTransaction (type 0x06) from entering the mempool or being
        // forwarded over P2P on chains where EIP-8141 has not yet activated.
        if is_frame_tx && fork < Fork::Hegota {
            return Err(MempoolError::FrameTxPreFork);
        }

        // EIP-8141 expiry: drop frame txs whose expiry
        // verifier deadline is already behind the current head timestamp.
        // Boundary: deadline == timestamp is still valid (the verifier only
        // reverts when block.timestamp > deadline).
        if let Transaction::FrameTransaction(frame_tx) = tx
            && frame_tx
                .expiry_deadline()
                .is_some_and(|deadline| deadline < header.timestamp)
        {
            return Err(MempoolError::FrameTxExpired);
        }

        // Paymaster reservation to apply on insert (EIP-8141). Computed below for
        // frame txs after simulation + availability pass; `None` for every other
        // tx type and threaded to the locked insert in `add_transaction`.
        let mut frame_reservation: Option<FramePaymasterReservation> = None;

        if let Transaction::FrameTransaction(frame_tx) = tx {
            // EIP-8141 static constraints at admission (mirrors the VM check)
            // so malformed frame txs never occupy pool slots.
            frame_tx
                .validate_static_constraints()
                .map_err(MempoolError::InvalidFrameTransaction)?;

            // Interim policy: no sidecar transport exists for frame-tx blobs
            // yet, so a blob-carrying frame tx could never be included with data
            // availability. Reject at admission (local policy). Block IMPORT does
            // account for frame blobs (verify_blob_gas_usage counts them), but the
            // BUILD path does not yet add them to header.blob_gas_used — so this
            // admission gate is also what keeps the builder from ever producing
            // such a block. If this gate is lifted, the builder must route frame
            // blobs through blob accounting first (see payload.rs apply_transaction).
            if !frame_tx.blob_versioned_hashes.is_empty() {
                return Err(MempoolError::FrameTxBlobsUnsupported);
            }

            // Frame `data` size is bounded by the wire-size cap below
            // (MAX_TX_SIZE over encode_canonical_len), which covers the
            // frames' payloads since they are part of the canonical encoding.

            // EIP-8141 §Mempool (rule #6): signature validation counts against
            // MAX_VERIFY_GAS. Reject before any per-signature crypto runs when the
            // signature-verification cost alone exceeds the budget — such a tx can
            // never satisfy the validation-prefix gas limit, and this bounds the
            // crypto work done by validate_frame_signatures below. (The full
            // validation-prefix simulation runs below over a throwaway head-state
            // VM and is the authoritative gas-budget check.)
            if frame_tx.signature_verification_cost()
                > ethrex_common::types::FRAME_TX_MAX_VERIFY_GAS
            {
                return Err(MempoolError::FrameTxVerifyGasExceeded);
            }

            // Authenticate the signature list BEFORE admission: without this the
            // unauthenticated `sender` field lets fabricated senders flood the
            // pool for free (no balance is charged at admission).
            let sig_hash = frame_tx.compute_sig_hash();
            if !ethrex_vm::validate_frame_signatures(
                &frame_tx.signatures,
                sig_hash,
                frame_tx.sender,
                fork,
                &NativeCrypto,
            ) {
                return Err(MempoolError::InvalidFrameSignature);
            }

            // EIP-8141 §Mempool: validate the prefix shape and structural rules.
            // The full gas-budget check (prefix frame gas limits + sig cost ≤
            // MAX_VERIFY_GAS) is the authoritative superset of the cheap
            // sig-cost pre-filter above; both are kept for defence-in-depth.
            let prefix = frame_tx.validation_prefix().map_err(MempoolError::from)?;
            frame_tx
                .validate_prefix_structure(&prefix)
                .map_err(MempoolError::from)?;
        }

        // Wire size cap for non-blob txs: peer-policy default, not consensus.
        // Matches geth `txMaxSize` (legacypool), reth `DEFAULT_MAX_TX_INPUT_BYTES`,
        // nethermind `MaxTxSize`. Blob txs are bounded by their own
        // wire-wrapper cap (`MAX_BLOB_TX_SIZE`) in `add_blob_transaction_to_pool`,
        // which sums the core tx and the sidecar to match geth/nethermind/erigon
        // scope.
        if !matches!(tx, Transaction::EIP4844Transaction(_)) {
            let encoded_len = tx.encode_canonical_len();
            if encoded_len > MAX_TX_SIZE {
                return Err(MempoolError::TxSizeExceeded {
                    actual: encoded_len,
                    limit: MAX_TX_SIZE,
                });
            }
        }

        // Check init code size
        // [EIP-7954] - Amsterdam increases the limit.
        // Mirrors levm's `validate_init_code_size`.
        let max_initcode_size = if fork >= Fork::Amsterdam {
            AMSTERDAM_MAX_INITCODE_SIZE
        } else {
            MAX_INITCODE_SIZE
        };
        if fork >= Fork::Shanghai
            && tx.is_contract_creation()
            && tx.data().len() > max_initcode_size as usize
        {
            return Err(MempoolError::TxMaxInitCodeSizeError);
        }

        // EIP-7825's flat per-tx gas cap applies from Osaka until Amsterdam, which
        // supersedes it with the EIP-8037 gas model: there EIP-7825 bounds the
        // execution-gas dimension and `tx.gas` as a whole is capped at
        // TX_MAX_TOTAL_GAS_LIMIT_AMSTERDAM instead. Mirrors levm's `default_hook`,
        // so the pool does not accept a transaction execution would reject.
        let total_gas_cap = if fork >= Fork::Amsterdam {
            TX_MAX_TOTAL_GAS_LIMIT_AMSTERDAM
        } else {
            POST_OSAKA_GAS_LIMIT_CAP
        };
        if fork >= Fork::Osaka && tx.gas_limit() > total_gas_cap {
            // https://eips.ethereum.org/EIPS/eip-7825, https://eips.ethereum.org/EIPS/eip-8037
            return Err(MempoolError::TxMaxGasLimitExceededError(
                tx_hash.unwrap_or_else(|| tx.hash(&NativeCrypto)),
                tx.gas_limit(),
            ));
        }

        // Check gas limit is less than header's gas limit
        if header.gas_limit < tx.gas_limit() {
            return Err(MempoolError::TxGasLimitExceededError);
        }

        // Check priority fee is less or equal than gas fee gap
        if tx.max_priority_fee().unwrap_or(0) > tx.max_fee_per_gas().unwrap_or(0) {
            return Err(MempoolError::TxTipAboveFeeCapError);
        }

        // Admission-time minimum tip floor. Compares the raw tip cap
        // (`max_priority_fee_per_gas` for typed txs, `gas_price` for legacy)
        // against `min_tip_wei`, matching geth's `PriceLimit` check on
        // `tx.GasTipCap()` and reth's check on `max_priority_fee_per_gas`.
        // Using the raw tip cap keeps the admission decision independent of
        // the current base fee, so a tx that paid the floor at admission
        // doesn't get reclassified as under-floor when base fee oscillates.
        // A floor of 0 disables the check.
        if self.options.min_tip_wei > 0 {
            // Saturate to u64::MAX on overflow: a U256 tip cap above u64::MAX
            // wei is astronomically larger than any sane floor, so clamping
            // (and therefore admitting) is the correct direction here. Do not
            // reuse this pattern where truncation would flip a comparison.
            let tip_cap = u64::try_from(tx.gas_tip_cap()).unwrap_or(u64::MAX);
            if tip_cap < self.options.min_tip_wei {
                return Err(MempoolError::TipBelowMinimum {
                    actual: tip_cap,
                    limit: self.options.min_tip_wei,
                });
            }
        }

        // EIP-7702 type-4 structural validation, mirroring LEVM's
        // `validate_type_4_tx` and ordered before the gas checks so the returned
        // error names the structural fault, not a downstream gas symptom. Reject
        // at admission so invalid type-4 txs never enter the pool.
        if let Transaction::EIP7702Transaction(eip7702) = tx {
            // Type-4 txs only exist from Prague onward.
            if fork < Fork::Prague {
                return Err(MempoolError::Eip7702TxPreFork);
            }
            // An empty authorization_list makes the tx invalid.
            if eip7702.authorization_list.is_empty() {
                return Err(MempoolError::EmptyAuthorizationList);
            }
        }

        // Check that the gas limit covers the gas needs for transaction metadata.
        if tx.gas_limit() < mempool::transaction_intrinsic_gas(tx, sender, &header, &config)? {
            return Err(MempoolError::TxIntrinsicGasCostAboveLimitError);
        }

        // Check that the specified blob gas fee is above the minimum value
        if let Some(fee) = tx.max_fee_per_blob_gas() {
            // Blob tx fee checks
            if fee < MIN_BASE_FEE_PER_BLOB_GAS.into() {
                return Err(MempoolError::TxBlobBaseFeeTooLowError);
            }
        };

        // Compute the new tx's cost once and reuse for both the single-tx
        // balance check and the cumulative-balance check below.
        let tx_cost = tx
            .cost_without_base_fee()
            .ok_or(MempoolError::InvalidTxGasvalues)?;

        let maybe_sender_acc_info = self.storage.get_account_info(header_no, sender).await?;
        // Sender's on-chain nonce, used for three things below: (1) folded into
        // the `SenderAdmission` guard so the per-account queued cap, gapped-nonce,
        // and cumulative-balance gates are re-checked *atomically* under the
        // insertion write lock (see `SenderAdmission`) rather than only via the
        // racy pre-filters here; (2) telling executable txs from future ones; and
        // (3) excluding obsoleted (already-mined but not-yet-pruned) txs from the
        // cumulative-balance sum.
        let sender_account_nonce = maybe_sender_acc_info.as_ref().map(|info| info.nonce);

        let sender_balance = if let Some(sender_acc_info) = maybe_sender_acc_info {
            if nonce < sender_acc_info.nonce || nonce == u64::MAX {
                return Err(MempoolError::NonceTooLow);
            }

            // EIP-3607: reject txs from senders with deployed code, unless
            // the code is an EIP-7702 delegation designation (the account is
            // still an EOA in spirit, just pointing at delegate code).
            //
            // Frame transactions are exempt: EIP-8141 ("Transaction
            // origination") explicitly does NOT apply the EIP-3607 restriction
            // to them, since a frame tx's `SENDER` frame legitimately
            // originates calls where `tx.sender` is a contract account.
            //
            // Length-based fast path: any code whose length isn't exactly
            // `EIP7702_DELEGATED_CODE_LEN` (23) cannot be a delegation, so
            // we reject without loading the bytecode. Only when the metadata
            // length matches do we fetch + verify the prefix. This avoids
            // pulling potentially large contract bytecode on every contract
            // sender that hits admission.
            if !is_frame_tx && sender_acc_info.code_hash != *EMPTY_KECCAK_HASH {
                let metadata_len = self
                    .storage
                    .get_code_metadata(sender_acc_info.code_hash)?
                    .map(|m| m.length);
                let is_delegation = if metadata_len == Some(EIP7702_DELEGATED_CODE_LEN as u64) {
                    // Metadata says the code is delegation-shaped; if the
                    // bytecode is then missing from the store, the DB is
                    // inconsistent — surface that as `StoreError` instead of
                    // silently treating the sender as a contract (which would
                    // wrongly reject a valid 7702-delegated EOA).
                    let code = self
                        .storage
                        .get_account_code(sender_acc_info.code_hash)?
                        .ok_or_else(|| {
                            StoreError::Custom(format!(
                                "code missing for hash {:?} despite present metadata",
                                sender_acc_info.code_hash
                            ))
                        })?;
                    is_eip7702_delegation(code.code())
                } else {
                    false
                };
                if !is_delegation {
                    return Err(MempoolError::SenderIsContract);
                }
            }

            // Skip the balance check for frame txs (payer unknown until execution).
            if !is_frame_tx && tx_cost > sender_acc_info.balance {
                return Err(MempoolError::NotEnoughBalance);
            }

            sender_acc_info.balance
        } else if !is_frame_tx {
            // An account that is not in the database cannot possibly have enough balance to cover the transaction cost
            return Err(MempoolError::NotEnoughBalance);
        } else {
            // Frame tx from a not-yet-existent sender. This is legitimate for
            // sponsored transactions, where a separate funded payer covers gas,
            // so we cannot reject on balance. The account's implied nonce is 0
            // (EIP-8141: `tx.nonce == state[tx.sender].nonce`), so apply the same
            // nonce sanity guard as the existing-account path instead of skipping
            // nonce validation entirely. `nonce < 0` is impossible for a u64, so
            // only the u64::MAX sentinel is rejectable here; a fresh sender's
            // nonce-0 tx still passes.
            if nonce == u64::MAX {
                return Err(MempoolError::NonceTooLow);
            }
            // Frame txs skip the cumulative balance check below, so this
            // sentinel is never read; it only satisfies the block's type.
            U256::zero()
        };

        // On-chain nonce for the gap-admission check below (0 for a
        // not-yet-existent sender, matching the implied EIP-8141 nonce).
        let sender_acc_nonce = sender_account_nonce.unwrap_or(0);

        // Check the nonce of pendings TXs in the mempool from the same sender
        // If it exists check if the new tx has higher fees
        let tx_to_replace_hash = self.mempool.find_tx_to_replace_with_hash(
            sender,
            nonce,
            tx,
            tx_hash,
            self.options.price_bump_percent,
            self.options.blob_price_bump_percent,
        )?;

        // Cumulative balance check across this sender's pending transactions.
        // Without this, a sender at the per-sender slot cap can have only one
        // of their N pending txs be fundable, with the other N-1 being
        // guaranteed-fail spam wasting pool space.
        //
        // `sum_cost_for_sender` recomputes the sender total excluding the
        // tx being replaced (instead of subtracting after the fact) so a
        // `None`-cost or missing tx can't silently zero the total via
        // `MAX - MAX = 0`. It also fails closed on any inconsistency so the
        // gate can't be bypassed by an invariant violation. Obsoleted txs
        // (nonce below the sender's on-chain nonce — already mined but not yet
        // pruned) are excluded so they don't inflate the required balance.
        //
        // Skipped for frame txs: their payer is unknown until execution, so
        // (matching the single-tx balance check above) they are not gated on
        // the sender's balance.
        if !is_frame_tx {
            let existing_cost = self.mempool.sum_cost_for_sender(
                sender,
                sender_account_nonce.unwrap_or(0),
                tx_to_replace_hash,
            )?;
            let total = existing_cost
                .checked_add(tx_cost)
                .ok_or(MempoolError::InvalidTxGasvalues)?;
            if total > sender_balance {
                return Err(MempoolError::InsufficientCumulativeBalance {
                    required: total,
                    available: sender_balance,
                });
            }
        }

        if tx
            .chain_id()
            .is_some_and(|chain_id| chain_id != config.chain_id)
        {
            return Err(MempoolError::InvalidChainId(config.chain_id));
        }

        // When the mempool is heavily occupied, reject incoming transactions
        // whose nonce is not contiguous with the sender's on-chain nonce. This
        // prevents a flood of gapped-nonce spam txs from pinning pool budget
        // that productive txs could use. Replacements (same nonce as a tx
        // already in the pool) bypass this rule since they are not gapped.
        //
        // Read occupancy once and reuse it for both the gate check and the
        // error message — taking the read lock twice (a separate check plus a
        // re-read for the message) would allow TOCTOU drift where the reported
        // occupancy differs from the value the gate fired on.
        let threshold = self.options.gap_admit_occupancy_threshold;
        if tx_to_replace_hash.is_none() && nonce != sender_acc_nonce && threshold < 100 {
            let occupancy_pct = self.mempool.occupancy_pct()?;
            if occupancy_pct >= threshold {
                let nonce_gap = nonce.saturating_sub(sender_acc_nonce);
                return Err(MempoolError::GapAdmissionDeniedUnderPressure {
                    occupancy_pct,
                    nonce_gap,
                });
            }
        }

        // EIP-8141 §Mempool: run the validation-trace simulation + paymaster
        // availability accounting LAST, after the cheap stateless and nonce/fee
        // checks have passed, so a malformed nonce / fee / size never pays for an
        // EVM simulation.
        if let Transaction::FrameTransaction(frame_tx) = tx {
            // Re-derive the (pure) prefix; structural validity was already
            // checked above, so this cannot fail here.
            let prefix = frame_tx.validation_prefix().map_err(MempoolError::from)?;

            // Run the validation-trace simulation over a FRESH, throwaway
            // `StoreVmDatabase` at the canonical head (the same state source the
            // payload builder uses). This is a local peer policy: it never
            // touches consensus or block-building, may over-reject, and must
            // never under-reject. The observer enforces the ERC-7562-style trace
            // rules; the outcome reports whether the prefix established a payer
            // within the verify-gas budget and which sender slots / paymaster it
            // touched.
            let vm_db = StoreVmDatabase::new(self.storage.clone(), header.clone())
                .map_err(|err| MempoolError::FrameTxValidationFailed(err.to_string()))?;
            let mut vm = self
                .new_evm(vm_db)
                .map_err(|err| MempoolError::FrameTxValidationFailed(err.to_string()))?;
            // OQ1: no canonical paymaster bytecode is resolvable, so no canonical
            // code hash is passed (the canonical-pay-frame exemption never fires).
            let outcome = vm
                .simulate_frame_validation_prefix(tx, &header, &prefix, None)
                .map_err(|err| MempoolError::FrameTxValidationFailed(err.to_string()))?;
            if !outcome.passed {
                return Err(MempoolError::FrameTxValidationFailed(
                    outcome
                        .violation
                        .unwrap_or_else(|| "validation prefix did not pass".to_string()),
                ));
            }

            // Paymaster availability accounting (EIP-8141). The simulation
            // identified the payer (paymaster) and whether its code matched the
            // canonical paymaster hash (always false today, OQ1). Reserve an upper
            // bound on the tx's cost against the paymaster's head balance, summed
            // with all other pending reservations for that paymaster so
            // concurrently pending sponsored txs cannot collectively overdraw it.
            let max_cost = outcome.reservation_ceiling;
            if let Some((paymaster, code_is_canonical)) = outcome.accessed_paymaster {
                // OQ1: re-derive the canonical flag from the paymaster's head
                // code so the (currently always-false) determination lives in
                // one place. The storage read is skipped entirely until the
                // canonical bytecode hash is pinned upstream (the sentinel),
                // since `is_canonical_paymaster` can only return false until then.
                let is_canonical = if FRAME_CANONICAL_PAYMASTER_CODE_HASH == H256::zero() {
                    code_is_canonical
                } else {
                    let paymaster_code = self
                        .storage
                        .get_code_by_account_address(header_no, paymaster)
                        .await?
                        .map(|code| code.code_bytes())
                        .unwrap_or_default();
                    code_is_canonical || is_canonical_paymaster(&paymaster_code)
                };

                let paymaster_balance = self
                    .storage
                    .get_account_info(header_no, paymaster)
                    .await?
                    .map(|info| info.balance)
                    .unwrap_or_else(U256::zero);
                let reserved = self.mempool.reserved_pending_cost(paymaster)?;

                // Fee-bump exemption: a same-nonce replacement removes the old tx
                // (releasing its reservation and noncanonical slot) before the new
                // one is inserted. This UNLOCKED pre-filter still counts the old
                // tx's reservation, so it would falsely reject the bump on both
                // availability and the per-paymaster limit. Skip the whole
                // pre-filter for replacements; the locked re-check in
                // `add_transaction` runs AFTER the old tx is removed and is the
                // authoritative guard. The pre-filter only avoids running the EVM
                // simulation's downstream work for clearly-rejectable fresh txs.
                let is_fee_bump_replacement = tx_to_replace_hash.is_some();
                if !is_fee_bump_replacement {
                    if is_canonical {
                        // Canonical paymaster: balance minus reservations minus the
                        // pending withdrawal amount (OQ3: ethrex has no paymaster
                        // withdrawal queue, so the withdrawal amount is treated as
                        // 0) must cover the max cost.
                        let withdrawal_amount = U256::zero();
                        let available = paymaster_balance
                            .saturating_sub(reserved)
                            .saturating_sub(withdrawal_amount);
                        if available < max_cost {
                            return Err(MempoolError::FrameTxPaymasterUnderfunded);
                        }
                    } else {
                        // Non-canonical paymaster: balance minus reservations must
                        // cover the max cost, AND at most
                        // FRAME_TX_MAX_PENDING_NONCANONICAL_PAYMASTER pending txs
                        // may be sponsored by this paymaster.
                        let available = paymaster_balance.saturating_sub(reserved);
                        if available < max_cost {
                            return Err(MempoolError::FrameTxPaymasterUnderfunded);
                        }
                        if self.mempool.noncanonical_paymaster_pending(paymaster)?
                            >= ethrex_common::types::FRAME_TX_MAX_PENDING_NONCANONICAL_PAYMASTER
                        {
                            return Err(MempoolError::FrameTxNonCanonicalPaymasterLimit);
                        }
                    }
                }

                // Defer the increment to `add_transaction`, which re-checks
                // availability + the non-canonical limit under the write lock
                // (this unlocked check is a pre-filter). A tx failing any later
                // admission check must not leak a reservation.
                frame_reservation = Some(FramePaymasterReservation {
                    paymaster,
                    reserved_cost: max_cost,
                    is_canonical,
                    paymaster_balance,
                });
            }
        }

        // Build the per-sender admission guard so `add_transaction` can re-run
        // the queued-cap (#6603), gapped-nonce (#6609), and cumulative-balance
        // (#6606) gates atomically under the insertion write lock — the checks
        // above are an unlocked pre-filter (issue #6938). `None` when the sender
        // has no account (only frame txs reach here in that case, and they are
        // not per-sender rate-limited on nonce/balance).
        let sender_admission = sender_account_nonce.map(|account_nonce| SenderAdmission {
            account_nonce,
            queued_max: self.options.max_queued_txs_per_account,
            gap_threshold: self.options.gap_admit_occupancy_threshold,
            // Frame txs are not balance-gated (payer unknown until execution).
            balance_check: (!is_frame_tx).then_some(BalanceCheck {
                tx_cost,
                sender_balance,
            }),
        });

        Ok((frame_reservation, sender_admission))
    }

    /// Marks the node's chain as up to date with the current chain
    /// Once the initial sync has taken place, the node will be considered as sync
    pub fn set_synced(&self) {
        if !self.is_synced.swap(true, Ordering::Relaxed) {
            self.storage.notify_sync_status_changed();
        }
    }

    /// Marks the node's chain as not up to date with the current chain.
    /// This will be used when the node is one batch or more behind the current chain.
    pub fn set_not_synced(&self) {
        if self.is_synced.swap(false, Ordering::Relaxed) {
            // `eth_syncing` reports a synced node only while this is set.
            self.storage.forget_synced();
            self.storage.notify_sync_status_changed();
        }
    }

    /// Returns whether the node's chain is up to date with the current chain
    /// This will be true if the initial sync has already taken place and does not reflect whether there is an ongoing sync process
    /// The node should accept incoming p2p transactions if this method returns true
    pub fn is_synced(&self) -> bool {
        self.is_synced.load(Ordering::Relaxed)
    }

    /// Records whether this node's state sync still depends on `GetTrieNodes`.
    pub fn set_state_sync_needs_trie_nodes(&self, needs: bool) {
        self.snap_syncing.store(needs, Ordering::Relaxed);
    }

    /// Returns whether this node's state sync still depends on `GetTrieNodes`.
    ///
    /// This is what decides whether snap/2 may be offered to a peer. snap/2
    /// removes `GetTrieNodes`, so negotiating it costs a node the only trie
    /// reconciliation snap/1 has. A snap sync therefore starts out withholding
    /// snap/2 and only offers it once it has committed to the snap/2 path,
    /// which never asks for trie nodes.
    ///
    /// Unlike [`Self::is_synced`], which only says whether the chain is up to
    /// date, this tracks the state sync itself.
    pub fn state_sync_needs_trie_nodes(&self) -> bool {
        self.snap_syncing.load(Ordering::Relaxed)
    }

    pub fn get_p2p_transaction_by_hash(&self, hash: &H256) -> Result<P2PTransaction, StoreError> {
        // --mempool.private: never serve private txs over P2P, even if a peer
        // somehow learned the hash. The spec for `GetPooledTransactions`
        // explicitly allows skipping unavailable transactions, so we mirror
        // the "not found" path the caller already handles.
        if self.mempool.is_private(*hash)? {
            return Err(StoreError::Custom(format!(
                "Hash {hash} is private and must not propagate",
            )));
        }
        let Some(tx) = self.mempool.get_transaction_by_hash(*hash)? else {
            return Err(StoreError::Custom(format!(
                "Hash {hash} not found in the mempool",
            )));
        };
        let result = match tx {
            Transaction::LegacyTransaction(itx) => P2PTransaction::LegacyTransaction(itx),
            Transaction::EIP2930Transaction(itx) => P2PTransaction::EIP2930Transaction(itx),
            Transaction::EIP1559Transaction(itx) => P2PTransaction::EIP1559Transaction(itx),
            Transaction::EIP4844Transaction(itx) => {
                let Some(bundle) = self.mempool.get_blobs_bundle(*hash)? else {
                    return Err(StoreError::Custom(format!(
                        "Blob transaction present without its bundle: hash {hash}",
                    )));
                };

                P2PTransaction::EIP4844TransactionWithBlobs(WrappedEIP4844Transaction {
                    tx: itx,
                    wrapper_version: (bundle.version != 0).then_some(bundle.version),
                    blobs_bundle: bundle,
                })
            }
            Transaction::EIP7702Transaction(itx) => P2PTransaction::EIP7702Transaction(itx),
            // Exclude privileged transactions as they are only created
            // by the lead sequencer. In the future, they might get gossiped
            // like the rest.
            Transaction::PrivilegedL2Transaction(_) => {
                return Err(StoreError::Custom(
                    "Privileged Transactions are not supported in P2P".to_string(),
                ));
            }
            Transaction::FeeTokenTransaction(itx) => P2PTransaction::FeeTokenTransaction(itx),
            // Frame transactions (EIP-8141) have no blobs bundle, so no bundle
            // lookup is needed; they are served on request like other typed txs.
            Transaction::FrameTransaction(itx) => P2PTransaction::FrameTransaction(itx),
        };

        Ok(result)
    }

    pub fn new_evm<D: VmDatabase + 'static>(&self, vm_db: D) -> Result<Evm, EvmError> {
        new_evm(&self.options.r#type, vm_db)
    }

    /// The [`VMType`] this chain executes with. Exposed so the RPC layer can answer
    /// fork-and-VM-dependent questions — whether an address is a precompile, say — without
    /// having to build an [`Evm`] first.
    pub fn vm_type(&self) -> Result<VMType, EvmError> {
        vm_type_for(&self.options.r#type)
    }

    /// [`Blockchain::new_evm`] for the RPC simulation paths that honor geth's State
    /// Override Set (`eth_call`, `eth_estimateGas`, `eth_createAccessList`,
    /// `debug_traceCall`).
    ///
    /// A State Override Set has two independent effects and they must be installed
    /// together: the per-account overlay ([`OverlaidVmDatabase`]) and the
    /// `movePrecompileToAddress` relocations, which live in the EVM rather than the
    /// database because they change dispatch, not state. This constructor is the only
    /// way to build the overlay, so the relocations can't be forgotten at a call site.
    ///
    /// `base_block_number` is the number of the real header the call is made against;
    /// see [`OverlaidVmDatabase::new`].
    pub fn new_overlaid_evm<D: VmDatabase + Clone + 'static>(
        &self,
        inner: D,
        overrides: Arc<BTreeMap<Address, StateOverride>>,
        base_block_number: BlockNumber,
    ) -> Result<Evm, EvmError> {
        let moves = precompile_moves(&overrides);
        let mut evm = self.new_evm(OverlaidVmDatabase::new(inner, overrides, base_block_number))?;
        evm.set_precompile_moves(moves);
        Ok(evm)
    }

    /// Get the current fork of the chain, based on the latest block's timestamp
    pub fn current_fork(&self) -> Result<Fork, StoreError> {
        let chain_config = self.storage.get_chain_config();
        let latest_block_number = self.storage.get_latest_block_number()?;
        let latest_block = self
            .storage
            .get_block_header(latest_block_number)?
            .ok_or(StoreError::Custom("Latest block not in DB".to_string()))?;
        Ok(chain_config.fork(latest_block.timestamp))
    }
}

/// Collapse a root branch node into an extension or leaf if it has only one valid child.
/// Returns `None` if there are no valid children.
fn collapse_root_node(
    trie_ctx: &TrieReadContext,
    prefix: Option<H256>,
    root: BranchNode,
) -> Result<Option<Node>, StoreError> {
    let mut single_choice: Option<usize> = None;
    for (idx, choice) in root.choices.iter().enumerate() {
        if choice.is_valid() {
            if single_choice.is_some() {
                return Ok(Some(Node::Branch(Box::from(root))));
            }
            single_choice = Some(idx);
        }
    }
    let Some(choice) = single_choice else {
        return Ok(None);
    };
    let child_path = Nibbles::from_hex(vec![choice as u8]);
    let only_child = &root.choices[choice];
    let collapsed = match only_child {
        NodeRef::Node(node, _) => match node.as_ref() {
            Node::Branch(_) => {
                // Keep the existing `NodeRef` (preserving its memoized `OnceLock<NodeHash>`)
                // so committing the collapsed root `ExtensionNode` does not re-hash or re-emit
                // a child branch already committed by its shard worker.
                ExtensionNode::new(child_path, only_child.clone()).into()
            }
            Node::Extension(extension_node) => {
                let mut extension_node = extension_node.clone();
                extension_node.prefix.prepend(choice as u8);
                extension_node.into()
            }
            Node::Leaf(leaf) => {
                let mut leaf = leaf.clone();
                leaf.partial.prepend(choice as u8);
                leaf.into()
            }
        },
        noderef @ NodeRef::Hash(expected_hash) => {
            let trie = match prefix {
                Some(account_hash) => trie_ctx.open_storage_trie(account_hash, *EMPTY_TRIE_HASH)?,
                None => trie_ctx.open_state_trie()?,
            };
            let Some(node) = noderef.get_node_checked(trie.db(), child_path.clone())? else {
                return Err(StoreError::Trie(TrieError::InconsistentTree(Box::new(
                    ethrex_trie::InconsistentTreeError::NodeNotFoundOnBranchNode(
                        expected_hash.finalize(&NativeCrypto),
                        root.compute_hash(&NativeCrypto).finalize(&NativeCrypto),
                        child_path,
                    ),
                ))));
            };
            match Arc::unwrap_or_clone(node) {
                Node::Branch(_) => {
                    // The child branch already exists in the DB at `[choice]` with verified
                    // hash `expected_hash`; retain `noderef.clone()` so committing the root
                    // `ExtensionNode` does not re-emit the unchanged branch.
                    ExtensionNode::new(child_path, noderef.clone()).into()
                }
                Node::Extension(mut extension_node) => {
                    extension_node.prefix.prepend(choice as u8);
                    extension_node.into()
                }
                Node::Leaf(mut leaf) => {
                    leaf.partial.prepend(choice as u8);
                    leaf.into()
                }
            }
        }
    };
    Ok(Some(collapsed))
}

/// Collect the state trie shard and send results.
#[allow(clippy::too_many_arguments)]
fn collect_and_send(
    index: u8,
    state_trie: &mut Trie,
    storage_nodes: &mut Vec<(H256, Vec<TrieNode>)>,
    storage_roots: &mut Vec<(H256, H256)>,
    prior_storage_roots: &mut Vec<(H256, H256)>,
    prior_code_hashes: &mut FxHashMap<H256, H256>,
    tx: Sender<CollectedStateMsg>,
) -> Result<(), StoreError> {
    let (subroot, state_nodes) = collect_trie(index, std::mem::take(state_trie))?;
    tx.send(CollectedStateMsg {
        index,
        subroot,
        state_nodes,
        storage_nodes: std::mem::take(storage_nodes),
        storage_roots: std::mem::take(storage_roots),
        prior_storage_roots: std::mem::take(prior_storage_roots),
        prior_code_hashes: std::mem::take(prior_code_hashes).into_iter().collect(),
    })
    .map_err(|e| StoreError::Custom(format!("send error: {e}")))?;
    Ok(())
}

/// Open or get an existing storage trie for the given account prefix using the worker's
/// shared [`TrieReadContext`].
fn get_or_open_storage_trie<'a>(
    storage_tries: &'a mut FxHashMap<H256, Trie>,
    trie_ctx: &TrieReadContext,
    prefix: H256,
    storage_root: H256,
) -> Result<&'a mut Trie, StoreError> {
    match storage_tries.entry(prefix) {
        Entry::Occupied(e) => Ok(e.into_mut()),
        Entry::Vacant(e) => Ok(e.insert(trie_ctx.open_storage_trie(prefix, storage_root)?)),
    }
}

/// Stable-sort, deduplicate (last-write-wins), optionally BFS-prefetch, and apply storage
/// slot updates to `trie`.
///
/// Every zero write unconditionally records a flat-KV leaf removal tombstone before calling
/// `trie.remove(...)` (and any later non-zero `trie.insert(...)` for the same key automatically
/// cancels that tombstone), so flat-KV tombstones survive temporary empty-trie transitions
/// including post-wipe deduplication batches.
fn apply_storage_slots(
    trie: &mut Trie,
    mut slots: Vec<(H256, U256)>,
    prefetch_threshold: usize,
) -> Result<(), StoreError> {
    // `prefetch_sorted` requires ascending paths; slots arrive in routing order.
    // H256 sorts bytewise, matching nibble order, so sorting by key gives the
    // order `Nibbles::from_bytes` needs. The sort MUST be stable: the streaming
    // path buffers per-tx updates, so the same slot can appear more than once
    // (written by successive txs in the block) and the last write must win, as it
    // does in the per-slot insert path. A stable sort keeps equal keys in arrival
    // (tx) order so the final insert below applies the latest value last. Use
    // `sort_by` (stable), NOT `sort_unstable_by`, or duplicate slots regress.
    if slots.len() > 1 {
        slots.sort_by_key(|a| a.0);
        let mut write = 0usize;
        for read in 0..slots.len() {
            if read + 1 < slots.len() && slots[read].0 == slots[read + 1].0 {
                continue;
            }
            slots[write] = slots[read];
            write += 1;
        }
        slots.truncate(write);
    }
    if slots.len() >= prefetch_threshold {
        let paths: Vec<Nibbles> = slots
            .iter()
            .map(|(k, _)| Nibbles::from_bytes(k.as_bytes()))
            .collect();
        trie.prefetch_sorted(&paths)?;
    }
    for (hashed_key, value) in slots {
        if value.is_zero() {
            trie.record_pending_removal(hashed_key.as_bytes());
            trie.remove(hashed_key.as_bytes())?;
        } else {
            trie.insert(hashed_key.as_bytes().to_vec(), value.encode_to_vec())?;
        }
    }
    Ok(())
}

/// Flush one sharded storage trie's buffered slots (streaming merkleizer path). Opens the
/// trie if needed, breadth-first prefetches the touched nodes in one batch when
/// the slice clears the threshold, then applies the inserts/removes. Warming-only:
/// `prefetch_sorted` installs decoded nodes hash-preservingly, so the resulting
/// storage root is byte-identical to the per-slot path.
fn flush_storage_buffer(
    storage_tries: &mut FxHashMap<H256, Trie>,
    trie_ctx: &TrieReadContext,
    prefix: H256,
    storage_root: H256,
    slots: Vec<(H256, U256)>,
) -> Result<(), StoreError> {
    let trie = get_or_open_storage_trie(storage_tries, trie_ctx, prefix, storage_root)?;
    apply_storage_slots(trie, slots, STREAM_STORAGE_PREFETCH_THRESHOLD)
}

/// Per-account state for storage tries kept local on their owning account shard worker
/// (below [`STREAM_LOCAL_STORAGE_SHARD_THRESHOLD`] writes).
struct LocalStorageAccount {
    /// Parent storage root (or `EMPTY_TRIE_HASH` once wiped).
    storage_root: H256,
    /// Whether storage was wiped (`removed` or `removed_storage`) in this block.
    wiped: bool,
    /// All `(hashed_key, value)` writes received since start or last wipe (strictly fewer
    /// than `STREAM_LOCAL_STORAGE_SHARD_THRESHOLD` entries). Kept in arrival order so if a
    /// later tx crosses the threshold after an idle flush, promotion replays cleanly to all
    /// 16 shards.
    all_slots: Vec<(H256, U256)>,
    /// Index into `all_slots` of the first slot not yet applied to `trie`.
    applied_len: usize,
    /// Lazily opened local storage trie.
    trie: Option<Trie>,
}

/// Apply any unapplied slots of a local storage account to its `Trie` (opening it lazily).
fn flush_local_storage_account(
    trie_ctx: &TrieReadContext,
    prefix: H256,
    local: &mut LocalStorageAccount,
) -> Result<(), StoreError> {
    if local.applied_len >= local.all_slots.len() {
        return Ok(());
    }
    let trie = match local.trie.as_mut() {
        Some(t) => t,
        None => local
            .trie
            .insert(trie_ctx.open_storage_trie(prefix, local.storage_root)?),
    };
    let pending = local.all_slots[local.applied_len..].to_vec();
    apply_storage_slots(trie, pending, STREAM_LOCAL_STORAGE_PREFETCH_THRESHOLD)?;
    local.applied_len = local.all_slots.len();
    Ok(())
}

/// Flush any remaining slots of a local storage account and return its ready-to-commit `Trie`.
fn finalize_local_storage_account(
    trie_ctx: &TrieReadContext,
    prefix: H256,
    mut local: LocalStorageAccount,
) -> Result<(H256, Trie), StoreError> {
    flush_local_storage_account(trie_ctx, prefix, &mut local)?;
    let trie = match local.trie {
        Some(t) => t,
        None => trie_ctx.open_storage_trie(prefix, local.storage_root)?,
    };
    Ok((prefix, trie))
}

/// Commit a batch of unsharded local storage tries together via [`NodeRef::commit_many_sequential`],
/// pooling dirty nodes at equal depths across all tries for 4/8-way SIMD Keccak with zero
/// `branchify`, zero `StorageShard` hops, and zero `collapse_root_node` overhead.
fn collect_local_storage_tries_batch(
    mut tries: Vec<(H256, Trie)>,
) -> Vec<(H256, H256, Vec<TrieNode>)> {
    if tries.is_empty() {
        return Vec::new();
    }
    let mut all_nodes: Vec<Vec<TrieNode>> = (0..tries.len()).map(|_| Vec::new()).collect();
    {
        let mut batch_refs: Vec<(Nibbles, &mut NodeRef)> = tries
            .iter_mut()
            .map(|(_, trie)| (Nibbles::default(), &mut trie.root))
            .collect();
        NodeRef::commit_many_sequential(&mut batch_refs, &mut all_nodes, &NativeCrypto);
    }
    let mut results = Vec::with_capacity(tries.len());
    for ((prefix, mut trie), mut nodes) in tries.into_iter().zip(all_nodes) {
        let root_hash = trie.hash_no_commit_sequential(&NativeCrypto);
        if root_hash == *EMPTY_TRIE_HASH {
            nodes.push((Nibbles::default(), vec![RLP_NULL]));
        }
        trie.drain_pending_removals(&mut nodes);
        defer_drop(trie);
        results.push((prefix, root_hash, nodes));
    }
    results
}

/// Lightweight counting semaphore used on hybrid/low-core hosts (`<= 12` fast CPUs) to cap
/// how many of the 16 merkle shard workers actively crunch trie I/O & Keccak *while block
/// execution is still streaming*. Released immediately via [`Self::release_all`] once execution
/// closes the update channel, and never held across channel `recv`, so deadlock is impossible.
struct MerkleExecGate {
    state: std::sync::Mutex<usize>,
    cvar: std::sync::Condvar,
    limit: usize,
    released: AtomicBool,
}

struct MerkleExecPermit<'a>(&'a MerkleExecGate);

impl MerkleExecGate {
    fn new(limit: usize) -> Self {
        Self {
            state: std::sync::Mutex::new(0),
            cvar: std::sync::Condvar::new(),
            limit: limit.max(1),
            released: AtomicBool::new(false),
        }
    }

    fn acquire(&self) -> Option<MerkleExecPermit<'_>> {
        if self.released.load(Ordering::Acquire) {
            return None;
        }
        let mut active = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        while *active >= self.limit && !self.released.load(Ordering::Acquire) {
            active = self
                .cvar
                .wait(active)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
        }
        if self.released.load(Ordering::Acquire) {
            return None;
        }
        *active += 1;
        Some(MerkleExecPermit(self))
    }

    fn release_all(&self) {
        self.released.store(true, Ordering::Release);
        let _guard = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        self.cvar.notify_all();
    }
}

impl Drop for MerkleExecPermit<'_> {
    fn drop(&mut self) {
        let mut active = self
            .0
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *active = active.saturating_sub(1);
        self.0.cvar.notify_one();
    }
}

#[cfg(test)]
#[derive(Default)]
struct SubtrieTestCounters {
    local_idle_flushes: AtomicUsize,
    sharded_idle_flushes: AtomicUsize,
    sharded_threshold_flushes: AtomicUsize,
    warming_wait_timeouts: AtomicUsize,
    cached_parent_hits: AtomicUsize,
    state_trie_fallbacks: AtomicUsize,
}

#[cfg(test)]
#[derive(Default)]
struct BalCacheTestCounters {
    stage_b_hits: AtomicUsize,
    stage_b_fallbacks: AtomicUsize,
    stage_b5_hits: AtomicUsize,
    stage_b5_fallbacks: AtomicUsize,
}

#[allow(clippy::too_many_arguments)]
fn handle_subtrie_inner(
    trie_ctx: TrieReadContext,
    rx: cb::Receiver<WorkerRequest>,
    index: u8,
    worker_senders: Vec<cb::Sender<WorkerRequest>>,
    shutdown_rx: cb::Receiver<()>,
    warming_done: &AtomicBool,
    exec_gate: Option<&MerkleExecGate>,
    report_storage_roots: bool,
    #[cfg(test)] test_counters: Option<&SubtrieTestCounters>,
) -> Result<(), StoreError> {
    let mut state_trie = trie_ctx.open_state_trie()?;
    let mut storage_nodes: Vec<(H256, Vec<TrieNode>)> = vec![];
    // Storage roots this worker resolved, reported with its collected state when asked for.
    let mut storage_roots: Vec<(H256, H256)> = vec![];
    // Parent storage roots of accounts this worker removed or cleared, recorded once per account
    // from the parent state trie before overwriting `accounts[prefix].storage_root`.
    let mut prior_storage_roots: Vec<(H256, H256)> = vec![];
    let mut recorded_prior_roots: FxHashSet<H256> = Default::default();
    // Parent code hashes of accounts whose code changed or carried a code payload, recorded
    // once from the parent state trie before overwriting `accounts[prefix].code_hash`.
    let mut prior_code_hashes: FxHashMap<H256, H256> = Default::default();
    let mut accounts: FxHashMap<H256, AccountState> = Default::default();
    let mut expected_shards: FxHashMap<H256, u16> = Default::default();
    let mut storage_state: FxHashMap<H256, PreMerkelizedAccountState> = Default::default();
    let mut received_shards: FxHashMap<H256, u16> = Default::default();
    let mut pending_storage_accounts: usize = 0;
    let mut pending_collect_tx: Option<Sender<CollectedStateMsg>> = None;
    // Sharded storage tries (for accounts crossing `STREAM_LOCAL_STORAGE_SHARD_THRESHOLD`).
    let mut storage_tries: FxHashMap<H256, Trie> = Default::default();
    // Per sharded storage trie, slots buffered until they can be flushed as a prefetched
    // batch (see `flush_storage_buffer`). Value is (storage_root, pending slots).
    // Cleared on delete; fully drained before storage collection begins.
    let mut storage_buffer: FxHashMap<H256, (H256, Vec<(H256, U256)>)> = Default::default();
    // Local (unsharded) storage accounts owned by this worker (`prefix[0] >> 4 == index`).
    // Strictly disjoint from `expected_shards`.
    let mut local_accounts: FxHashMap<H256, LocalStorageAccount> = Default::default();
    // Subset of `local_accounts` with unapplied slots pending idle flush (O(dirty) flush).
    let mut dirty_local_accounts: FxHashSet<H256> = Default::default();

    // Held until collection finishes to keep cross-worker channels open.
    let mut worker_senders: Option<Vec<cb::Sender<WorkerRequest>>> = Some(worker_senders);
    // When active, we finalize batches of storage tries per loop iteration,
    // interleaving with incoming StorageShard messages.
    let mut collecting_storages = false;
    let mut routing_complete = false;
    let mut routing_done_mask: u16 = 0;
    let mut storage_to_collect: Vec<(H256, Trie)> = vec![];
    let mut local_to_collect: Vec<(H256, LocalStorageAccount)> = vec![];

    loop {
        // When collecting storages, finalize sharded tries first (unblocking peer workers'
        // StorageShards ASAP) and then local tries in batches so `commit_many_sequential`
        // keeps 4/8-way SIMD Keccak saturated while still interleaving incoming messages.
        if collecting_storages {
            if !storage_to_collect.is_empty() {
                let senders = worker_senders
                    .as_ref()
                    .expect("collecting after senders dropped");
                let batch_n = storage_to_collect.len().min(COLLECT_STORAGE_BATCH_SIZE);
                let split_at = storage_to_collect.len() - batch_n;
                let batch = storage_to_collect.drain(split_at..).collect();
                for (prefix, root, nodes) in collect_tries_batch(index, batch)? {
                    let bucket = prefix.as_fixed_bytes()[0] >> 4;
                    senders[bucket as usize]
                        .send(WorkerRequest::StorageShard {
                            prefix,
                            index,
                            subroot: root,
                            nodes,
                        })
                        .map_err(|e| StoreError::Custom(format!("send error: {e}")))?;
                }
            } else if !local_to_collect.is_empty() {
                let batch_n = local_to_collect.len().min(COLLECT_STORAGE_BATCH_SIZE);
                let split_at = local_to_collect.len() - batch_n;
                let mut ready_tries = Vec::with_capacity(batch_n);
                for (prefix, local) in local_to_collect.drain(split_at..) {
                    ready_tries.push(finalize_local_storage_account(&trie_ctx, prefix, local)?);
                }
                for (prefix, new_storage_root, nodes) in
                    collect_local_storage_tries_batch(ready_tries)
                {
                    storage_nodes.push((prefix, nodes));
                    let old_state = accounts.get_mut(&prefix).expect("loaded in ProcessAccount");
                    old_state.storage_root = new_storage_root;
                    if report_storage_roots {
                        storage_roots.push((prefix, new_storage_root));
                    }
                    let path = prefix.as_bytes();
                    if *old_state != AccountState::default() {
                        state_trie.insert(path.to_vec(), old_state.encode_to_vec())?;
                    } else {
                        state_trie.remove(path)?;
                    }
                }
            } else {
                // All storage tries finalized
                worker_senders = None;
                collecting_storages = false;
                // Check if deferred collect can resolve now
                if pending_storage_accounts == 0
                    && let Some(tx) = pending_collect_tx.take()
                {
                    collect_and_send(
                        index,
                        &mut state_trie,
                        &mut storage_nodes,
                        &mut storage_roots,
                        &mut prior_storage_roots,
                        &mut prior_code_hashes,
                        tx,
                    )?;
                    break;
                }
            }
        }

        // When collecting or holding unflushed storage buffers after warming finishes, poll
        // non-blocking so we interleave message handling with flush/collection work. While
        // warming is still running with buffered slots waiting, block with a 1ms timeout so
        // the `warming_done` transition wakes flushing promptly without busy-spinning.
        let has_buffered_storage = !storage_buffer.is_empty() || !dirty_local_accounts.is_empty();
        let ready_to_flush =
            !collecting_storages && has_buffered_storage && warming_done.load(Ordering::Acquire);
        let msg = if collecting_storages || ready_to_flush {
            match rx.try_recv() {
                Ok(msg) => msg,
                Err(TryRecvError::Disconnected) => break,
                Err(TryRecvError::Empty) => {
                    // Check for shutdown signal from watcher
                    if matches!(shutdown_rx.try_recv(), Err(TryRecvError::Disconnected)) {
                        return Err(StoreError::Custom("shard worker shutdown".into()));
                    }
                    if ready_to_flush {
                        // Once warming is done, overlap trie-node loading and insertion with
                        // execution, without mid-block RLP/Keccak re-hashing: every dirty node
                        // is hashed once at drain via 4/8-way SIMD Keccak.
                        let _permit = exec_gate.and_then(|g| g.acquire());
                        for (prefix, (root, slots)) in storage_buffer.drain() {
                            flush_storage_buffer(
                                &mut storage_tries,
                                &trie_ctx,
                                prefix,
                                root,
                                slots,
                            )?;
                            #[cfg(test)]
                            if let Some(counters) = test_counters {
                                counters
                                    .sharded_idle_flushes
                                    .fetch_add(1, Ordering::Release);
                            }
                        }
                        for prefix in dirty_local_accounts.drain() {
                            if let Some(local) = local_accounts.get_mut(&prefix) {
                                flush_local_storage_account(&trie_ctx, prefix, local)?;
                                #[cfg(test)]
                                if let Some(counters) = test_counters {
                                    counters.local_idle_flushes.fetch_add(1, Ordering::Release);
                                }
                            }
                        }
                    }
                    continue;
                }
            }
        } else if has_buffered_storage {
            select! {
                recv(rx) -> msg => match msg {
                    Ok(msg) => msg,
                    Err(_) => break,
                },
                recv(shutdown_rx) -> _ => {
                    return Err(StoreError::Custom("shard worker shutdown".into()));
                },
                default(Duration::from_millis(1)) => {
                    #[cfg(test)]
                    if let Some(counters) = test_counters {
                        counters.warming_wait_timeouts.fetch_add(1, Ordering::Release);
                    }
                    continue;
                }
            }
        } else {
            select! {
                recv(rx) -> msg => match msg {
                    Ok(msg) => msg,
                    Err(_) => break,
                },
                recv(shutdown_rx) -> _ => {
                    return Err(StoreError::Custom("shard worker shutdown".into()));
                }
            }
        };

        match msg {
            WorkerRequest::ProcessAccount {
                prefix,
                parent_state,
                info,
                storage: account_storage,
                removed,
                removed_storage,
                has_code,
            } => {
                let _permit = exec_gate.and_then(|g| g.acquire());
                let senders = worker_senders
                    .as_ref()
                    .expect("ProcessAccount after collection started");

                // Load parent account state once per account. Prefer the authoritative state
                // already cached in `CachingDatabase` / `FlatStateCache`, falling back to
                // `state_trie.get()` whenever absent. For storage-only updates, prefetch the
                // state-trie path now so its branch nodes warm during execution overlap.
                match accounts.entry(prefix) {
                    Entry::Occupied(_) => {}
                    Entry::Vacant(vacant_entry) => {
                        if info.is_none() && !account_storage.is_empty() {
                            let _ = state_trie
                                .prefetch_sorted(&[Nibbles::from_bytes(prefix.as_bytes())]);
                        }
                        let account_state = match parent_state {
                            Some(cached) => {
                                #[cfg(test)]
                                if let Some(counters) = test_counters {
                                    counters.cached_parent_hits.fetch_add(1, Ordering::Release);
                                }
                                #[cfg(debug_assertions)]
                                {
                                    let from_trie = match state_trie.get(prefix.as_bytes())? {
                                        Some(rlp) => AccountState::decode(&rlp)?,
                                        None => AccountState::default(),
                                    };
                                    debug_assert_eq!(
                                        cached, from_trie,
                                        "cached parent AccountState diverged from state_trie for {prefix:?}"
                                    );
                                }
                                cached
                            }
                            None => {
                                #[cfg(test)]
                                if let Some(counters) = test_counters {
                                    counters
                                        .state_trie_fallbacks
                                        .fetch_add(1, Ordering::Release);
                                }
                                match state_trie.get(prefix.as_bytes())? {
                                    Some(rlp) => AccountState::decode(&rlp)?,
                                    None => AccountState::default(),
                                }
                            }
                        };
                        vacant_entry.insert(account_state);
                    }
                }

                // Apply info immediately and insert into trie
                if let Some(info) = info {
                    let acct = accounts.get_mut(&prefix).expect("just loaded");
                    if acct.code_hash != info.code_hash
                        || (has_code && acct.code_hash != *EMPTY_KECCAK_HASH)
                    {
                        prior_code_hashes.entry(prefix).or_insert(acct.code_hash);
                    }
                    acct.nonce = info.nonce;
                    acct.balance = info.balance;
                    acct.code_hash = info.code_hash;
                    let path = prefix.as_bytes();
                    if *acct != AccountState::default() {
                        state_trie.insert(path.to_vec(), acct.encode_to_vec())?;
                    } else {
                        state_trie.remove(path)?;
                    }
                }

                if removed || removed_storage {
                    let acct = accounts.get_mut(&prefix).expect("just loaded");
                    if report_storage_roots && recorded_prior_roots.insert(prefix) {
                        prior_storage_roots.push((prefix, acct.storage_root));
                    }
                    acct.storage_root = *EMPTY_TRIE_HASH;
                    if let Entry::Occupied(mut e) = expected_shards.entry(prefix) {
                        // Already promoted to sharded: wipe locally and broadcast DeleteStorage.
                        storage_buffer.remove(&prefix);
                        if let Some(prev) = storage_tries.insert(prefix, Trie::new_temp()) {
                            defer_drop(prev);
                        }
                        for (i, tx) in senders.iter().enumerate() {
                            if i as u8 != index {
                                tx.send(WorkerRequest::DeleteStorage(prefix))
                                    .map_err(|e| StoreError::Custom(format!("send error: {e}")))?;
                            }
                        }
                        e.insert(0xFFFF);
                    } else {
                        // Keep wipe local unless subsequent writes promote this account.
                        dirty_local_accounts.remove(&prefix);
                        if let Some(prev) = local_accounts.insert(
                            prefix,
                            LocalStorageAccount {
                                storage_root: *EMPTY_TRIE_HASH,
                                wiped: true,
                                all_slots: Vec::new(),
                                applied_len: 0,
                                trie: Some(Trie::new_temp()),
                            },
                        ) && let Some(prev_trie) = prev.trie
                        {
                            defer_drop(prev_trie);
                        }
                    }
                    if removed {
                        continue;
                    }
                }

                if let Some(account_storage) = account_storage.as_map()
                    && !account_storage.is_empty()
                {
                    let storage_root = accounts
                        .get(&prefix)
                        .map(|a| a.storage_root)
                        .unwrap_or(*EMPTY_TRIE_HASH);

                    let mut hashed_slots: Vec<(H256, U256)> =
                        Vec::with_capacity(account_storage.len());
                    if account_storage.len() >= 4 {
                        // Use 4/8-way SIMD Keccak batching for multi-slot account updates.
                        let items: Vec<(H256, U256)> =
                            account_storage.iter().map(|(&k, &v)| (k, v)).collect();
                        let mut out_hashes = [[0u8; 32]; 8];
                        for chunk in items.chunks(8) {
                            let inputs: [&[u8]; 8] = std::array::from_fn(|j| {
                                chunk.get(j).map_or(&[][..], |(k, _)| k.as_bytes())
                            });
                            NativeCrypto.keccak256_batch(
                                &inputs[..chunk.len()],
                                &mut out_hashes[..chunk.len()],
                            );
                            for (j, &(_, value)) in chunk.iter().enumerate() {
                                hashed_slots.push((H256(out_hashes[j]), value));
                            }
                        }
                    } else {
                        for (&key, &value) in account_storage {
                            hashed_slots.push((keccak(key), value));
                        }
                    }

                    let already_sharded = expected_shards.contains_key(&prefix);
                    let existing_local_len =
                        local_accounts.get(&prefix).map_or(0, |l| l.all_slots.len());

                    if !already_sharded
                        && existing_local_len + hashed_slots.len()
                            < STREAM_LOCAL_STORAGE_SHARD_THRESHOLD
                    {
                        // Small storage update: keep local on this owning shard worker.
                        let local =
                            local_accounts
                                .entry(prefix)
                                .or_insert_with(|| LocalStorageAccount {
                                    storage_root,
                                    wiped: false,
                                    all_slots: Vec::with_capacity(hashed_slots.len()),
                                    applied_len: 0,
                                    trie: None,
                                });
                        local.all_slots.extend(hashed_slots);
                        dirty_local_accounts.insert(prefix);
                    } else {
                        // Already sharded OR crossing the threshold: route across 16 shards.
                        let promoted_slots = if !already_sharded {
                            pending_storage_accounts += 1;
                            dirty_local_accounts.remove(&prefix);
                            if let Some(local) = local_accounts.remove(&prefix) {
                                if let Some(prev_trie) = local.trie {
                                    defer_drop(prev_trie);
                                }
                                if local.wiped {
                                    storage_buffer.remove(&prefix);
                                    if let Some(prev) =
                                        storage_tries.insert(prefix, Trie::new_temp())
                                    {
                                        defer_drop(prev);
                                    }
                                    for (i, tx) in senders.iter().enumerate() {
                                        if i as u8 != index {
                                            tx.send(WorkerRequest::DeleteStorage(prefix)).map_err(
                                                |e| StoreError::Custom(format!("send error: {e}")),
                                            )?;
                                        }
                                    }
                                    expected_shards.insert(prefix, 0xFFFF);
                                }
                                Some((local.storage_root, local.all_slots))
                            } else {
                                None
                            }
                        } else {
                            None
                        };

                        let flush_cap = if warming_done.load(Ordering::Acquire) {
                            STREAM_STORAGE_FLUSH_BATCH
                        } else {
                            STREAM_STORAGE_WARMING_CAP
                        };
                        let mut route_slot = |slot_root: H256,
                                              hashed_key: H256,
                                              value: U256|
                         -> Result<(), StoreError> {
                            let bucket = hashed_key.as_fixed_bytes()[0] >> 4;
                            *expected_shards.entry(prefix).or_insert(0u16) |= 1 << bucket;
                            if bucket == index {
                                let buf = storage_buffer
                                    .entry(prefix)
                                    .or_insert_with(|| (slot_root, Vec::new()));
                                buf.1.push((hashed_key, value));
                                if buf.1.len() >= flush_cap {
                                    let (root, slots) = storage_buffer
                                        .remove(&prefix)
                                        .expect("buffer just inserted");
                                    flush_storage_buffer(
                                        &mut storage_tries,
                                        &trie_ctx,
                                        prefix,
                                        root,
                                        slots,
                                    )?;
                                    #[cfg(test)]
                                    if let Some(counters) = test_counters {
                                        counters
                                            .sharded_threshold_flushes
                                            .fetch_add(1, Ordering::Release);
                                    }
                                }
                            } else {
                                senders[bucket as usize]
                                    .send(WorkerRequest::MerklizeStorage {
                                        prefix,
                                        key: hashed_key,
                                        value,
                                        storage_root: slot_root,
                                    })
                                    .map_err(|e| StoreError::Custom(format!("send error: {e}")))?;
                            }
                            Ok(())
                        };

                        if let Some((local_root, prev_slots)) = promoted_slots {
                            for (k, v) in prev_slots {
                                route_slot(local_root, k, v)?;
                            }
                        }
                        for (k, v) in hashed_slots {
                            route_slot(storage_root, k, v)?;
                        }
                    }
                }
            }
            WorkerRequest::MerklizeStorage {
                prefix,
                key,
                value,
                storage_root,
            } => {
                // Buffer for a prefetched batch flush (see local-storage path).
                let flush_cap = if warming_done.load(Ordering::Acquire) {
                    STREAM_STORAGE_FLUSH_BATCH
                } else {
                    STREAM_STORAGE_WARMING_CAP
                };
                let buf = storage_buffer
                    .entry(prefix)
                    .or_insert_with(|| (storage_root, Vec::new()));
                buf.1.push((key, value));
                if buf.1.len() >= flush_cap {
                    let _permit = exec_gate.and_then(|g| g.acquire());
                    let (root, slots) = storage_buffer
                        .remove(&prefix)
                        .expect("buffer just inserted");
                    flush_storage_buffer(&mut storage_tries, &trie_ctx, prefix, root, slots)?;
                    #[cfg(test)]
                    if let Some(counters) = test_counters {
                        counters
                            .sharded_threshold_flushes
                            .fetch_add(1, Ordering::Release);
                    }
                }
            }
            WorkerRequest::DeleteStorage(prefix) => {
                // Reset wipes any buffered slots for this trie (see ProcessAccount).
                storage_buffer.remove(&prefix);
                if let Some(prev) = storage_tries.insert(prefix, Trie::new_temp()) {
                    defer_drop(prev);
                }
            }
            WorkerRequest::FinishRouting => {
                // Signal all workers that we're done routing MerklizeStorage.
                let senders = worker_senders
                    .as_ref()
                    .expect("FinishRouting after senders dropped");
                for i in 0..16u8 {
                    senders[i as usize]
                        .send(WorkerRequest::RoutingDone { from: index })
                        .map_err(|e| StoreError::Custom(format!("send error: {e}")))?;
                }
            }
            WorkerRequest::RoutingDone { from } => {
                routing_done_mask |= 1u16 << from;
                if routing_done_mask == 0xFFFF && !collecting_storages && !routing_complete {
                    // Routing is done: no more slots will arrive, so flush every
                    // remaining sharded buffer into its storage trie before draining for
                    // collection. Missing this would silently drop buffered slots.
                    for (prefix, (root, slots)) in storage_buffer.drain() {
                        flush_storage_buffer(&mut storage_tries, &trie_ctx, prefix, root, slots)?;
                        #[cfg(test)]
                        if let Some(counters) = test_counters {
                            counters
                                .sharded_threshold_flushes
                                .fetch_add(1, Ordering::Release);
                        }
                    }
                    collecting_storages = true;
                    routing_complete = true;
                    dirty_local_accounts.clear();
                    storage_to_collect = storage_tries.drain().collect();
                    local_to_collect = local_accounts.drain().collect();
                }
            }
            WorkerRequest::MerklizeAccounts { accounts: batch } => {
                // Info already applied in ProcessAccount — just record empty storage nodes
                for hashed_account in batch {
                    storage_nodes.push((hashed_account, vec![]));
                }
            }
            WorkerRequest::StorageShard {
                prefix,
                index: shard_index,
                mut subroot,
                nodes,
            } => {
                let state = storage_state.entry(prefix).or_default();
                match &mut state.storage_root {
                    Some(root) => {
                        root.choices[shard_index as usize] =
                            std::mem::take(&mut subroot.choices[shard_index as usize]);
                    }
                    rootptr => {
                        *rootptr = Some(subroot);
                    }
                }
                state.nodes.extend(nodes);

                let received = received_shards.entry(prefix).or_insert(0u16);
                *received |= 1 << shard_index;
                if *received == expected_shards.get(&prefix).copied().unwrap_or(0) {
                    // All shards received — resolve storage root
                    let mut state = storage_state.remove(&prefix).expect("shard without state");
                    let new_storage_root = if let Some(mut root) = state.storage_root {
                        // Only unreceived shards (which may hold a `branchify`-created child
                        // whose emitted bytes were filtered out by `collect_trie`) need
                        // `clear_hash()`. Received shards already emitted and memoized their
                        // subroots into `state.nodes`.
                        for (i, choice) in root.choices.iter_mut().enumerate() {
                            if (*received & (1u16 << i)) == 0 {
                                choice.clear_hash();
                            }
                        }
                        let collapsed = collapse_root_node(&trie_ctx, Some(prefix), *root)?;
                        if let Some(root) = collapsed {
                            let mut root = NodeRef::from(root);
                            let hash = root.commit_sequential(
                                Nibbles::default(),
                                &mut state.nodes,
                                &NativeCrypto,
                            );
                            defer_drop(root);
                            hash.finalize(&NativeCrypto)
                        } else {
                            state.nodes.push((Nibbles::default(), vec![RLP_NULL]));
                            *EMPTY_TRIE_HASH
                        }
                    } else {
                        *EMPTY_TRIE_HASH
                    };
                    storage_nodes.push((prefix, state.nodes));

                    // Update account's storage root and re-insert into state trie
                    let old_state = accounts.get_mut(&prefix).expect("loaded in ProcessAccount");
                    old_state.storage_root = new_storage_root;
                    if report_storage_roots {
                        storage_roots.push((prefix, new_storage_root));
                    }
                    let path = prefix.as_bytes();
                    if *old_state != AccountState::default() {
                        state_trie.insert(path.to_vec(), old_state.encode_to_vec())?;
                    } else {
                        state_trie.remove(path)?;
                    }

                    pending_storage_accounts -= 1;
                    if pending_storage_accounts == 0
                        && !collecting_storages
                        && routing_complete
                        && let Some(tx) = pending_collect_tx.take()
                    {
                        collect_and_send(
                            index,
                            &mut state_trie,
                            &mut storage_nodes,
                            &mut storage_roots,
                            &mut prior_storage_roots,
                            &mut prior_code_hashes,
                            tx,
                        )?;
                        break;
                    }
                }
            }
            WorkerRequest::CollectState { tx } => {
                if pending_storage_accounts == 0 && !collecting_storages && routing_complete {
                    collect_and_send(
                        index,
                        &mut state_trie,
                        &mut storage_nodes,
                        &mut storage_roots,
                        &mut prior_storage_roots,
                        &mut prior_code_hashes,
                        tx,
                    )?;
                    break;
                }
                // Defer until collection is done and all StorageShards resolved
                pending_collect_tx = Some(tx);
            }
        }
    }
    Ok(())
}

/// The [`VMType`] a given [`BlockchainType`] executes with.
pub fn vm_type_for(blockchain_type: &BlockchainType) -> Result<VMType, EvmError> {
    Ok(match blockchain_type {
        BlockchainType::L1 => VMType::L1,
        BlockchainType::L2(l2_config) => VMType::L2(
            *l2_config
                .fee_config
                .read()
                .map_err(|_| EvmError::Custom("Fee config lock was poisoned".to_string()))?,
        ),
    })
}

pub fn new_evm<D: VmDatabase + 'static>(
    blockchain_type: &BlockchainType,
    vm_db: D,
) -> Result<Evm, EvmError> {
    let mut evm = match blockchain_type {
        BlockchainType::L1 => Evm::new_for_l1(vm_db, ethrex_crypto::native_crypto_arc()),
        BlockchainType::L2(l2_config) => {
            let fee_config = *l2_config
                .fee_config
                .read()
                .map_err(|_| EvmError::Custom("Fee config lock was poisoned".to_string()))?;

            Evm::new_for_l2(vm_db, fee_config, ethrex_crypto::native_crypto_arc())?
        }
    };
    attach_stateless_validator(&mut evm);
    Ok(evm)
}

/// The code hashes in `accessed`, each once, in the order they were first read. The logger
/// records one entry per read, and a contract read for both its bytecode and its length is
/// recorded twice; a repeated hash would put the same (up to 24KB) bytecode in a witness more
/// than once. Seeded: a deployer can grind its code hash into a chosen bucket.
fn unique_code_hashes(accessed: &[H256]) -> Vec<H256> {
    let mut seen = SeededHashSet::with_capacity_and_hasher(accessed.len(), Default::default());
    accessed
        .iter()
        .copied()
        .filter(|hash| seen.insert(*hash))
        .collect()
}

/// Attach the stateless validator to an `Evm` so its `EXECUTE` precompile
/// can delegate to `verify_stateless_new_payload` when processing native-rollup
/// `advance()` calls.
///
/// Lives here (not in `Evm`'s constructor) because `StatelessExecutor` is
/// implemented by the blockchain crate and calls back into `Evm::new_for_l1`
/// when verifying — an auto-inject in the constructor would recurse. Other
/// callers that build `Evm::new_for_l1` without blockchain access (the
/// guest-program crate, the stateless verifier itself, witness generation,
/// the prover backend) also rely on the constructor staying validator-less.
fn attach_stateless_validator(evm: &mut Evm) {
    evm.stateless_validator = Some(Arc::new(stateless::StatelessExecutor {
        crypto: ethrex_crypto::native_crypto_arc(),
    }));
}

/// Performs post-execution checks
pub fn validate_state_root(
    block_header: &BlockHeader,
    new_state_root: H256,
) -> Result<(), ChainError> {
    // Compare state root
    if new_state_root == block_header.state_root {
        Ok(())
    } else {
        Err(ChainError::InvalidBlock(
            InvalidBlockError::StateRootMismatch,
        ))
    }
}

// Returns the hash of the head of the canonical chain (the latest valid hash).
pub fn latest_canonical_block_hash(storage: &Store) -> Result<H256, ChainError> {
    let latest_block_number = storage.get_latest_block_number()?;
    if let Some(latest_valid_header) = storage.get_block_header(latest_block_number)? {
        let latest_valid_hash = latest_valid_header.hash();
        return Ok(latest_valid_hash);
    }
    Err(ChainError::StoreError(StoreError::Custom(
        "Could not find latest valid hash".to_string(),
    )))
}

/// Searchs the header of the parent block header. If the parent header is missing,
/// Returns a ChainError::ParentNotFound. If the storage has an error it propagates it
pub fn find_parent_header(
    block_header: &BlockHeader,
    storage: &Store,
) -> Result<BlockHeader, ChainError> {
    match storage.get_block_header_by_hash(block_header.parent_hash)? {
        Some(parent_header) => Ok(parent_header),
        None => Err(ChainError::ParentNotFound),
    }
}

pub async fn is_canonical(
    store: &Store,
    block_number: BlockNumber,
    block_hash: BlockHash,
) -> Result<bool, StoreError> {
    match store.get_canonical_block_hash(block_number).await? {
        Some(hash) if hash == block_hash => Ok(true),
        _ => Ok(false),
    }
}

fn branchify(node: Node) -> Box<BranchNode> {
    match node {
        Node::Branch(branch_node) => branch_node,
        Node::Extension(extension_node) => {
            let index = extension_node.prefix.as_ref()[0];
            let noderef = if extension_node.prefix.len() == 1 {
                extension_node.child
            } else {
                let prefix = extension_node.prefix.offset(1);
                let node = ExtensionNode::new(prefix, extension_node.child);
                NodeRef::from(Arc::new(node.into()))
            };
            let mut choices = BranchNode::EMPTY_CHOICES;
            choices[index as usize] = noderef;
            Box::new(BranchNode::new(choices))
        }
        Node::Leaf(leaf_node) => {
            let index = leaf_node.partial.as_ref()[0];
            let node = LeafNode::new(leaf_node.partial.offset(1), leaf_node.value);
            let mut choices = BranchNode::EMPTY_CHOICES;
            choices[index as usize] = NodeRef::from(Arc::new(node.into()));
            Box::new(BranchNode::new(choices))
        }
    }
}

/// Maximum number of storage tries committed together per `handle_subtrie` iteration so
/// cross-trie depth-synchronized 4/8-way SIMD Keccak stays saturated while still interleaving
/// with incoming `StorageShard` messages.
const COLLECT_STORAGE_BATCH_SIZE: usize = 16;

type CollectedStorageTrie = (H256, Box<BranchNode>, Vec<TrieNode>);

/// Finalizes a batch of storage tries for shard `index`, pooling dirty nodes at equal depths
/// across all tries in the batch via [`NodeRef::commit_many_sequential`].
fn collect_tries_batch(
    index: u8,
    tries: Vec<(H256, Trie)>,
) -> Result<Vec<CollectedStorageTrie>, TrieError> {
    let mut prepared: Vec<(H256, Box<BranchNode>, Trie)> = Vec::with_capacity(tries.len());
    for (prefix, mut trie) in tries {
        let root_node = trie.root_node()?;
        // Detach `trie.root` BEFORE committing so `Arc::unwrap_or_clone` and `ensure_unique_dirty`
        // see strong_count == 1 and never copy dirty branch/extension nodes.
        trie.root = NodeRef::default();
        let root = branchify(
            root_node
                .map(Arc::unwrap_or_clone)
                .unwrap_or_else(|| Node::Branch(Box::default())),
        );
        prepared.push((prefix, root, trie));
    }
    let mut all_nodes: Vec<Vec<TrieNode>> = (0..prepared.len()).map(|_| Vec::new()).collect();
    {
        let shard_path = Nibbles::from_hex(vec![index]);
        let mut batch_refs: Vec<(Nibbles, &mut NodeRef)> = prepared
            .iter_mut()
            .map(|(_, root, _)| (shard_path.clone(), &mut root.choices[index as usize]))
            .collect();
        NodeRef::commit_many_sequential(&mut batch_refs, &mut all_nodes, &NativeCrypto);
    }
    let mut results = Vec::with_capacity(prepared.len());
    for ((prefix, root, mut trie), mut nodes) in prepared.into_iter().zip(all_nodes) {
        trie.drain_pending_removals_for_shard(index, &mut nodes);
        defer_drop(trie);
        results.push((prefix, root, nodes));
    }
    Ok(results)
}

fn collect_trie(index: u8, mut trie: Trie) -> Result<(Box<BranchNode>, Vec<TrieNode>), TrieError> {
    let root_node = trie.root_node()?;
    // Detach `trie.root` BEFORE committing so `Arc::unwrap_or_clone` and `ensure_unique_dirty`
    // see strong_count == 1 and never copy dirty branch/extension nodes.
    trie.root = NodeRef::default();
    let mut root = branchify(
        root_node
            .map(Arc::unwrap_or_clone)
            .unwrap_or_else(|| Node::Branch(Box::default())),
    );
    // Commit ONLY shard `index`'s child (skipping root BranchNode RLP+Keccak, the 15 other
    // shard siblings, redundant `hash_no_commit`, and `nodes.retain`), then keep any
    // `pending_removal` tombstones belonging to shard `index`.
    let mut nodes = Vec::new();
    root.choices[index as usize].commit_sequential(
        Nibbles::from_hex(vec![index]),
        &mut nodes,
        &NativeCrypto,
    );
    trie.drain_pending_removals_for_shard(index, &mut nodes);
    // Offload dropping the `Trie` (dirty set, DB wrapper) off `merkle_drain`.
    defer_drop(trie);
    Ok((root, nodes))
}

/// Serial reference computation of an account's storage root + node diff,
/// identical to the per-account Stage B path. Used as a fallback for the
/// degenerate sharding cases (see `compute_sharded_storage_root`) where the
/// branchify/collapse reassembly, while producing the correct root, would emit
/// a different (extra/stale, always unreachable) node set than the canonical
/// serial path.
fn serial_storage_root(
    trie_ctx: &TrieReadContext,
    hashed_address: H256,
    storage_root: H256,
    hashed_storage: &[(H256, U256)],
) -> Result<(H256, Vec<TrieNode>), StoreError> {
    let mut trie = trie_ctx.open_storage_trie(hashed_address, storage_root)?;

    // Both call sites (`compute_sharded_storage_root`'s `occupied <= 1` and
    // "storage emptied" fallbacks) pass an already key-sorted slice, so it is
    // safe to reuse that order directly for prefetch.
    if hashed_storage.len() >= STORAGE_PREFETCH_THRESHOLD {
        let paths: Vec<Nibbles> = hashed_storage
            .iter()
            .map(|(k, _)| Nibbles::from_bytes(k.as_bytes()))
            .collect();
        trie.prefetch_sorted(&paths)?;
    }

    for (hashed_key, value) in hashed_storage {
        if value.is_zero() {
            trie.remove(hashed_key.as_bytes())?;
        } else {
            trie.insert(hashed_key.as_bytes().to_vec(), value.encode_to_vec())?;
        }
    }
    Ok(trie.collect_changes_since_last_hash(&NativeCrypto))
}

/// Compute the storage root for a single account by sharding its slots across
/// 16 nibble-keyed workers. The returned `(H256, Vec<TrieNode>)` is
/// drop-in compatible with `trie.collect_changes_since_last_hash`.
///
/// `hashed_storage` order does not matter (sharding and trie inserts are
/// order-independent). All 16 shard threads spawn even for empty buckets: an
/// empty thread opens the trie, performs no insertions, and returns
/// `collect_trie(nibble, trie)` so the reassembled root has no holes.
///
/// Exposed (hidden) for the `ethrex-test` crate's equivalence tests; not part
/// of the stable public API.
///
/// Load-bearing invariant: this relies on a **path-keyed** node DB, where a node
/// is reachable only via its trie path. On inserts/updates and the degenerate
/// fallbacks below the persisted node set is bit-identical to the serial path,
/// but the parallel removal path may emit a few redundant nodes that are
/// unreachable by path and therefore harmless (never read back, never GC'd).
/// This is why the `occupied <= 1` fallback is sufficient and why we do *not*
/// also fall back on the broader "removal collapses the trie post-bucketization"
/// case. If the storage backend ever moves to a content-addressed / hash-keyed
/// node DB, or grows reachability-based GC, the parallel-removal path could leak
/// unreachable-but-persistent nodes and this assumption must be revisited.
#[doc(hidden)]
pub fn compute_sharded_storage_root(
    storage: &Store,
    parent_state_root: H256,
    hashed_address: H256,
    storage_root: H256,
    hashed_storage: &[(H256, U256)],
) -> Result<(H256, Vec<TrieNode>), StoreError> {
    let trie_ctx = storage.open_trie_read_context(parent_state_root)?;
    compute_sharded_storage_root_with_ctx(&trie_ctx, hashed_address, storage_root, hashed_storage)
}

fn compute_sharded_storage_root_with_ctx(
    trie_ctx: &TrieReadContext,
    hashed_address: H256,
    storage_root: H256,
    hashed_storage: &[(H256, U256)],
) -> Result<(H256, Vec<TrieNode>), StoreError> {
    // Sort by hashed key, matching the serial Stage B path (the per-account
    // worker). The storage root is content-addressed so order is irrelevant to
    // correctness, but inserting in key order walks the node arena sequentially
    // (cache locality) and keeps the persisted node set bit-identical to Stage B.
    // Applies to both the sharded path below and the serial fallbacks: bucketing
    // by first nibble preserves the sorted order within each bucket.
    // Stable sort: production inputs (a map) have unique keys, but a stable order
    // preserves last-write-wins for any duplicate keys, matching sequential apply.
    let mut sorted = hashed_storage.to_vec();
    sorted.sort_by_key(|a| a.0);
    let hashed_storage = sorted.as_slice();

    // Split slots into 16 buckets by the first nibble of the hashed key.
    let mut buckets: [Vec<(H256, U256)>; 16] = Default::default();
    for &(key, value) in hashed_storage {
        let nibble = (key.as_fixed_bytes()[0] >> 4) as usize;
        buckets[nibble].push((key, value));
    }

    // A slot landing in the wrong nibble bucket would silently corrupt the
    // reassembled root (consensus failure), so guard the invariant in debug.
    #[cfg(debug_assertions)]
    for (nibble, bucket) in buckets.iter().enumerate() {
        for (key, _) in bucket {
            debug_assert_eq!(
                (key.as_fixed_bytes()[0] >> 4) as usize,
                nibble,
                "storage slot in wrong shard bucket"
            );
        }
    }

    // Degenerate case: with <=1 occupied bucket there is no parallelism to gain,
    // and the branchify/collapse reassembly of a single subtree would emit an
    // extra (unreachable) node vs the canonical serial diff. Compute serially so
    // the persisted node set is bit-identical to the non-sharded path.
    let occupied = buckets.iter().filter(|b| !b.is_empty()).count();
    if occupied <= 1 {
        return serial_storage_root(trie_ctx, hashed_address, storage_root, hashed_storage);
    }

    let mut root = BranchNode::default();
    let mut nodes: Vec<TrieNode> = Vec::new();

    // All 16 shard threads spawn even for empty buckets (same rationale as
    // Stage C comment): each thread opens the storage trie and returns the
    // existing subtree at its nibble so root reassembly has no holes.
    std::thread::scope(|s| -> Result<(), StoreError> {
        let handles: Vec<_> = buckets
            .into_iter()
            .enumerate()
            .map(|(nibble, bucket)| {
                std::thread::Builder::new()
                    .name(format!("storage_shard_{nibble}"))
                    .spawn_scoped(
                        s,
                        move || -> Result<(Box<BranchNode>, Vec<TrieNode>), StoreError> {
                            let mut trie =
                                trie_ctx.open_storage_trie(hashed_address, storage_root)?;

                            // `bucket` is a nibble-filtered split of `hashed_storage`,
                            // which is sorted by the caller, so per-shard order is
                            // already ascending: reuse it directly for prefetch.
                            // Shard-scaled gate: each shard holds ~1/16 of the
                            // account's slots, so the whole-account 64 threshold
                            // would almost never fire here.
                            const SHARD_PREFETCH_THRESHOLD: usize = 4;
                            if bucket.len() >= SHARD_PREFETCH_THRESHOLD {
                                let paths: Vec<Nibbles> = bucket
                                    .iter()
                                    .map(|(k, _)| Nibbles::from_bytes(k.as_bytes()))
                                    .collect();
                                trie.prefetch_sorted(&paths)?;
                            }

                            for (hashed_key, value) in &bucket {
                                if value.is_zero() {
                                    trie.remove(hashed_key.as_bytes())?;
                                } else {
                                    trie.insert(
                                        hashed_key.as_bytes().to_vec(),
                                        value.encode_to_vec(),
                                    )?;
                                }
                            }
                            collect_trie(nibble as u8, trie)
                                .map_err(|e| StoreError::Custom(format!("{e}")))
                        },
                    )
                    .map_err(|e| StoreError::Custom(format!("spawn failed: {e}")))
            })
            .collect::<Result<Vec<_>, _>>()?;

        for (i, handle) in handles.into_iter().enumerate() {
            let (subroot, shard_nodes) = handle
                .join()
                .map_err(|_| StoreError::Custom("storage shard worker panicked".to_string()))??;
            nodes.extend(shard_nodes);
            root.choices[i] = subroot.choices[i].clone();
        }
        Ok(())
    })?;

    // Finalize: collapse single-child branch, commit, return root hash.
    // prefix = Some(hashed_address) because this is a storage trie.
    let Some(root_node) = collapse_root_node(trie_ctx, Some(hashed_address), root)? else {
        // The update emptied the storage trie. The sharded tombstone set differs
        // from the canonical serial diff (deletions of now-unreachable nodes), so
        // recompute serially for a bit-identical result. Rare (full storage clear).
        return serial_storage_root(trie_ctx, hashed_address, storage_root, hashed_storage);
    };

    let mut root_ref = NodeRef::from(root_node);
    let root_hash = root_ref.commit(Nibbles::default(), &mut nodes, &NativeCrypto);
    defer_drop(root_ref);

    Ok((root_hash.finalize(&NativeCrypto), nodes))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::payload::{BuildPayloadArgs, create_payload};
    use bytes::Bytes;
    use ethrex_common::{
        H160, H256,
        types::{DEFAULT_BUILDER_GAS_CEIL, ELASTICITY_MULTIPLIER, Genesis},
    };
    use ethrex_storage::EngineType;
    use std::path::Path;

    #[test]
    fn unique_code_hashes_keeps_the_first_read_of_each_hash() {
        let [a, b, c] = [1, 2, 3].map(H256::from_low_u64_be);
        assert_eq!(unique_code_hashes(&[b, a, b, c, a, b]), vec![b, a, c]);
        assert!(unique_code_hashes(&[]).is_empty());
    }

    async fn build_test_blockchain_with_one_block() -> (Blockchain, Vec<Block>) {
        let genesis_path = Path::new(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../fixtures/genesis/execution-api.json"
        ));
        let genesis = Genesis::try_from(genesis_path).expect("Failed to load genesis");
        let mut store =
            Store::new("store.db", EngineType::InMemory).expect("Failed to build store");
        store
            .add_initial_state(genesis)
            .await
            .expect("Failed to add genesis");
        let blockchain = Blockchain::default_with_store(store.clone());
        let genesis_header = store.get_block_header(0).unwrap().unwrap();
        let args = BuildPayloadArgs {
            parent: genesis_header.hash(),
            timestamp: genesis_header.timestamp + 12,
            fee_recipient: H160::zero(),
            random: H256::zero(),
            withdrawals: Some(Vec::new()),
            beacon_root: Some(H256::zero()),
            slot_number: None,
            version: 1,
            elasticity_multiplier: ELASTICITY_MULTIPLIER,
            gas_ceil: DEFAULT_BUILDER_GAS_CEIL,
        };
        let block_template = create_payload(&args, &store, Bytes::new()).unwrap();
        let result = blockchain.build_payload(block_template).unwrap();
        (blockchain, vec![result.payload])
    }

    #[tokio::test]
    async fn imported_block_witness_supports_stateless_validation() {
        let (blockchain, blocks) = build_test_blockchain_with_one_block().await;
        let witness = blockchain
            .add_block_pipeline_with_witness(blocks[0].clone(), None)
            .expect("import block with witness");

        ethrex_guest_program::l1::validate_blocks_statelessly(
            &blocks,
            witness,
            Arc::new(NativeCrypto),
        )
        .expect("imported block witness must support stateless validation");
    }

    #[tokio::test]
    async fn generate_witness_and_bal_returns_none_at_prague() {
        let (blockchain, blocks) = build_test_blockchain_with_one_block().await;

        let (_witness, bals) = blockchain
            .generate_witness_and_bal_for_blocks_with_fee_configs(&blocks, None)
            .await
            .expect("witness+bal generation");

        // One BAL slot per input block, aligned by index.
        assert_eq!(bals.len(), blocks.len());
        // Pre-Amsterdam: no BAL is produced.
        assert!(bals.iter().all(|b| b.is_none()));
    }

    /// Asserts that every account and visible slot the flat state cache holds equals what the
    /// store holds at the state root of `header`, the block the cache is at, and returns the
    /// cached accounts.
    fn assert_flat_state_matches_store(
        blockchain: &Blockchain,
        store: &Store,
        header: &BlockHeader,
    ) -> SeededHashMap<Address, AccountState> {
        let flat = blockchain.flat_state_cache();
        flat.settle();
        let mut accounts = SeededHashMap::default();
        let mut slots = Vec::new();
        let tip = flat.for_each_entry(
            |address, state| {
                accounts.insert(address, state);
            },
            |address, key, value| slots.push((address, key, value)),
        );
        assert_eq!(tip, Some(header.hash()), "the cache is at the block");
        for (address, state) in &accounts {
            let stored = store
                .get_account_state_by_root(header.state_root, *address)
                .unwrap()
                .unwrap_or_default();
            assert_eq!(*state, stored, "cached account {address:?}");
        }
        for (address, key, value) in slots {
            let stored = store
                .get_storage_at_root(header.state_root, address, key)
                .unwrap()
                .unwrap_or_default();
            assert_eq!(value, stored, "cached slot {key:?} of {address:?}");
        }
        accounts
    }

    /// After each block, every account and slot the flat state cache holds equals what the
    /// store holds at the block's state root: nonce, balance, code and storage root alike.
    /// The system contracts whose storage every block writes are among them, with the
    /// storage roots merkleization wrote into their leaves. Each block after the first
    /// executes on the cache its parent left.
    #[tokio::test]
    async fn flat_state_cache_matches_the_stored_post_state_across_blocks() {
        use ethrex_vm::system_contracts::{BEACON_ROOTS_ADDRESS, HISTORY_STORAGE_ADDRESS};
        let genesis_path = Path::new(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../fixtures/genesis/execution-api.json"
        ));
        let genesis = Genesis::try_from(genesis_path).expect("Failed to load genesis");
        let mut store =
            Store::new("store.db", EngineType::InMemory).expect("Failed to build store");
        store
            .add_initial_state(genesis)
            .await
            .expect("Failed to add genesis");
        let blockchain = Blockchain::default_with_store(store.clone()).with_flat_state_cache(
            FlatStateCacheBudget {
                slot_bytes: 8 << 20,
                account_bytes: 8 << 20,
            },
        );
        let mut parent = store.get_block_header(0).unwrap().unwrap();
        for round in 1..=3u8 {
            let args = BuildPayloadArgs {
                parent: parent.hash(),
                timestamp: parent.timestamp + 12,
                fee_recipient: H160::zero(),
                random: H256::zero(),
                withdrawals: Some(Vec::new()),
                beacon_root: Some(H256::repeat_byte(round)),
                slot_number: None,
                version: 1,
                elasticity_multiplier: ELASTICITY_MULTIPLIER,
                gas_ceil: DEFAULT_BUILDER_GAS_CEIL,
            };
            let template = create_payload(&args, &store, Bytes::new()).unwrap();
            let block = blockchain.build_payload(template).unwrap().payload;
            blockchain
                .add_block_pipeline(block.clone(), None)
                .expect("the block imports");

            let accounts = assert_flat_state_matches_store(&blockchain, &store, &block.header);
            for contract in [
                BEACON_ROOTS_ADDRESS.address,
                HISTORY_STORAGE_ADDRESS.address,
            ] {
                let state = accounts
                    .get(&contract)
                    .expect("a contract the block wrote stays cached");
                assert_ne!(state.storage_root, *EMPTY_TRIE_HASH);
            }
            parent = block.header;
        }
    }

    /// An access list the block was never checked against, handed to an importer that
    /// executes sequentially (parallel execution off, or a witness being collected), changes
    /// nothing in the flat state cache: the cache applies what execution streamed to the
    /// merkleizer, which the state root check covers.
    #[tokio::test]
    async fn an_unchecked_access_list_never_reaches_the_flat_state_cache() {
        use ethrex_common::types::block_access_list::{
            AccountChanges, BalanceChange, SlotChange, StorageChange,
        };
        use ethrex_vm::backends::FlatStateLayer;
        use ethrex_vm::system_contracts::{BEACON_ROOTS_ADDRESS, HISTORY_STORAGE_ADDRESS};
        let genesis_path = Path::new(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../fixtures/genesis/execution-api.json"
        ));
        let genesis = Genesis::try_from(genesis_path).expect("Failed to load genesis");
        let mut store =
            Store::new("store.db", EngineType::InMemory).expect("Failed to build store");
        store
            .add_initial_state(genesis)
            .await
            .expect("Failed to add genesis");
        let mut blockchain = Blockchain::default_with_store(store.clone()).with_flat_state_cache(
            FlatStateCacheBudget {
                slot_bytes: 8 << 20,
                account_bytes: 8 << 20,
            },
        );
        blockchain.options.bal_parallel_exec_enabled = false;
        let genesis_header = store.get_block_header(0).unwrap().unwrap();
        // A plain block first, so the system contracts every block writes are cached.
        let first = build_child(&blockchain, &store, &genesis_header, 1);
        blockchain
            .add_block_pipeline(first.clone(), None)
            .expect("the block imports");
        let cached = assert_flat_state_matches_store(&blockchain, &store, &first.header);
        assert!(cached.contains_key(&HISTORY_STORAGE_ADDRESS.address));

        let tampered = Arc::new(BlockAccessList::from_accounts(vec![
            AccountChanges::new(HISTORY_STORAGE_ADDRESS.address)
                .with_balance_changes(vec![BalanceChange::new(1, U256::from(12_345))]),
            AccountChanges::new(BEACON_ROOTS_ADDRESS.address).with_storage_changes(vec![
                SlotChange::with_changes(
                    U256::from(0x1234_5678u64),
                    vec![StorageChange::new(1, U256::from(0xdead))],
                ),
            ]),
        ]));
        let tampered_slot = H256::from_low_u64_be(0x1234_5678);

        let second = build_child(&blockchain, &store, &first.header, 2);
        blockchain
            .add_block_pipeline(second.clone(), Some(Arc::clone(&tampered)))
            .expect("the block imports");
        assert_flat_state_matches_store(&blockchain, &store, &second.header);
        let at_second = blockchain
            .flat_state_cache()
            .view_at(second.hash(), Fork::Prague)
            .expect("the cache is at the block");
        assert_ne!(
            at_second.storage(BEACON_ROOTS_ADDRESS.address, tampered_slot),
            Some(U256::from(0xdead))
        );

        let third = build_child(&blockchain, &store, &second.header, 3);
        blockchain
            .add_block_pipeline_with_witness(third.clone(), Some(tampered.clone()))
            .expect("the block imports with a witness");
        assert_flat_state_matches_store(&blockchain, &store, &third.header);

        // Even with both parallel BAL flags enabled, a pre-Amsterdam block runs sequentially,
        // receives a streaming merkleizer channel, and must not persist an unchecked supplied BAL.
        blockchain.options.bal_parallel_exec_enabled = true;
        blockchain.options.bal_parallel_trie_enabled = true;
        let fourth = build_child(&blockchain, &store, &third.header, 4);
        blockchain
            .add_block_pipeline(fourth.clone(), Some(tampered))
            .expect("pre-Amsterdam block with supplied BAL runs sequentially");
        assert_flat_state_matches_store(&blockchain, &store, &fourth.header);
        assert!(
            store
                .get_block_access_list(fourth.hash())
                .unwrap()
                .is_none(),
            "pre-Amsterdam block must not persist an unchecked supplied BAL"
        );
    }

    /// Clearing an account's bytecode (e.g. an EIP-7702 delegation clear) produces identical
    /// `state_trie_hash` and `code_updates` (omitting empty code) across sequential streaming,
    /// BAL-derived streaming (`--no-bal-parallel-trie`), and optimistic BAL synthesis.
    #[cfg(feature = "rayon")]
    #[tokio::test]
    async fn delegation_clear_code_updates_match_across_all_three_merkle_paths() {
        use ethrex_common::types::block_access_list::{AccountChanges, CodeChange};
        use ethrex_vm::system_contracts::BEACON_ROOTS_ADDRESS;

        let genesis_path = Path::new(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../fixtures/genesis/execution-api.json"
        ));
        let genesis = Genesis::try_from(genesis_path).expect("Failed to load genesis");
        let mut store =
            Store::new("store.db", EngineType::InMemory).expect("Failed to build store");
        store
            .add_initial_state(genesis)
            .await
            .expect("Failed to add genesis");
        let blockchain = Blockchain::default_with_store(store.clone());
        let genesis_header = store.get_block_header(0).unwrap().unwrap();
        let contract = BEACON_ROOTS_ADDRESS.address;
        let initial = store
            .get_account_state_by_root(genesis_header.state_root, contract)
            .unwrap()
            .unwrap();
        assert_ne!(initial.code_hash, *EMPTY_KECCAK_HASH);

        let clear_bal = BlockAccessList::from_accounts(vec![
            AccountChanges::new(contract).with_code_changes(vec![CodeChange::new(1, Bytes::new())]),
        ]);

        // 1. Sequential execution emits `Some(Code::default())` with `EMPTY_KECCAK_HASH`.
        let mut seq_update = AccountUpdate::new(contract);
        seq_update.info = Some(AccountInfo {
            code_hash: *EMPTY_KECCAK_HASH,
            balance: initial.balance,
            nonce: initial.nonce,
        });
        seq_update.code = Some(Code::default());
        let (tx1, rx1) = channel();
        let q1 = AtomicUsize::new(1);
        tx1.send(vec![seq_update]).unwrap();
        drop(tx1);
        let mut max_q1 = 0;
        let done = AtomicBool::new(true);
        let vm_for_cache = blockchain
            .new_evm(StoreVmDatabase::new(store.clone(), genesis_header.clone()).unwrap())
            .unwrap();
        let test_cache = CachingDatabase::new(vm_for_cache.db.store.clone(), false);
        let test_commit_gen = store.trie_commit_generation();
        let (seq_list, _, _, _, _) = blockchain
            .handle_merkleization(
                rx1,
                &genesis_header,
                &q1,
                &mut max_q1,
                false,
                &done,
                true,
                &test_cache,
                test_commit_gen,
            )
            .unwrap();

        // 2. `--no-bal-parallel-trie` derives updates via `code_from_bal` (which returns `None`
        // for empty bytecode) and streams them to `handle_merkleization`.
        let mut bal_stream_update = AccountUpdate::new(contract);
        bal_stream_update.info = Some(AccountInfo {
            code_hash: *EMPTY_KECCAK_HASH,
            balance: initial.balance,
            nonce: initial.nonce,
        });
        bal_stream_update.code = None;
        let (tx2, rx2) = channel();
        let q2 = AtomicUsize::new(1);
        tx2.send(vec![bal_stream_update]).unwrap();
        drop(tx2);
        let mut max_q2 = 0;
        let (bal_stream_list, _, _, _, _) = blockchain
            .handle_merkleization(
                rx2,
                &genesis_header,
                &q2,
                &mut max_q2,
                false,
                &done,
                false,
                &test_cache,
                test_commit_gen,
            )
            .unwrap();

        // 3. Optimistic BAL synthesis path.
        let synthesized = synthesize_bal_updates(&clear_bal);
        let (opt_list, _) = blockchain
            .handle_merkleization_bal_from_updates(
                synthesized,
                &genesis_header,
                true,
                &test_cache,
                test_commit_gen,
            )
            .unwrap();

        assert_eq!(seq_list.state_trie_hash, bal_stream_list.state_trie_hash);
        assert_eq!(seq_list.state_trie_hash, opt_list.state_trie_hash);
        assert!(seq_list.code_updates.is_empty());
        assert!(bal_stream_list.code_updates.is_empty());
        assert!(opt_list.code_updates.is_empty());

        // Multi-tx set-then-clear delegation on an EOA: tx 1 sets a 23-byte EIP-7702 delegation
        // and tx 2 clears it back to empty code. All three paths must emit empty `code_updates`
        // and matching state roots.
        let authority = Address::repeat_byte(0xab);
        let mut delegation_bytes = vec![0xef, 0x01, 0x00];
        delegation_bytes.extend_from_slice(contract.as_bytes());
        let delegation_code =
            Code::from_bytecode(Bytes::from(delegation_bytes.clone()), &NativeCrypto);
        let set_then_clear_bal =
            BlockAccessList::from_accounts(vec![AccountChanges::new(authority).with_code_changes(
                vec![
                    CodeChange::new(1, Bytes::from(delegation_bytes)),
                    CodeChange::new(2, Bytes::new()),
                ],
            )]);

        let mut tx1_set = AccountUpdate::new(authority);
        tx1_set.info = Some(AccountInfo {
            code_hash: delegation_code.hash,
            balance: U256::zero(),
            nonce: 1,
        });
        tx1_set.code = Some(delegation_code);
        let mut tx2_clear = AccountUpdate::new(authority);
        tx2_clear.info = Some(AccountInfo {
            code_hash: *EMPTY_KECCAK_HASH,
            balance: U256::zero(),
            nonce: 1,
        });
        tx2_clear.code = Some(Code::default());

        let (tx3, rx3) = channel();
        let q3 = AtomicUsize::new(2);
        tx3.send(vec![tx1_set]).unwrap();
        tx3.send(vec![tx2_clear]).unwrap();
        drop(tx3);
        let mut max_q3 = 0;
        let (seq_set_clear, _, _, _, _) = blockchain
            .handle_merkleization(
                rx3,
                &genesis_header,
                &q3,
                &mut max_q3,
                false,
                &done,
                true,
                &test_cache,
                test_commit_gen,
            )
            .unwrap();

        let mut bal_set_clear = AccountUpdate::new(authority);
        bal_set_clear.info = Some(AccountInfo {
            code_hash: *EMPTY_KECCAK_HASH,
            balance: U256::zero(),
            nonce: 1,
        });
        bal_set_clear.code = None;
        let (tx4, rx4) = channel();
        let q4 = AtomicUsize::new(1);
        tx4.send(vec![bal_set_clear]).unwrap();
        drop(tx4);
        let mut max_q4 = 0;
        let (bal_stream_set_clear, _, _, _, _) = blockchain
            .handle_merkleization(
                rx4,
                &genesis_header,
                &q4,
                &mut max_q4,
                false,
                &done,
                false,
                &test_cache,
                test_commit_gen,
            )
            .unwrap();

        let mut synth_set_clear = synthesize_bal_updates(&set_then_clear_bal);
        synth_set_clear.get_mut(&authority).unwrap().nonce = Some(1);
        let (opt_set_clear, _) = blockchain
            .handle_merkleization_bal_from_updates(
                synth_set_clear,
                &genesis_header,
                true,
                &test_cache,
                test_commit_gen,
            )
            .unwrap();

        assert_eq!(
            seq_set_clear.state_trie_hash,
            bal_stream_set_clear.state_trie_hash
        );
        assert_eq!(seq_set_clear.state_trie_hash, opt_set_clear.state_trie_hash);
        assert!(seq_set_clear.code_updates.is_empty());
        assert!(bal_stream_set_clear.code_updates.is_empty());
        assert!(opt_set_clear.code_updates.is_empty());

        // Multi-tx A -> B -> A code round-trip on an account that already starts with code A
        // in the parent state: whether sequential flushes once or between the two transactions,
        // or BAL streaming / optimistic BAL runs, all paths emit identical state roots and
        // empty `code_updates`.
        let code_a = store
            .get_account_code(initial.code_hash)
            .unwrap()
            .expect("genesis contract code exists");
        let code_b = Code::from_bytecode(Bytes::from(vec![0x60, 0x01, 0x00]), &NativeCrypto);
        let round_trip_bal =
            BlockAccessList::from_accounts(vec![AccountChanges::new(contract).with_code_changes(
                vec![
                    CodeChange::new(1, Bytes::copy_from_slice(code_b.code())),
                    CodeChange::new(2, Bytes::copy_from_slice(code_a.code())),
                ],
            )]);

        let mut rt_tx1 = AccountUpdate::new(contract);
        rt_tx1.info = Some(AccountInfo {
            code_hash: code_b.hash,
            balance: initial.balance,
            nonce: initial.nonce,
        });
        rt_tx1.code = Some(code_b);
        let mut rt_tx2 = AccountUpdate::new(contract);
        rt_tx2.info = Some(AccountInfo {
            code_hash: code_a.hash,
            balance: initial.balance,
            nonce: initial.nonce,
        });
        rt_tx2.code = Some(code_a);

        // Sequential with a flush between tx 1 and tx 2.
        let (tx5, rx5) = channel();
        let q5 = AtomicUsize::new(2);
        tx5.send(vec![rt_tx1]).unwrap();
        tx5.send(vec![rt_tx2]).unwrap();
        drop(tx5);
        let mut max_q5 = 0;
        let (seq_two_flush_rt, _, _, _, _) = blockchain
            .handle_merkleization(
                rx5,
                &genesis_header,
                &q5,
                &mut max_q5,
                false,
                &done,
                true,
                &test_cache,
                test_commit_gen,
            )
            .unwrap();

        // Sequential with a single flush (net no-op on code).
        let (tx6, rx6) = channel();
        let q6 = AtomicUsize::new(0);
        drop(tx6);
        let mut max_q6 = 0;
        let (seq_one_flush_rt, _, _, _, _) = blockchain
            .handle_merkleization(
                rx6,
                &genesis_header,
                &q6,
                &mut max_q6,
                false,
                &done,
                true,
                &test_cache,
                test_commit_gen,
            )
            .unwrap();

        // Optimistic BAL path.
        let synth_rt = synthesize_bal_updates(&round_trip_bal);
        let (opt_rt, _) = blockchain
            .handle_merkleization_bal_from_updates(
                synth_rt,
                &genesis_header,
                true,
                &test_cache,
                test_commit_gen,
            )
            .unwrap();

        assert_eq!(
            seq_two_flush_rt.state_trie_hash,
            seq_one_flush_rt.state_trie_hash
        );
        assert_eq!(seq_two_flush_rt.state_trie_hash, opt_rt.state_trie_hash);
        assert!(seq_two_flush_rt.code_updates.is_empty());
        assert!(seq_one_flush_rt.code_updates.is_empty());
        assert!(opt_rt.code_updates.is_empty());
    }

    /// Enabling `CachingDatabase::set_record_block_writes(true)` before calling the public
    /// `Evm::execute_block_pipeline` still records every streamed state transition.
    #[tokio::test]
    async fn public_pipeline_executor_still_honors_opt_in_record_block_writes() {
        let genesis_path = Path::new(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../fixtures/genesis/execution-api.json"
        ));
        let genesis = Genesis::try_from(genesis_path).expect("Failed to load genesis");
        let mut store =
            Store::new("store.db", EngineType::InMemory).expect("Failed to build store");
        store
            .add_initial_state(genesis)
            .await
            .expect("Failed to add genesis");
        let blockchain = Blockchain::default_with_store(store.clone());
        let genesis_header = store.get_block_header(0).unwrap().unwrap();
        let block = build_child(&blockchain, &store, &genesis_header, 1);

        let vm_db = StoreVmDatabase::new(store.clone(), genesis_header.clone()).unwrap();
        let inner: Arc<dyn ethrex_vm::backends::LevmDatabase> =
            Arc::new(Box::new(vm_db) as DynVmDatabase);
        let cache = Arc::new(CachingDatabase::new(inner, false));
        cache.set_record_block_writes(true);

        let mut vm = blockchain
            .new_evm(StoreVmDatabase::new(store, genesis_header).unwrap())
            .unwrap();
        vm.db.store = cache.clone();
        let (tx, rx) = channel();
        let queue_len = AtomicUsize::new(0);
        vm.execute_block_pipeline(&block, Some(tx), &queue_len, None, false, None)
            .expect("pipeline execution succeeds");
        let streamed: Vec<Address> = rx
            .into_iter()
            .flatten()
            .map(|update| update.address)
            .collect();
        let recorded: Vec<Address> = cache
            .take_block_writes()
            .into_iter()
            .map(|update| update.address)
            .collect();
        assert!(!streamed.is_empty());
        assert_eq!(recorded, streamed);
    }

    /// The streaming merkleizer reports the exact parent storage root of every removed or
    /// storage-cleared account from the parent state trie itself, independent of whether the
    /// flat state cache evicted that account during execution.
    #[tokio::test]
    async fn streaming_merkleizer_reports_prior_storage_roots_for_removed_accounts() {
        use std::str::FromStr;
        let genesis_path = Path::new(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../fixtures/genesis/execution-api.json"
        ));
        let genesis = Genesis::try_from(genesis_path).expect("Failed to load genesis");
        let mut store =
            Store::new("store.db", EngineType::InMemory).expect("Failed to build store");
        store
            .add_initial_state(genesis)
            .await
            .expect("Failed to add genesis");
        let blockchain = Blockchain::default_with_store(store.clone());
        let genesis_header = store.get_block_header(0).unwrap().unwrap();
        let contract = Address::from_str("0x8bebc8ba651aee624937e7d897853ac30c95a067").unwrap();
        let contract_root = store
            .get_account_state_by_root(genesis_header.state_root, contract)
            .unwrap()
            .unwrap()
            .storage_root;
        assert_ne!(contract_root, *EMPTY_TRIE_HASH);
        let empty_acct = Address::repeat_byte(0x77);

        let mut remove_empty = AccountUpdate::new(empty_acct);
        remove_empty.removed = true;
        let mut clear_contract = AccountUpdate::new(contract);
        clear_contract.removed_storage = true;
        let mut second_clear = AccountUpdate::new(contract);
        second_clear.removed_storage = true;

        let (tx, rx) = channel();
        let queue_length = AtomicUsize::new(2);
        tx.send(vec![remove_empty, clear_contract]).unwrap();
        // A second clear in the same block must not overwrite the original parent root.
        tx.send(vec![second_clear]).unwrap();
        drop(tx);

        let mut max_queue = 0;
        let warming_done = AtomicBool::new(true);
        let vm_for_cache = blockchain
            .new_evm(StoreVmDatabase::new(store.clone(), genesis_header.clone()).unwrap())
            .unwrap();
        let test_cache = CachingDatabase::new(vm_for_cache.db.store.clone(), false);
        let test_commit_gen = store.trie_commit_generation();
        let (_, _, _, mut prior_roots, batches) = blockchain
            .handle_merkleization(
                rx,
                &genesis_header,
                &queue_length,
                &mut max_queue,
                false,
                &warming_done,
                true,
                &test_cache,
                test_commit_gen,
            )
            .expect("streaming merkleization succeeds");
        assert_eq!(batches.len(), 2);
        prior_roots.sort_by_key(|(addr, _)| *addr);
        let mut expected = vec![(empty_acct, *EMPTY_TRIE_HASH), (contract, contract_root)];
        expected.sort_by_key(|(addr, _)| *addr);
        assert_eq!(prior_roots, expected);
    }

    /// With the parallel trie off, the merkleizer reads the updates parallel execution derives
    /// from the access list, removals included, and the flat state cache applies those same
    /// updates instead of replaying the access list, which tells nothing of a removal. What
    /// the cache holds matches the store after every block.
    #[cfg(feature = "rayon")]
    #[tokio::test]
    async fn without_the_parallel_trie_the_flat_state_cache_applies_the_streamed_updates() {
        let genesis_path = Path::new(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../fixtures/genesis/l1-bal.json"
        ));
        let genesis = Genesis::try_from(genesis_path).expect("Failed to load genesis");
        let mut store =
            Store::new("store.db", EngineType::InMemory).expect("Failed to build store");
        store
            .add_initial_state(genesis)
            .await
            .expect("Failed to add genesis");
        let mut blockchain = Blockchain::default_with_store(store.clone()).with_flat_state_cache(
            FlatStateCacheBudget {
                slot_bytes: 8 << 20,
                account_bytes: 8 << 20,
            },
        );
        blockchain.options.bal_parallel_exec_enabled = true;
        blockchain.options.bal_parallel_trie_enabled = false;
        let mut parent = store.get_block_header(0).unwrap().unwrap();
        for round in 1..=3u8 {
            let args = BuildPayloadArgs {
                parent: parent.hash(),
                timestamp: parent.timestamp + 12,
                fee_recipient: H160::zero(),
                random: H256::zero(),
                withdrawals: Some(Vec::new()),
                beacon_root: Some(H256::repeat_byte(round)),
                slot_number: Some(u64::from(round)),
                version: 1,
                elasticity_multiplier: ELASTICITY_MULTIPLIER,
                gas_ceil: DEFAULT_BUILDER_GAS_CEIL,
            };
            let template = create_payload(&args, &store, Bytes::new()).unwrap();
            let built = blockchain.build_payload(template).unwrap();
            let block = built.payload;
            let bal = built
                .block_access_list
                .expect("an Amsterdam block has an access list");
            blockchain
                .add_block_pipeline_bal(block.clone(), Some(Arc::new(bal)))
                .expect("the block imports");

            let flat = blockchain.flat_state_cache();
            flat.settle();
            let applied = flat
                .applied_changes(block.hash())
                .expect("the block moved the cache");
            match &applied.changes {
                InternalStateChanges::Updates(updates) => assert!(
                    !updates.is_empty(),
                    "the system contracts every block writes are among the updates"
                ),
                InternalStateChanges::BatchedUpdates(batches) => assert!(
                    batches.iter().any(|batch| !batch.is_empty()),
                    "the system contracts every block writes are among the streamed batches"
                ),
                InternalStateChanges::AccessList(_) => {
                    panic!("the cache replayed the access list, not what the merkleizer read")
                }
            }
            assert_flat_state_matches_store(&blockchain, &store, &block.header);
            parent = block.header;
        }
    }

    /// Builds a block on `parent`, told apart from its siblings by `beacon_root`.
    fn build_child(
        blockchain: &Blockchain,
        store: &Store,
        parent: &BlockHeader,
        beacon_root: u8,
    ) -> Block {
        let args = BuildPayloadArgs {
            parent: parent.hash(),
            timestamp: parent.timestamp + 12,
            fee_recipient: H160::zero(),
            random: H256::zero(),
            withdrawals: Some(Vec::new()),
            beacon_root: Some(H256::repeat_byte(beacon_root)),
            slot_number: None,
            version: 1,
            elasticity_multiplier: ELASTICITY_MULTIPLIER,
            gas_ceil: DEFAULT_BUILDER_GAS_CEIL,
        };
        let template = create_payload(&args, store, Bytes::new()).unwrap();
        blockchain.build_payload(template).unwrap().payload
    }

    /// A block forked off the cache's parent state runs through an overlay and leaves the
    /// cache on its branch; its child moves the cache to the fork in place; a child of the
    /// first branch moves it back. The cache matches the store at every step.
    #[tokio::test]
    async fn flat_state_cache_follows_a_fork_and_back() {
        let genesis_path = Path::new(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../fixtures/genesis/execution-api.json"
        ));
        let genesis = Genesis::try_from(genesis_path).expect("Failed to load genesis");
        let mut store =
            Store::new("store.db", EngineType::InMemory).expect("Failed to build store");
        store
            .add_initial_state(genesis)
            .await
            .expect("Failed to add genesis");
        let blockchain = Blockchain::default_with_store(store.clone()).with_flat_state_cache(
            FlatStateCacheBudget {
                slot_bytes: 8 << 20,
                account_bytes: 8 << 20,
            },
        );
        let genesis_header = store.get_block_header(0).unwrap().unwrap();
        let a1 = build_child(&blockchain, &store, &genesis_header, 1);
        blockchain.add_block_pipeline(a1.clone(), None).unwrap();
        let a2 = build_child(&blockchain, &store, &a1.header, 2);
        blockchain.add_block_pipeline(a2.clone(), None).unwrap();
        assert_flat_state_matches_store(&blockchain, &store, &a2.header);

        // A sibling of a2: it runs on a1's state through an overlay.
        let b2 = build_child(&blockchain, &store, &a1.header, 22);
        assert_ne!(b2.hash(), a2.hash());
        blockchain.add_block_pipeline(b2.clone(), None).unwrap();
        assert_flat_state_matches_store(&blockchain, &store, &a2.header);

        // A child of b2 moves the cache to b2 before running.
        let b3 = build_child(&blockchain, &store, &b2.header, 33);
        blockchain.add_block_pipeline(b3.clone(), None).unwrap();
        assert_flat_state_matches_store(&blockchain, &store, &b3.header);

        // A child of a2 moves it back.
        let a3 = build_child(&blockchain, &store, &a2.header, 3);
        blockchain.add_block_pipeline(a3.clone(), None).unwrap();
        assert_flat_state_matches_store(&blockchain, &store, &a3.header);
    }

    /// Exercises every streaming-merkleizer path introduced by adaptive local-vs-sharded
    /// storage tries, cached parent `AccountState` lookup + fallback, shared `TrieReadContext`,
    /// and single-pass drain hashing, asserting 100% bit-identical state roots and storage roots
    /// against `Store::apply_account_updates_from_trie_batch` and zero duplicate emitted nodes.
    #[tokio::test]
    async fn streaming_merkleizer_adaptive_local_and_promoted_storage_matches_canonical() {
        let genesis_path = Path::new(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../fixtures/genesis/execution-api.json"
        ));
        let genesis = Genesis::try_from(genesis_path).expect("Failed to load genesis");
        let mut store =
            Store::new("store.db", EngineType::InMemory).expect("Failed to build store");
        store
            .add_initial_state(genesis)
            .await
            .expect("Failed to add genesis");
        let genesis_header = store
            .get_block_header(0)
            .expect("header lookup")
            .expect("genesis header");

        let addr = |id: u8| -> Address {
            let mut bytes = [0u8; 20];
            bytes[19] = id;
            Address::from(bytes)
        };
        let slot = |k: u64| -> H256 { H256::from_low_u64_be(k) };

        // Seed parent state with pre-existing accounts and storage so wipes, overwrites,
        // removals, and storage-only updates all exercise real trie transitions.
        let mut seed_updates: Vec<AccountUpdate> = Vec::new();
        for id in (0x20u8..=0x29u8).chain(std::iter::once(0x2bu8)) {
            let mut added_storage = SeededHashMap::default();
            for s in 1..=6u64 {
                added_storage.insert(slot(s), U256::from(100 + s));
            }
            seed_updates.push(AccountUpdate {
                address: addr(id),
                removed: false,
                info: Some(AccountInfo {
                    code_hash: *EMPTY_KECCAK_HASH,
                    balance: U256::from(1_000_000u64),
                    nonce: 1,
                }),
                code: None,
                added_storage,
                removed_storage: false,
            });
        }
        let mut seed_trie = store
            .open_state_trie(genesis_header.state_root)
            .expect("open genesis state trie");
        let seed_batch = store
            .apply_account_updates_from_trie_batch(&mut seed_trie, &seed_updates)
            .expect("seed batch");
        let mut parent_header = genesis_header.clone();
        parent_header.parent_hash = genesis_header.hash();
        parent_header.number = 1;
        parent_header.state_root = seed_batch.state_trie_hash;
        let parent_block = Block::new(parent_header.clone(), Default::default());
        store
            .store_block_updates_with_parent_state_root(
                UpdateBatch {
                    account_updates: seed_batch.state_updates,
                    storage_updates: seed_batch.storage_updates,
                    blocks: vec![parent_block],
                    receipts: vec![],
                    code_updates: seed_batch.code_updates,
                    commit_depth: Some(0),
                    wait_for_flush: true,
                },
                genesis_header.state_root,
            )
            .expect("persist seed state");
        // Install trie layer so `open_trie_read_context(parent_header.state_root)` sees it.
        let mut parent_trie = store
            .open_state_trie(parent_header.state_root)
            .expect("open parent state trie");
        assert_eq!(
            parent_trie.hash_no_commit(&NativeCrypto),
            parent_header.state_root
        );

        // Build per-tx streamed batches covering all adaptive paths:
        // - 0x20: stays local (5 slots across 2 txs, with overwrite of slot 1)
        // - 0x21: exact local upper boundary (31 slots total across 2 txs)
        // - 0x22: exact sharded boundary (32 slots in a single tx)
        // - 0x23: incremental promotion across 3 txs (10 -> 25 -> 40 slots), with idle flush
        //         in between, overwriting slot 1 and zeroing slot 2
        // - 0x24: local wipe (`removed_storage = true`) + 3 new slots (stays local)
        // - 0x25: local wipe (`removed_storage = true`) + 5 slots in tx1, then +35 slots in tx2
        //         (promotes to sharded with `wiped = true`!)
        // - 0x26: local `removed = true` (SELFDESTRUCT) on account with non-empty storage
        // - 0x27: zero every pre-existing slot (1..=6) on a local account -> EMPTY_TRIE_HASH
        // - 0x28: storage-only update (`info = None`), present in `block_cache` (fast path)
        // - 0x29: storage-only update (`info = None`), absent from `block_cache` (fallback path)
        // - 0x2a: brand-new account with 4 slots (not in parent state)
        let mut tx1: Vec<AccountUpdate> = Vec::new();
        let mut tx2: Vec<AccountUpdate> = Vec::new();
        let mut tx3: Vec<AccountUpdate> = Vec::new();

        // 0x20: local multi-tx + overwrite
        tx1.push(AccountUpdate {
            address: addr(0x20),
            removed: false,
            info: Some(AccountInfo {
                code_hash: *EMPTY_KECCAK_HASH,
                balance: U256::from(999_000u64),
                nonce: 2,
            }),
            code: None,
            added_storage: [(slot(1), U256::from(555)), (slot(10), U256::from(10))]
                .into_iter()
                .collect(),
            removed_storage: false,
        });
        tx2.push(AccountUpdate {
            address: addr(0x20),
            removed: false,
            info: None,
            code: None,
            added_storage: [
                (slot(1), U256::from(777)),
                (slot(11), U256::from(11)),
                (slot(12), U256::from(12)),
            ]
            .into_iter()
            .collect(),
            removed_storage: false,
        });

        // 0x21: exact local upper boundary (31 writes)
        tx1.push(AccountUpdate {
            address: addr(0x21),
            removed: false,
            info: None,
            code: None,
            added_storage: (100..115u64).map(|k| (slot(k), U256::from(k))).collect(),
            removed_storage: false,
        });
        tx2.push(AccountUpdate {
            address: addr(0x21),
            removed: false,
            info: None,
            code: None,
            added_storage: (115..131u64).map(|k| (slot(k), U256::from(k))).collect(),
            removed_storage: false,
        });

        // 0x22: exact sharded boundary (32 writes in one tx)
        tx1.push(AccountUpdate {
            address: addr(0x22),
            removed: false,
            info: None,
            code: None,
            added_storage: (200..232u64).map(|k| (slot(k), U256::from(k))).collect(),
            removed_storage: false,
        });

        // 0x23: incremental promotion after idle flush (10 -> 25 -> 40)
        tx1.push(AccountUpdate {
            address: addr(0x23),
            removed: false,
            info: None,
            code: None,
            added_storage: (1..=10u64).map(|k| (slot(k), U256::from(k * 10))).collect(),
            removed_storage: false,
        });
        tx2.push(AccountUpdate {
            address: addr(0x23),
            removed: false,
            info: None,
            code: None,
            added_storage: (11..=25u64)
                .map(|k| (slot(k), U256::from(k * 10)))
                .collect(),
            removed_storage: false,
        });
        let mut tx3_23: SeededHashMap<H256, U256> = (26..=38u64)
            .map(|k| (slot(k), U256::from(k * 10)))
            .collect();
        tx3_23.insert(slot(1), U256::from(9999)); // overwrite TX 1 slot
        tx3_23.insert(slot(2), U256::zero()); // delete TX 1 + parent slot
        tx3.push(AccountUpdate {
            address: addr(0x23),
            removed: false,
            info: None,
            code: None,
            added_storage: tx3_23,
            removed_storage: false,
        });

        // 0x24: local wipe + 3 slots
        tx1.push(AccountUpdate {
            address: addr(0x24),
            removed: false,
            info: None,
            code: None,
            added_storage: (50..53u64).map(|k| (slot(k), U256::from(k))).collect(),
            removed_storage: true,
        });

        // 0x25: local wipe + 5 slots in tx1, then +35 slots in tx2 (promotes with wiped=true)
        tx1.push(AccountUpdate {
            address: addr(0x25),
            removed: false,
            info: None,
            code: None,
            added_storage: (60..65u64).map(|k| (slot(k), U256::from(k))).collect(),
            removed_storage: true,
        });
        tx2.push(AccountUpdate {
            address: addr(0x25),
            removed: false,
            info: None,
            code: None,
            added_storage: (65..100u64).map(|k| (slot(k), U256::from(k))).collect(),
            removed_storage: false,
        });

        // 0x26: local removed = true (SELFDESTRUCT)
        tx1.push(AccountUpdate {
            address: addr(0x26),
            removed: true,
            info: None,
            code: None,
            added_storage: Default::default(),
            removed_storage: false,
        });

        // 0x27: zero all 6 existing slots -> storage collapses to EMPTY_TRIE_HASH
        tx1.push(AccountUpdate {
            address: addr(0x27),
            removed: false,
            info: None,
            code: None,
            added_storage: (1..=6u64).map(|k| (slot(k), U256::zero())).collect(),
            removed_storage: false,
        });

        // 0x28 (cached in block_cache) and 0x29 (uncached fallback): storage-only updates
        tx1.push(AccountUpdate {
            address: addr(0x28),
            removed: false,
            info: None,
            code: None,
            added_storage: [(slot(900), U256::from(900))].into_iter().collect(),
            removed_storage: false,
        });
        tx1.push(AccountUpdate {
            address: addr(0x29),
            removed: false,
            info: None,
            code: None,
            added_storage: [(slot(901), U256::from(901))].into_iter().collect(),
            removed_storage: false,
        });

        // 0x2a: brand-new account with 4 slots
        tx2.push(AccountUpdate {
            address: addr(0x2a),
            removed: false,
            info: Some(AccountInfo {
                code_hash: *EMPTY_KECCAK_HASH,
                balance: U256::from(42u64),
                nonce: 1,
            }),
            code: None,
            added_storage: (1..=4u64).map(|k| (slot(k), U256::from(k))).collect(),
            removed_storage: false,
        });

        // 0x2b: promote to sharded in tx1 (35 slots), then wipe (`removed_storage = true`) + 4
        // new slots in tx2 (exercises post-promotion wipe path).
        tx1.push(AccountUpdate {
            address: addr(0x2b),
            removed: false,
            info: None,
            code: None,
            added_storage: (300..335u64).map(|k| (slot(k), U256::from(k))).collect(),
            removed_storage: false,
        });
        tx2.push(AccountUpdate {
            address: addr(0x2b),
            removed: false,
            info: None,
            code: None,
            added_storage: (400..404u64).map(|k| (slot(k), U256::from(k))).collect(),
            removed_storage: true,
        });

        // Merge per-tx updates per address in execution order before passing to
        // `Store::apply_account_updates_from_trie_batch` (which expects one merged update per
        // address because intermediate storage trie nodes are not persisted). Clear prior
        // `added_storage` when a later tx wipes storage (`removed || removed_storage`), matching
        // sequential execution / streaming merkleization semantics.
        let mut merged_map: SeededHashMap<Address, AccountUpdate> = Default::default();
        for u in tx1.iter().chain(tx2.iter()).chain(tx3.iter()).cloned() {
            match merged_map.entry(u.address) {
                Entry::Vacant(e) => {
                    e.insert(u);
                }
                Entry::Occupied(mut e) => {
                    if u.removed || u.removed_storage {
                        e.get_mut().added_storage.clear();
                    }
                    e.get_mut().merge(u);
                }
            }
        }
        let merged_updates: Vec<AccountUpdate> = merged_map.into_values().collect();

        // Canonical reference via Store::apply_account_updates_from_trie_batch
        let canonical = store
            .apply_account_updates_from_trie_batch(&mut parent_trie, &merged_updates)
            .expect("canonical batch");

        // Attach a real `FlatStateCache` view to `block_cache`:
        // - `0x20, 0x23, 0x25` live ONLY in `FlatStateCache` (proving `CachingDatabase::cached_account_state`
        //   serves hits through the attached `FlatStateView` without touching the trie);
        // - `0x26, 0x28` live in `block_cache`'s local account shard;
        // - the remaining 7 accounts (`0x21, 0x22, 0x24, 0x27, 0x29, 0x2a, 0x2b`) are uncached
        //   in both layers and MUST fall back to `state_trie.get()`.
        let blockchain = Blockchain::default_with_store(store.clone());
        let vm = blockchain
            .new_evm(StoreVmDatabase::new(store.clone(), parent_header.clone()).expect("vm_db"))
            .expect("evm");
        let cache_commit_gen = store.trie_commit_generation();
        let flat_cache = Arc::new(FlatStateCache::new(
            FlatStateCacheBudget {
                slot_bytes: 8 << 20,
                account_bytes: 8 << 20,
            },
            false,
        ));
        let flat_view = flat_cache
            .attach(parent_header.hash(), Fork::Prague, true, || true)
            .expect("attach flat state view");
        let flat_loader = CachingDatabase::new(vm.db.store.clone(), false);
        flat_loader.attach_flat_state(flat_view.clone());
        for id in [0x20u8, 0x23u8, 0x25u8] {
            let _ = ethrex_vm::backends::LevmDatabase::get_account_state(&flat_loader, addr(id))
                .expect("populate flat_state_cache");
        }
        let block_cache = CachingDatabase::new(vm.db.store.clone(), false);
        block_cache.attach_flat_state(flat_view);
        for id in [0x26u8, 0x28u8] {
            let _ = ethrex_vm::backends::LevmDatabase::get_account_state(&block_cache, addr(id))
                .expect("populate block_cache");
        }
        let (tx, rx) = channel();
        let queue_length = AtomicUsize::new(3);
        let warming_done = AtomicBool::new(true);

        // Stream batches from a sender thread with brief pauses so shard workers hit idle
        // flushes between tx1, tx2, and tx3 (exercising post-flush promotion!).
        let sender_handle = std::thread::spawn(move || {
            tx.send(tx1).expect("send tx1");
            std::thread::sleep(Duration::from_millis(15));
            tx.send(tx2).expect("send tx2");
            std::thread::sleep(Duration::from_millis(15));
            tx.send(tx3).expect("send tx3");
        });

        let mut max_q = 0usize;
        let subtrie_counters = SubtrieTestCounters::default();
        let (streamed, _witness, storage_roots, _, _) = blockchain
            .handle_merkleization_inner(
                rx,
                &parent_header,
                &queue_length,
                &mut max_q,
                false,
                &warming_done,
                true,
                &block_cache,
                cache_commit_gen,
                Some(&subtrie_counters),
            )
            .expect("streaming merkleization");
        sender_handle.join().expect("sender thread");
        assert_eq!(
            subtrie_counters.cached_parent_hits.load(Ordering::Acquire),
            5,
            "expected 3 FlatStateCache + 2 block_cache parent account hits"
        );
        assert_eq!(
            subtrie_counters
                .state_trie_fallbacks
                .load(Ordering::Acquire),
            7,
            "expected 7 uncached accounts to fall back to state_trie.get()"
        );

        // 1. State root MUST be 100% bit-identical to the canonical batch.
        assert_eq!(
            streamed.state_trie_hash, canonical.state_trie_hash,
            "streaming merkleizer state root diverged from canonical"
        );

        // 2. Every reported storage root MUST match the canonical state trie leaf.
        let mut reported_map: FxHashMap<H256, H256> = storage_roots.into_iter().collect();
        for id in 0x20u8..=0x2bu8 {
            let hashed = keccak(addr(id));
            let expected_storage_root = match parent_trie.get(hashed.as_bytes()).expect("get") {
                Some(rlp) => {
                    AccountState::decode(&rlp)
                        .expect("decode account")
                        .storage_root
                }
                None => *EMPTY_TRIE_HASH,
            };
            let got = reported_map
                .remove(&hashed)
                .expect("storage root reported for every storage-touching account");
            assert_eq!(
                got, expected_storage_root,
                "storage root mismatch for account 0x{id:02x}"
            );
        }
        assert!(reported_map.is_empty(), "unexpected extra storage roots");

        // 3. No duplicate state-trie paths emitted (Item 4: no mid-block pre-collect bloat).
        let mut seen_state_paths: FxHashSet<&Nibbles> = FxHashSet::default();
        for (nib, _) in &streamed.state_updates {
            assert!(
                seen_state_paths.insert(nib),
                "duplicate state_updates node emitted for path {nib:?}"
            );
        }

        // 4. Persist the streamed diff, flush `post_header.state_root` all the way to disk
        // (committing the post-state layer via a follow-up flush batch whose parent is
        // `post_header.state_root`), and reopen DIRECTLY from the backend DB via
        // `open_direct_state_trie` / `open_direct_storage_trie` (bypassing `TrieLayerCache`)
        // to prove every emitted trie node and tombstone is complete on disk.
        let mut post_header = parent_header.clone();
        post_header.parent_hash = parent_header.hash();
        post_header.number = 2;
        post_header.state_root = streamed.state_trie_hash;
        let post_block = Block::new(post_header.clone(), Default::default());
        store
            .store_block_updates_with_parent_state_root(
                UpdateBatch {
                    account_updates: streamed.state_updates,
                    storage_updates: streamed.storage_updates,
                    blocks: vec![post_block],
                    receipts: vec![],
                    code_updates: streamed.code_updates,
                    commit_depth: Some(0),
                    wait_for_flush: true,
                },
                parent_header.state_root,
            )
            .expect("persist streamed state");

        let mut flush_header = post_header.clone();
        flush_header.parent_hash = post_header.hash();
        flush_header.number = 3;
        let flush_block = Block::new(flush_header, Default::default());
        store
            .store_block_updates_with_parent_state_root(
                UpdateBatch {
                    account_updates: vec![],
                    storage_updates: vec![],
                    blocks: vec![flush_block],
                    receipts: vec![],
                    code_updates: vec![],
                    commit_depth: Some(0),
                    wait_for_flush: true,
                },
                post_header.state_root,
            )
            .expect("flush post-state layer to disk");

        let direct_state = store
            .open_direct_state_trie(post_header.state_root)
            .expect("reopen direct state trie from disk");
        // Verify persisted trie nodes strictly by walking `get_root_node` + `get_proof` from
        // disk and re-embedding the proof against the expected root hash. This completely
        // bypasses `ACCOUNT_FLATKEYVALUE` / `STORAGE_FLATKEYVALUE` (making the assertions 100%
        // immune to background FKV generator timing) while cryptographically verifying every
        // persisted trie node on disk.
        let read_from_persisted_trie =
            |trie: &Trie, expected_root: H256, hashed_key: H256| -> Option<Vec<u8>> {
                if expected_root == *EMPTY_TRIE_HASH {
                    return None;
                }
                let root_node = trie
                    .get_root_node(Nibbles::default())
                    .expect("persisted root node must exist on disk with matching hash");
                assert_eq!(
                    root_node
                        .compute_hash(&NativeCrypto)
                        .finalize(&NativeCrypto),
                    expected_root
                );
                let proof = trie
                    .get_proof(hashed_key.as_bytes())
                    .expect("walk persisted trie nodes on disk");
                assert!(!proof.is_empty(), "non-empty persisted trie proof expected");
                let nodes: BTreeMap<H256, Node> = proof
                    .into_iter()
                    .map(|rlp| {
                        let node = Node::decode(&rlp).expect("decode proof node");
                        (
                            node.compute_hash(&NativeCrypto).finalize(&NativeCrypto),
                            node,
                        )
                    })
                    .collect();
                let NodeRef::Node(embedded, _) =
                    Trie::get_embedded_root(&nodes, expected_root).expect("embed proof root")
                else {
                    panic!("expected embedded proof root for {expected_root:?}");
                };
                let proof_trie = Trie::new_temp_with_root((*embedded).clone().into());
                proof_trie
                    .get(hashed_key.as_bytes())
                    .expect("read embedded proof trie")
            };
        let read_slot = |id: u8, s: u64| -> Option<U256> {
            let hashed_addr = keccak(addr(id));
            let acct_rlp =
                read_from_persisted_trie(&direct_state, canonical.state_trie_hash, hashed_addr)?;
            let acct = AccountState::decode(&acct_rlp).expect("decode acct");
            let st = store
                .open_direct_storage_trie(hashed_addr, acct.storage_root)
                .expect("open direct storage trie");
            let hk = keccak(slot(s));
            read_from_persisted_trie(&st, acct.storage_root, hk)
                .map(|rlp| U256::decode(&rlp).expect("decode slot"))
        };
        assert_eq!(read_slot(0x20, 1), Some(U256::from(777)));
        assert_eq!(read_slot(0x23, 1), Some(U256::from(9999)));
        assert_eq!(read_slot(0x23, 2), None);
        assert_eq!(read_slot(0x23, 38), Some(U256::from(380)));
        assert_eq!(read_slot(0x24, 1), None);
        assert_eq!(read_slot(0x24, 51), Some(U256::from(51)));
        assert_eq!(read_slot(0x25, 1), None);
        assert_eq!(read_slot(0x25, 60), Some(U256::from(60)));
        assert_eq!(read_slot(0x25, 99), Some(U256::from(99)));
        assert_eq!(
            read_from_persisted_trie(&direct_state, canonical.state_trie_hash, keccak(addr(0x26))),
            None
        );
        assert_eq!(read_slot(0x27, 1), None);
        assert_eq!(read_slot(0x28, 900), Some(U256::from(900)));
        assert_eq!(read_slot(0x29, 901), Some(U256::from(901)));
        assert_eq!(read_slot(0x2a, 4), Some(U256::from(4)));
        assert_eq!(read_slot(0x2b, 300), None);
        assert_eq!(read_slot(0x2b, 403), Some(U256::from(403)));
    }

    /// Deterministically exercises real 16-worker streaming promotion AFTER observing the owner
    /// worker's idle flush (via `SubtrieTestCounters`, zero arbitrary sleeps), AND verifies that
    /// zero-writing a non-existent slot after an earlier removal temporarily emptied a local trie
    /// still emits its flat-KV leaf tombstone when a later non-zero insert makes the root non-empty.
    #[tokio::test]
    async fn streaming_worker_promotes_after_observed_idle_flush_and_preserves_tombstones() {
        let genesis_path = Path::new(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../fixtures/genesis/execution-api.json"
        ));
        let genesis = Genesis::try_from(genesis_path).expect("Failed to load genesis");
        let mut store =
            Store::new("store.db", EngineType::InMemory).expect("Failed to build store");
        store
            .add_initial_state(genesis)
            .await
            .expect("Failed to add genesis");
        let genesis_header = store
            .get_block_header(0)
            .expect("header lookup")
            .expect("genesis header");

        let addr_promote = Address::from_low_u64_be(0x51);
        let addr_tombstone = Address::from_low_u64_be(0x52);
        let addr_post_wipe = Address::from_low_u64_be(0x53);

        // Pick 3 raw keys whose hashed keys satisfy `h(k_a) < h(k_b) < h(k_c)` in distinct shards,
        // plus 33 raw keys whose hashed keys all land in shard 0 for the post-wipe-dedup-then-reinsert
        // sharded tombstone regression check.
        let mut candidates: Vec<(H256, H256)> = (1..=64u64)
            .map(|n| {
                let raw = H256::from_low_u64_be(n);
                (keccak(raw), raw)
            })
            .collect();
        candidates.sort_by_key(|(h, _)| *h);
        let mut picked: Vec<(H256, H256)> = Vec::new();
        let mut used_buckets = 0u16;
        for (h, raw) in candidates {
            let b = h.as_fixed_bytes()[0] >> 4;
            if (used_buckets & (1u16 << b)) == 0 {
                used_buckets |= 1u16 << b;
                picked.push((h, raw));
                if picked.len() == 3 {
                    break;
                }
            }
        }
        let [(h_a, k_a), (h_b, k_b), (h_c, k_c)] = [picked[0], picked[1], picked[2]];
        assert!(h_a < h_b && h_b < h_c);

        let mut bucket0_keys: Vec<(H256, H256)> = Vec::new();
        for n in 1_000u64.. {
            let raw = H256::from_low_u64_be(n);
            let h = keccak(raw);
            if (h.as_fixed_bytes()[0] >> 4) == 0 {
                bucket0_keys.push((h, raw));
                if bucket0_keys.len() == 33 {
                    break;
                }
            }
        }
        let wipe_cleared_keys = &bucket0_keys[..32];
        let (h_wipe_reinsert, k_wipe_reinsert) = bucket0_keys[32];

        // Seed parent state: `addr_promote` with 2 slots, `addr_tombstone` with ONLY `k_a`,
        // `addr_post_wipe` with the 32 `wipe_cleared_keys` pre-populated on disk.
        let seed_updates = vec![
            AccountUpdate {
                address: addr_promote,
                removed: false,
                info: Some(AccountInfo {
                    code_hash: *EMPTY_KECCAK_HASH,
                    balance: U256::from(1000u64),
                    nonce: 1,
                }),
                code: None,
                added_storage: [
                    (H256::from_low_u64_be(1), U256::from(11)),
                    (H256::from_low_u64_be(2), U256::from(22)),
                ]
                .into_iter()
                .collect(),
                removed_storage: false,
            },
            AccountUpdate {
                address: addr_tombstone,
                removed: false,
                info: Some(AccountInfo {
                    code_hash: *EMPTY_KECCAK_HASH,
                    balance: U256::from(1000u64),
                    nonce: 1,
                }),
                code: None,
                added_storage: [(k_a, U256::from(77))].into_iter().collect(),
                removed_storage: false,
            },
            AccountUpdate {
                address: addr_post_wipe,
                removed: false,
                info: Some(AccountInfo {
                    code_hash: *EMPTY_KECCAK_HASH,
                    balance: U256::from(1000u64),
                    nonce: 1,
                }),
                code: None,
                added_storage: wipe_cleared_keys
                    .iter()
                    .enumerate()
                    .map(|(idx, &(_, raw))| (raw, U256::from(idx as u64 + 500)))
                    .collect(),
                removed_storage: false,
            },
        ];
        let mut seed_trie = store
            .open_state_trie(genesis_header.state_root)
            .expect("open genesis state trie");
        let seed_batch = store
            .apply_account_updates_from_trie_batch(&mut seed_trie, &seed_updates)
            .expect("seed batch");
        let mut parent_header = genesis_header.clone();
        parent_header.parent_hash = genesis_header.hash();
        parent_header.number = 1;
        parent_header.state_root = seed_batch.state_trie_hash;
        let parent_block = Block::new(parent_header.clone(), Default::default());
        store
            .store_block_updates_with_parent_state_root(
                UpdateBatch {
                    account_updates: seed_batch.state_updates,
                    storage_updates: seed_batch.storage_updates,
                    blocks: vec![parent_block],
                    receipts: vec![],
                    code_updates: seed_batch.code_updates,
                    commit_depth: Some(0),
                    wait_for_flush: true,
                },
                genesis_header.state_root,
            )
            .expect("persist parent");

        let trie_ctx = store
            .open_trie_read_context(parent_header.state_root)
            .expect("open trie_ctx");
        let counters = Arc::new(SubtrieTestCounters::default());
        let warming_done = AtomicBool::new(true);

        let mut workers_tx = Vec::with_capacity(16);
        let mut workers_rx = Vec::with_capacity(16);
        for _ in 0..16 {
            let (tx, rx) = cb::unbounded();
            workers_tx.push(tx);
            workers_rx.push(rx);
        }
        let (shutdown_tx, shutdown_rx) = cb::bounded::<()>(0);

        let h_promote = keccak(addr_promote);
        let h_tombstone = keccak(addr_tombstone);
        let h_post_wipe = keccak(addr_post_wipe);
        let bucket_promote = (h_promote.as_fixed_bytes()[0] >> 4) as usize;
        let bucket_tombstone = (h_tombstone.as_fixed_bytes()[0] >> 4) as usize;
        let bucket_post_wipe = (h_post_wipe.as_fixed_bytes()[0] >> 4) as usize;

        let tx1_promote_storage: SeededHashMap<H256, U256> = (1..=10u64)
            .map(|k| (H256::from_low_u64_be(k), U256::from(k * 10)))
            .collect();
        let mut tx2_promote_storage: SeededHashMap<H256, U256> = (11..=36u64)
            .map(|k| (H256::from_low_u64_be(k), U256::from(k * 10)))
            .collect();
        tx2_promote_storage.insert(H256::from_low_u64_be(1), U256::from(9999));
        tx2_promote_storage.insert(H256::from_low_u64_be(2), U256::zero());

        let tx1_tombstone_storage: SeededHashMap<H256, U256> = [
            (k_a, U256::zero()),
            (k_b, U256::zero()),
            (k_c, U256::from(1)),
        ]
        .into_iter()
        .collect();

        // Post-wipe-dedup-then-reinsert scenario:
        // TX1 wipes `addr_post_wipe` and writes 32 non-zero slots in bucket 0 (promotes to sharded
        // with `storage_root = EMPTY_TRIE_HASH`).
        // TX2 writes 0 to all 32 slots (64 buffered slots in shard 0 -> threshold flush deduplicates
        // to 32 zeros against an empty `Trie::new_temp()`).
        // TX3 writes 1 new non-zero slot `k_wipe_reinsert` so the final storage trie is non-empty;
        // every one of the 32 zero-written keys MUST still emit a flat-KV tombstone.
        let tx1_post_wipe: SeededHashMap<H256, U256> = wipe_cleared_keys
            .iter()
            .enumerate()
            .map(|(idx, &(_, raw))| (raw, U256::from(idx as u64 + 1)))
            .collect();
        let tx2_post_wipe: SeededHashMap<H256, U256> = wipe_cleared_keys
            .iter()
            .map(|&(_, raw)| (raw, U256::zero()))
            .collect();
        let tx3_post_wipe: SeededHashMap<H256, U256> =
            [(k_wipe_reinsert, U256::from(42))].into_iter().collect();

        // Canonical reference for the same updates.
        let mut merged_promote = tx1_promote_storage.clone();
        for (&k, &v) in &tx2_promote_storage {
            merged_promote.insert(k, v);
        }
        let canonical_updates = vec![
            AccountUpdate {
                address: addr_promote,
                removed: false,
                info: None,
                code: None,
                added_storage: merged_promote,
                removed_storage: false,
            },
            AccountUpdate {
                address: addr_tombstone,
                removed: false,
                info: None,
                code: None,
                added_storage: tx1_tombstone_storage.clone(),
                removed_storage: false,
            },
            AccountUpdate {
                address: addr_post_wipe,
                removed: false,
                info: None,
                code: None,
                added_storage: tx3_post_wipe.clone(),
                removed_storage: true,
            },
        ];
        let mut canonical_state_trie = trie_ctx.open_state_trie().expect("canonical state trie");
        let canonical = store
            .apply_account_updates_from_trie_batch(&mut canonical_state_trie, &canonical_updates)
            .expect("canonical batch");

        let (done_tx, done_rx) = cb::unbounded::<Result<(), StoreError>>();
        let watcher_err: Arc<std::sync::Mutex<Option<StoreError>>> = Default::default();
        let (state_root, all_storage_nodes) = std::thread::scope(|s| {
            for (i, rx) in workers_rx.into_iter().enumerate() {
                let all_senders = workers_tx.clone();
                let worker_ctx = trie_ctx.clone();
                let shutdown_rx = shutdown_rx.clone();
                let done_tx = done_tx.clone();
                let counters = Arc::clone(&counters);
                let warming_ref = &warming_done;
                s.spawn(move || {
                    let res = handle_subtrie_inner(
                        worker_ctx,
                        rx,
                        i as u8,
                        all_senders,
                        shutdown_rx,
                        warming_ref,
                        None,
                        true,
                        Some(counters.as_ref()),
                    );
                    let _ = done_tx.send(res);
                });
            }
            drop(done_tx);
            drop(shutdown_rx);

            // Watcher task mirrors `handle_merkleization`: drops `shutdown_tx` on EITHER the
            // first worker error OR cancellation (e.g. a test assertion panic), guaranteeing
            // peer workers unblock and `gatherer_rx` / `thread::scope` can never deadlock.
            let (cancel_tx, cancel_rx) = cb::bounded::<()>(0);
            let watcher_err_clone = Arc::clone(&watcher_err);
            s.spawn(move || {
                let _shutdown = shutdown_tx;
                loop {
                    select! {
                        recv(done_rx) -> msg => match msg {
                            Ok(Ok(())) => {}
                            Ok(Err(e)) => {
                                *watcher_err_clone.lock().expect("watcher mutex") = Some(e);
                                return;
                            }
                            Err(_) => return,
                        },
                        recv(cancel_rx) -> _ => return,
                    }
                }
            });
            let _cancel_guard = cancel_tx;

            // Send TX 1 for `addr_promote` (10 slots -> local) and wait deterministically until
            // its owner worker completes an idle flush of that local trie.
            workers_tx[bucket_promote]
                .send(WorkerRequest::ProcessAccount {
                    prefix: h_promote,
                    parent_state: None,
                    info: None,
                    storage: ProcessAccountStorage::Owned(tx1_promote_storage),
                    removed: false,
                    removed_storage: false,
                    has_code: false,
                })
                .expect("send tx1 promote");
            let deadline = Instant::now() + Duration::from_secs(2);
            while counters.local_idle_flushes.load(Ordering::Acquire) < 1 {
                assert!(
                    Instant::now() < deadline,
                    "timed out waiting for deterministic local idle flush"
                );
                std::thread::yield_now();
            }

            // Now send TX 2 for `addr_promote` (28 writes -> total 38 >= 32 -> promotes AFTER
            // the observed idle flush, exercising `dirty_local_accounts.remove` and shard replay),
            // `addr_tombstone` (`k_a = 0, k_b = 0, k_c = 1` on a local trie), AND the 3-tx
            // post-wipe-dedup-then-reinsert sequence for `addr_post_wipe`.
            workers_tx[bucket_promote]
                .send(WorkerRequest::ProcessAccount {
                    prefix: h_promote,
                    parent_state: None,
                    info: None,
                    storage: ProcessAccountStorage::Owned(tx2_promote_storage),
                    removed: false,
                    removed_storage: false,
                    has_code: false,
                })
                .expect("send tx2 promote");
            workers_tx[bucket_tombstone]
                .send(WorkerRequest::ProcessAccount {
                    prefix: h_tombstone,
                    parent_state: None,
                    info: None,
                    storage: ProcessAccountStorage::Owned(tx1_tombstone_storage),
                    removed: false,
                    removed_storage: false,
                    has_code: false,
                })
                .expect("send tombstone acct");
            workers_tx[bucket_post_wipe]
                .send(WorkerRequest::ProcessAccount {
                    prefix: h_post_wipe,
                    parent_state: None,
                    info: None,
                    storage: ProcessAccountStorage::Owned(tx1_post_wipe),
                    removed: false,
                    removed_storage: true,
                    has_code: false,
                })
                .expect("send tx1 post_wipe");
            workers_tx[bucket_post_wipe]
                .send(WorkerRequest::ProcessAccount {
                    prefix: h_post_wipe,
                    parent_state: None,
                    info: None,
                    storage: ProcessAccountStorage::Owned(tx2_post_wipe),
                    removed: false,
                    removed_storage: false,
                    has_code: false,
                })
                .expect("send tx2 post_wipe");
            workers_tx[bucket_post_wipe]
                .send(WorkerRequest::ProcessAccount {
                    prefix: h_post_wipe,
                    parent_state: None,
                    info: None,
                    storage: ProcessAccountStorage::Owned(tx3_post_wipe),
                    removed: false,
                    removed_storage: false,
                    has_code: false,
                })
                .expect("send tx3 post_wipe");

            for tx in &workers_tx {
                tx.send(WorkerRequest::FinishRouting)
                    .expect("finish routing");
            }
            let (gatherer_tx, gatherer_rx) = channel();
            for tx in &workers_tx {
                tx.send(WorkerRequest::CollectState {
                    tx: gatherer_tx.clone(),
                })
                .expect("collect state");
            }
            drop(gatherer_tx);
            drop(workers_tx);

            let mut root = BranchNode::default();
            let mut state_updates = Vec::new();
            let mut storage_nodes: FxHashMap<H256, Vec<TrieNode>> = Default::default();
            let mut received = 0usize;
            for msg in gatherer_rx {
                received += 1;
                state_updates.extend(msg.state_nodes);
                for (prefix, nodes) in msg.storage_nodes {
                    storage_nodes.insert(prefix, nodes);
                }
                root.choices[msg.index as usize] = msg.subroot.choices[msg.index as usize].clone();
            }
            assert_eq!(
                watcher_err
                    .lock()
                    .expect("watcher mutex")
                    .as_ref()
                    .map(|e| e.to_string()),
                None,
                "shard worker returned error"
            );
            assert_eq!(received, 16, "expected all 16 workers to report state");
            let collapsed = collapse_root_node(&trie_ctx, None, root)
                .expect("collapse")
                .expect("non-empty root");
            let mut root_ref = NodeRef::from(collapsed);
            let hash =
                root_ref.commit_sequential(Nibbles::default(), &mut state_updates, &NativeCrypto);
            (hash.finalize(&NativeCrypto), storage_nodes)
        });

        assert_eq!(state_root, canonical.state_trie_hash);
        // Verify P1 #1 (local): `addr_tombstone`'s emitted storage nodes MUST include the flat-KV
        // leaf removal tombstone for `h_b` even though `h_a = 0` emptied the trie before `h_c = 1`.
        let tombstone_nodes = all_storage_nodes
            .get(&h_tombstone)
            .expect("tombstone storage nodes");
        let expected_b_nibbles = Nibbles::from_bytes(h_b.as_bytes());
        assert!(
            tombstone_nodes
                .iter()
                .any(|(nib, val)| *nib == expected_b_nibbles && val.is_empty()),
            "expected leaf removal tombstone for h_b in local storage diff"
        );
        // Verify P1 #1 (post-wipe sharded dedup): every zero-written slot in `addr_post_wipe`
        // MUST emit a flat-KV tombstone even though the 64-write threshold flush ran after a wipe
        // (`storage_root == EMPTY_TRIE_HASH`) and deduplicated 32 inserts + 32 zeros to 32 zeros.
        let post_wipe_nodes = all_storage_nodes
            .get(&h_post_wipe)
            .expect("post_wipe storage nodes");
        for &(h_cleared, _) in wipe_cleared_keys {
            let expected_nib = Nibbles::from_bytes(h_cleared.as_bytes());
            assert!(
                post_wipe_nodes
                    .iter()
                    .any(|(nib, val)| *nib == expected_nib && val.is_empty()),
                "expected flat-KV tombstone for post-wipe zero-written slot {h_cleared:?}"
            );
        }
        let reinsert_nib = Nibbles::from_bytes(h_wipe_reinsert.as_bytes());
        assert!(
            !post_wipe_nodes
                .iter()
                .any(|(nib, val)| *nib == reinsert_nib && val.is_empty()),
            "reinserted slot must not carry a removal tombstone"
        );
    }

    /// Deterministically verifies (zero arbitrary sleeps, zero scheduler races):
    /// 1. Buffered sharded storage enters the 1 ms `select!` wait while `warming_done == false`
    ///    without idle-flushing, and wakes promptly to flush as soon as `warming_done` flips `true`
    ///    without receiving any further worker messages.
    /// 2. Size-triggered mid-routing flushes fire at `STREAM_STORAGE_FLUSH_BATCH` (64) once
    ///    `warming_done == true`, and at `STREAM_STORAGE_WARMING_CAP` (1024) while `!warming_done`
    ///    (pre-enqueued before spawning so the worker never hits `TryRecvError::Empty` mid-burst).
    #[tokio::test]
    async fn streaming_worker_flushes_on_warming_done_and_batch_thresholds() {
        let store = Store::new("store.db", EngineType::InMemory).expect("store");
        let trie_ctx = store
            .open_trie_read_context(*EMPTY_TRIE_HASH)
            .expect("open trie_ctx");
        let make_key_in_bucket0 = |n: u64| -> H256 {
            let mut k = H256::from_low_u64_be(n + 1);
            k.0[0] &= 0x0f; // bucket 0
            k
        };

        // Phase 1: `warming_done == false` -> enters timed `select!` wait with 0 idle flushes ->
        // flipping `warming_done = true` wakes and flushes without any additional message.
        {
            let counters = Arc::new(SubtrieTestCounters::default());
            let warming_done = AtomicBool::new(false);
            let mut workers_tx = Vec::with_capacity(16);
            let mut workers_rx = Vec::with_capacity(16);
            for _ in 0..16 {
                let (tx, rx) = cb::unbounded();
                workers_tx.push(tx);
                workers_rx.push(rx);
            }
            let (shutdown_tx, shutdown_rx) = cb::bounded::<()>(0);
            let prefix = H256::from_low_u64_be(0x77);
            for n in 0..8u64 {
                workers_tx[0]
                    .send(WorkerRequest::MerklizeStorage {
                        prefix,
                        key: make_key_in_bucket0(n),
                        value: U256::from(n + 1),
                        storage_root: *EMPTY_TRIE_HASH,
                    })
                    .expect("send slot");
            }

            std::thread::scope(|s| {
                let rx0 = workers_rx.into_iter().next().expect("worker 0 rx");
                let all_senders = workers_tx.clone();
                let worker_ctx = trie_ctx.clone();
                let shutdown_rx = shutdown_rx.clone();
                let counters_worker = Arc::clone(&counters);
                let warming_ref = &warming_done;
                let worker_handle = s.spawn(move || {
                    handle_subtrie_inner(
                        worker_ctx,
                        rx0,
                        0,
                        all_senders,
                        shutdown_rx,
                        warming_ref,
                        None,
                        false,
                        Some(counters_worker.as_ref()),
                    )
                });
                let shutdown_guard = shutdown_tx;

                // Deterministically wait until worker 0 has drained all 8 pre-enqueued slots AND
                // actually fired the 1 ms `default(Duration::from_millis(1))` timeout arm in
                // `select!` while `warming_done == false`.
                let deadline = Instant::now() + Duration::from_secs(2);
                while counters.warming_wait_timeouts.load(Ordering::Acquire) < 1 {
                    assert!(
                        Instant::now() < deadline,
                        "worker 0 did not hit warming_wait_timeouts select! arm"
                    );
                    std::thread::yield_now();
                }
                assert_eq!(
                    counters.sharded_idle_flushes.load(Ordering::Acquire),
                    0,
                    "must not idle-flush while warming_done is false"
                );

                // Flip `warming_done` to true WITHOUT sending another message: worker 0 must wake
                // via the 1 ms `select!` branch and flush the buffered slots.
                warming_done.store(true, Ordering::Release);
                let deadline = Instant::now() + Duration::from_secs(2);
                while counters.sharded_idle_flushes.load(Ordering::Acquire) < 1 {
                    assert!(
                        Instant::now() < deadline,
                        "worker missed warming_done false -> true transition"
                    );
                    std::thread::yield_now();
                }

                drop(shutdown_guard);
                drop(workers_tx);
                let res = worker_handle.join().expect("worker 0 thread");
                assert!(
                    matches!(res, Err(StoreError::Custom(ref msg)) if msg == "shard worker shutdown"),
                    "expected clean worker shutdown error, got {res:?}"
                );
            });
        }

        // Phase 2 & Phase 3: pre-enqueue the exact threshold burst BEFORE spawning the worker so
        // `rx.try_recv()` never observes `Empty` mid-burst and MUST hit the size-triggered flush.
        for (label, warming_flag, burst_len, prefix_id) in [
            (
                "STREAM_STORAGE_FLUSH_BATCH",
                true,
                STREAM_STORAGE_FLUSH_BATCH,
                0x78u64,
            ),
            (
                "STREAM_STORAGE_WARMING_CAP",
                false,
                STREAM_STORAGE_WARMING_CAP,
                0x79u64,
            ),
        ] {
            let counters = Arc::new(SubtrieTestCounters::default());
            let warming_done = AtomicBool::new(warming_flag);
            let mut workers_tx = Vec::with_capacity(16);
            let mut workers_rx = Vec::with_capacity(16);
            for _ in 0..16 {
                let (tx, rx) = cb::unbounded();
                workers_tx.push(tx);
                workers_rx.push(rx);
            }
            let (shutdown_tx, shutdown_rx) = cb::bounded::<()>(0);
            let prefix = H256::from_low_u64_be(prefix_id);
            for n in 0..burst_len as u64 {
                workers_tx[0]
                    .send(WorkerRequest::MerklizeStorage {
                        prefix,
                        key: make_key_in_bucket0(prefix_id * 10_000 + n),
                        value: U256::from(n + 1),
                        storage_root: *EMPTY_TRIE_HASH,
                    })
                    .expect("pre-enqueue threshold burst slot");
            }

            std::thread::scope(|s| {
                let rx0 = workers_rx.into_iter().next().expect("worker 0 rx");
                let all_senders = workers_tx.clone();
                let worker_ctx = trie_ctx.clone();
                let shutdown_rx = shutdown_rx.clone();
                let counters_worker = Arc::clone(&counters);
                let warming_ref = &warming_done;
                let worker_handle = s.spawn(move || {
                    handle_subtrie_inner(
                        worker_ctx,
                        rx0,
                        0,
                        all_senders,
                        shutdown_rx,
                        warming_ref,
                        None,
                        false,
                        Some(counters_worker.as_ref()),
                    )
                });
                let shutdown_guard = shutdown_tx;

                let deadline = Instant::now() + Duration::from_secs(2);
                while counters.sharded_threshold_flushes.load(Ordering::Acquire) < 1 {
                    assert!(
                        Instant::now() < deadline,
                        "{label} did not trigger mid-routing threshold flush"
                    );
                    std::thread::yield_now();
                }
                assert_eq!(
                    counters.sharded_idle_flushes.load(Ordering::Acquire),
                    0,
                    "{label} burst must flush via threshold path, not idle flush"
                );

                drop(shutdown_guard);
                drop(workers_tx);
                let res = worker_handle.join().expect("worker 0 thread");
                assert!(
                    matches!(res, Err(StoreError::Custom(ref msg)) if msg == "shard worker shutdown"),
                    "expected clean worker shutdown error for {label}, got {res:?}"
                );
            });
        }
    }

    /// Verifies BAL merkleization (`handle_merkleization_bal_from_updates`) with both cached
    /// (`block_cache` hit) and uncached (`state_trie` fallback) accounts across Stage B (normal
    /// accounts) and Stage B.5 (hot accounts >= 2048 slots), matching canonical roots bit-for-bit.
    #[tokio::test]
    async fn bal_merkleization_uses_cached_account_state_and_trie_fallback() {
        let genesis_path = Path::new(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../fixtures/genesis/execution-api.json"
        ));
        let genesis = Genesis::try_from(genesis_path).expect("Failed to load genesis");
        let mut store =
            Store::new("store.db", EngineType::InMemory).expect("Failed to build store");
        store
            .add_initial_state(genesis)
            .await
            .expect("Failed to add genesis");
        let genesis_header = store
            .get_block_header(0)
            .expect("header lookup")
            .expect("genesis header");

        let addr_norm_cached = Address::from_low_u64_be(0x61);
        let addr_norm_uncached = Address::from_low_u64_be(0x62);
        let addr_hot_cached = Address::from_low_u64_be(0x63);
        let addr_hot_uncached = Address::from_low_u64_be(0x64);

        let seed_updates: Vec<AccountUpdate> = [
            addr_norm_cached,
            addr_norm_uncached,
            addr_hot_cached,
            addr_hot_uncached,
        ]
        .into_iter()
        .map(|address| AccountUpdate {
            address,
            removed: false,
            info: Some(AccountInfo {
                code_hash: *EMPTY_KECCAK_HASH,
                balance: U256::from(5_000u64),
                nonce: 2,
            }),
            code: None,
            added_storage: (1..=4u64)
                .map(|k| (H256::from_low_u64_be(k), U256::from(k + 50)))
                .collect(),
            removed_storage: false,
        })
        .collect();
        let mut seed_trie = store
            .open_state_trie(genesis_header.state_root)
            .expect("open genesis state trie");
        let seed_batch = store
            .apply_account_updates_from_trie_batch(&mut seed_trie, &seed_updates)
            .expect("seed batch");
        let mut parent_header = genesis_header.clone();
        parent_header.parent_hash = genesis_header.hash();
        parent_header.number = 1;
        parent_header.state_root = seed_batch.state_trie_hash;
        let parent_block = Block::new(parent_header.clone(), Default::default());
        store
            .store_block_updates_with_parent_state_root(
                UpdateBatch {
                    account_updates: seed_batch.state_updates,
                    storage_updates: seed_batch.storage_updates,
                    blocks: vec![parent_block],
                    receipts: vec![],
                    code_updates: seed_batch.code_updates,
                    commit_depth: Some(0),
                    wait_for_flush: true,
                },
                genesis_header.state_root,
            )
            .expect("persist parent");

        let norm_slots: SeededHashMap<H256, U256> = (1..=10u64)
            .map(|k| (H256::from_low_u64_be(k), U256::from(k * 7)))
            .collect();
        // >= 2048 slots to trigger Stage B.5 (`STORAGE_SHARD_THRESHOLD = 2048`).
        let hot_slots: SeededHashMap<H256, U256> = (1..=2050u64)
            .map(|k| (H256::from_low_u64_be(k), U256::from(k * 3)))
            .collect();

        let mut prepared: SeededHashMap<Address, BalSynthesisItem> = Default::default();
        for (address, slots) in [
            (addr_norm_cached, norm_slots.clone()),
            (addr_norm_uncached, norm_slots),
            (addr_hot_cached, hot_slots.clone()),
            (addr_hot_uncached, hot_slots),
        ] {
            prepared.insert(
                address,
                BalSynthesisItem {
                    nonce: Some(3),
                    balance: Some(U256::from(4_000u64)),
                    code_hash: None,
                    code: None,
                    added_storage: slots,
                },
            );
        }

        let canonical_updates: Vec<AccountUpdate> = prepared
            .iter()
            .map(|(&address, item)| AccountUpdate {
                address,
                removed: false,
                info: Some(AccountInfo {
                    code_hash: *EMPTY_KECCAK_HASH,
                    balance: item.balance.expect("balance"),
                    nonce: item.nonce.expect("nonce"),
                }),
                code: None,
                added_storage: item.added_storage.clone(),
                removed_storage: false,
            })
            .collect();
        let mut canonical_trie = store
            .open_state_trie(parent_header.state_root)
            .expect("open parent state trie");
        let canonical = store
            .apply_account_updates_from_trie_batch(&mut canonical_trie, &canonical_updates)
            .expect("canonical batch");

        let blockchain = Blockchain::default_with_store(store.clone());
        let vm = blockchain
            .new_evm(StoreVmDatabase::new(store.clone(), parent_header.clone()).expect("vm_db"))
            .expect("evm");
        let cache_commit_gen = store.trie_commit_generation();
        // Attach a real `FlatStateCache` view:
        // - `addr_hot_cached` lives ONLY in `FlatStateCache` (hits Stage B.5 via `FlatStateView`);
        // - `addr_norm_cached` lives in `block_cache`'s local account shard (hits Stage B);
        // - `addr_norm_uncached` and `addr_hot_uncached` miss both and fall back to `state_trie`.
        let flat_cache = Arc::new(FlatStateCache::new(
            FlatStateCacheBudget {
                slot_bytes: 8 << 20,
                account_bytes: 8 << 20,
            },
            false,
        ));
        let flat_view = flat_cache
            .attach(parent_header.hash(), Fork::Prague, true, || true)
            .expect("attach flat state view");
        let flat_loader = CachingDatabase::new(vm.db.store.clone(), false);
        flat_loader.attach_flat_state(flat_view.clone());
        let _ = ethrex_vm::backends::LevmDatabase::get_account_state(&flat_loader, addr_hot_cached)
            .expect("populate flat_state_cache for addr_hot_cached");

        let block_cache = CachingDatabase::new(vm.db.store.clone(), false);
        block_cache.attach_flat_state(flat_view);
        let _ =
            ethrex_vm::backends::LevmDatabase::get_account_state(&block_cache, addr_norm_cached)
                .expect("populate block_cache for addr_norm_cached");

        let bal_counters = BalCacheTestCounters::default();
        let (bal_list, reported_roots) = blockchain
            .handle_merkleization_bal_from_updates_inner(
                prepared.clone(),
                &parent_header,
                true,
                &block_cache,
                cache_commit_gen,
                Some(&bal_counters),
            )
            .expect("BAL merkleization");
        assert_eq!(bal_counters.stage_b_hits.load(Ordering::Acquire), 1);
        assert_eq!(bal_counters.stage_b_fallbacks.load(Ordering::Acquire), 1);
        assert_eq!(bal_counters.stage_b5_hits.load(Ordering::Acquire), 1);
        assert_eq!(bal_counters.stage_b5_fallbacks.load(Ordering::Acquire), 1);
        assert_eq!(bal_list.state_trie_hash, canonical.state_trie_hash);

        // When a disk commit overlaps (`cache_commit_gen` changed or odd), BAL merkleization MUST
        // ignore `cached_account_state` and fall back to its pinned `state_trie` snapshot.
        let fallback_counters = BalCacheTestCounters::default();
        let (fallback_list, _) = blockchain
            .handle_merkleization_bal_from_updates_inner(
                prepared,
                &parent_header,
                false,
                &block_cache,
                cache_commit_gen + 1,
                Some(&fallback_counters),
            )
            .expect("BAL merkleization with stale commit generation");
        assert_eq!(fallback_counters.stage_b_hits.load(Ordering::Acquire), 0);
        assert_eq!(
            fallback_counters.stage_b_fallbacks.load(Ordering::Acquire),
            2
        );
        assert_eq!(fallback_counters.stage_b5_hits.load(Ordering::Acquire), 0);
        assert_eq!(
            fallback_counters.stage_b5_fallbacks.load(Ordering::Acquire),
            2
        );
        assert_eq!(fallback_list.state_trie_hash, canonical.state_trie_hash);
        let reported_map: FxHashMap<H256, H256> = reported_roots.into_iter().collect();
        for addr in [
            addr_norm_cached,
            addr_norm_uncached,
            addr_hot_cached,
            addr_hot_uncached,
        ] {
            let hashed = keccak(addr);
            let expected_root = AccountState::decode(
                &canonical_trie
                    .get(hashed.as_bytes())
                    .expect("get")
                    .expect("present"),
            )
            .expect("decode")
            .storage_root;
            assert_eq!(reported_map.get(&hashed).copied(), Some(expected_root));
        }
    }

    /// Verifies that `TrieReadContext` opens state/storage tries consistently (including
    /// `EMPTY_TRIE_HASH` on a store whose disk holds a non-empty genesis root), that
    /// `collapse_root_node` validates `NodeRef::Hash` children via checked lookup for both state
    /// and storage tries (returning `InconsistentTree` on both mismatched AND absent child rows),
    /// and that collapsing a single-child branch with a memoized child `Branch` emits zero
    /// duplicate paths.
    #[tokio::test]
    async fn collapse_root_node_with_trie_read_context_resolves_hash_child() {
        let genesis_path = Path::new(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../fixtures/genesis/execution-api.json"
        ));
        let genesis = Genesis::try_from(genesis_path).expect("Failed to load genesis");
        let mut store =
            Store::new("store.db", EngineType::InMemory).expect("Failed to build store");
        store
            .add_initial_state(genesis)
            .await
            .expect("Failed to add genesis");
        let genesis_header = store
            .get_block_header(0)
            .expect("header lookup")
            .expect("genesis header");

        // P1 #2 check: `open_trie_read_context(EMPTY_TRIE_HASH)` and `compute_sharded_storage_root`
        // with empty parent/storage roots must succeed even when disk holds a non-empty genesis,
        // AND reads against that empty context must NEVER fall through to populated flat-KV rows.
        let empty_ctx = store
            .open_trie_read_context(*EMPTY_TRIE_HASH)
            .expect("open_trie_read_context(EMPTY_TRIE_HASH) on non-empty store");
        assert_eq!(empty_ctx.state_root(), *EMPTY_TRIE_HASH);
        let (empty_sharded_root, _) = compute_sharded_storage_root(
            &store,
            *EMPTY_TRIE_HASH,
            keccak(Address::from_low_u64_be(0x99)),
            *EMPTY_TRIE_HASH,
            &[(keccak(H256::from_low_u64_be(1)), U256::from(42))],
        )
        .expect("compute_sharded_storage_root with EMPTY_TRIE_HASH parent on non-empty store");
        assert_ne!(empty_sharded_root, *EMPTY_TRIE_HASH);

        // Seed an account with a multi-branch storage trie so we can test `prefix = Some(...)`
        // and verify empty-root contexts never read seeded accounts/slots from flat-KV on disk.
        let storage_acct = Address::from_low_u64_be(0x88);
        let hashed_storage_acct = keccak(storage_acct);
        let storage_seed = vec![AccountUpdate {
            address: storage_acct,
            removed: false,
            info: Some(AccountInfo {
                code_hash: *EMPTY_KECCAK_HASH,
                balance: U256::from(100u64),
                nonce: 1,
            }),
            code: None,
            added_storage: (1..=32u64)
                .map(|k| (H256::from_low_u64_be(k), U256::from(k * 100)))
                .collect(),
            removed_storage: false,
        }];
        let mut genesis_trie = store
            .open_state_trie(genesis_header.state_root)
            .expect("genesis trie");
        let seeded = store
            .apply_account_updates_from_trie_batch(&mut genesis_trie, &storage_seed)
            .expect("seed storage acct");
        let mut seeded_header = genesis_header.clone();
        seeded_header.parent_hash = genesis_header.hash();
        seeded_header.number = 1;
        seeded_header.state_root = seeded.state_trie_hash;
        store
            .store_block_updates_with_parent_state_root(
                UpdateBatch {
                    account_updates: seeded.state_updates,
                    storage_updates: seeded.storage_updates,
                    blocks: vec![Block::new(seeded_header.clone(), Default::default())],
                    receipts: vec![],
                    code_updates: seeded.code_updates,
                    commit_depth: Some(0),
                    wait_for_flush: true,
                },
                genesis_header.state_root,
            )
            .expect("persist seeded storage acct");
        // Commit `seeded_header.state_root` itself to disk via a follow-up flush batch.
        let mut seeded_flush = seeded_header.clone();
        seeded_flush.parent_hash = seeded_header.hash();
        seeded_flush.number = 2;
        store
            .store_block_updates_with_parent_state_root(
                UpdateBatch {
                    account_updates: vec![],
                    storage_updates: vec![],
                    blocks: vec![Block::new(seeded_flush, Default::default())],
                    receipts: vec![],
                    code_updates: vec![],
                    commit_depth: Some(0),
                    wait_for_flush: true,
                },
                seeded_header.state_root,
            )
            .expect("flush seeded storage acct to disk");

        // Reopen `EMPTY_TRIE_HASH` after committing `storage_acct` to disk: neither state nor
        // storage reads on the empty context may leak flat-KV entries from the non-empty DB.
        let empty_ctx_after_seed = store
            .open_trie_read_context(*EMPTY_TRIE_HASH)
            .expect("open_trie_read_context(EMPTY_TRIE_HASH) after seed");
        let empty_state_trie = empty_ctx_after_seed
            .open_state_trie()
            .expect("open empty state trie");
        assert_eq!(
            empty_state_trie
                .get(hashed_storage_acct.as_bytes())
                .expect("empty state trie get"),
            None,
            "EMPTY_TRIE_HASH context must never read populated account flat-KV rows from disk"
        );
        let empty_storage_trie = empty_ctx_after_seed
            .open_storage_trie(hashed_storage_acct, *EMPTY_TRIE_HASH)
            .expect("open empty storage trie");
        assert_eq!(
            empty_storage_trie
                .get(keccak(H256::from_low_u64_be(1)).as_bytes())
                .expect("empty storage trie get"),
            None,
            "EMPTY_TRIE_HASH context must never read populated storage flat-KV rows from disk"
        );

        let trie_ctx = store
            .open_trie_read_context(seeded_header.state_root)
            .expect("open trie read context");
        assert_eq!(trie_ctx.state_root(), seeded_header.state_root);

        let state_trie = trie_ctx.open_state_trie().expect("open state trie");
        let root_node = state_trie
            .root_node()
            .expect("root node")
            .expect("non-empty state trie");
        let Node::Branch(branch) = root_node.as_ref() else {
            panic!("expected branch root in state trie");
        };
        // Keep only the first valid child (which is a NodeRef::Hash) to force DB lookup.
        let (first_idx, first_child) = branch
            .choices
            .iter()
            .enumerate()
            .find(|(_, c)| c.is_valid())
            .expect("at least one valid child");
        let mut single_branch = BranchNode::default();
        single_branch.choices[first_idx] = first_child.clone();

        let collapsed = collapse_root_node(&trie_ctx, None, single_branch)
            .expect("collapse_root_node")
            .expect("non-empty collapsed node");
        match collapsed {
            Node::Extension(ext) => {
                assert_eq!(ext.prefix.as_ref().first(), Some(&(first_idx as u8)))
            }
            Node::Leaf(leaf) => assert_eq!(leaf.partial.as_ref().first(), Some(&(first_idx as u8))),
            Node::Branch(_) => panic!("single-child branch must collapse to extension or leaf"),
        }

        // 1. Mismatched hash at an existing state-trie child path -> InconsistentTree.
        let mut mismatched_branch = BranchNode::default();
        mismatched_branch.choices[first_idx] =
            NodeRef::Hash(ethrex_trie::NodeHash::Hashed(H256::repeat_byte(0xAA)));
        let err = collapse_root_node(&trie_ctx, None, mismatched_branch)
            .expect_err("mismatched child hash must fail");
        assert!(
            matches!(err, StoreError::Trie(TrieError::InconsistentTree(_))),
            "expected InconsistentTree on hash mismatch, got {err:?}"
        );

        // 2. Absent child path in an empty store -> InconsistentTree (never Ok(None)).
        let empty_store = Store::new("empty.db", EngineType::InMemory).expect("empty store");
        let empty_store_ctx = empty_store
            .open_trie_read_context(*EMPTY_TRIE_HASH)
            .expect("empty store ctx");
        let mut absent_branch = BranchNode::default();
        absent_branch.choices[0xF] =
            NodeRef::Hash(ethrex_trie::NodeHash::Hashed(H256::repeat_byte(0xBB)));
        let absent_err = collapse_root_node(&empty_store_ctx, None, absent_branch)
            .expect_err("absent child row must fail");
        assert!(
            matches!(absent_err, StoreError::Trie(TrieError::InconsistentTree(_))),
            "expected InconsistentTree on absent row, got {absent_err:?}"
        );

        // 3. Storage-trie (`prefix = Some(hashed_storage_acct)`) collapse: valid child succeeds
        // and absent child fails with InconsistentTree.
        let acct_state = AccountState::decode(
            &state_trie
                .get(hashed_storage_acct.as_bytes())
                .expect("get storage acct")
                .expect("storage acct exists"),
        )
        .expect("decode storage acct");
        let storage_trie = trie_ctx
            .open_storage_trie(hashed_storage_acct, acct_state.storage_root)
            .expect("open storage trie");
        let storage_root_node = storage_trie
            .root_node()
            .expect("storage root node")
            .expect("non-empty storage trie");
        let Node::Branch(storage_branch) = storage_root_node.as_ref() else {
            panic!("expected branch root in 32-slot storage trie");
        };
        let (s_idx, s_child) = storage_branch
            .choices
            .iter()
            .enumerate()
            .find(|(_, c)| c.is_valid())
            .expect("valid storage child");
        let mut single_storage_branch = BranchNode::default();
        single_storage_branch.choices[s_idx] = s_child.clone();
        let collapsed_storage =
            collapse_root_node(&trie_ctx, Some(hashed_storage_acct), single_storage_branch)
                .expect("collapse storage branch")
                .expect("non-empty collapsed storage node");
        match collapsed_storage {
            Node::Extension(ext) => {
                assert_eq!(ext.prefix.as_ref().first(), Some(&(s_idx as u8)))
            }
            Node::Leaf(leaf) => assert_eq!(leaf.partial.as_ref().first(), Some(&(s_idx as u8))),
            Node::Branch(_) => panic!("single-child storage branch must collapse"),
        }
        let mut absent_storage_branch = BranchNode::default();
        absent_storage_branch.choices[0xE] =
            NodeRef::Hash(ethrex_trie::NodeHash::Hashed(H256::repeat_byte(0xCC)));
        let absent_storage_err = collapse_root_node(
            &empty_store_ctx,
            Some(hashed_storage_acct),
            absent_storage_branch,
        )
        .expect_err("absent storage child row must fail");
        assert!(
            matches!(
                absent_storage_err,
                StoreError::Trie(TrieError::InconsistentTree(_))
            ),
            "expected InconsistentTree on absent storage row, got {absent_storage_err:?}"
        );

        // 4. Collapsing a single-child BranchNode whose sole child is an already-committed
        // `NodeRef::Node(Node::Branch(_), memoized)` must preserve the memoized hash and not
        // re-emit the child branch path when committing the new root.
        let mut child_branch = BranchNode::default();
        child_branch.choices[0] = NodeRef::from(Node::Leaf(LeafNode::new(
            Nibbles::from_hex(vec![1, 2, 16]),
            vec![0x11; 32],
        )));
        child_branch.choices[1] = NodeRef::from(Node::Leaf(LeafNode::new(
            Nibbles::from_hex(vec![3, 4, 16]),
            vec![0x22; 32],
        )));
        let mut child_ref = NodeRef::from(Node::Branch(Box::new(child_branch)));
        let mut emitted = Vec::new();
        child_ref.commit_sequential(Nibbles::from_hex(vec![0x5]), &mut emitted, &NativeCrypto);
        let mut parent_branch = BranchNode::default();
        parent_branch.choices[0x5] = child_ref;
        let collapsed = collapse_root_node(&trie_ctx, None, parent_branch)
            .expect("collapse memoized branch")
            .expect("collapsed extension");
        let mut collapsed_ref = NodeRef::from(collapsed);
        collapsed_ref.commit_sequential(Nibbles::default(), &mut emitted, &NativeCrypto);
        let mut seen: FxHashSet<&Nibbles> = FxHashSet::default();
        for (nib, _) in &emitted {
            assert!(
                seen.insert(nib),
                "collapse_root_node re-emitted duplicate path {nib:?}"
            );
        }
    }
}

#[cfg(test)]
mod reorg_guard_tests {
    use super::*;
    use ethrex_storage::{EngineType, Store};

    fn make_blockchain() -> Blockchain {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path(), EngineType::InMemory).unwrap();
        Blockchain::default_with_store(store)
    }

    /// `enter_reorg` SHALL set the flag; the returned guard SHALL clear it on drop.
    #[test]
    fn reorg_guard_sets_and_clears_flag() {
        let blockchain = make_blockchain();
        assert!(!blockchain.is_reorg_in_progress(), "flag starts false");

        {
            let guard = blockchain.enter_reorg();
            assert!(guard.is_some(), "first enter_reorg must acquire the guard");
            assert!(
                blockchain.is_reorg_in_progress(),
                "flag must be set while guard is alive"
            );
            // A second attempt while the first guard is alive must fail the
            // test-and-set and return None.
            assert!(
                blockchain.enter_reorg().is_none(),
                "concurrent enter_reorg must not acquire a second guard"
            );
        }
        assert!(
            !blockchain.is_reorg_in_progress(),
            "flag must clear when guard drops"
        );
    }

    /// The guard SHALL clear the flag even when its scope ends via panic unwinding.
    #[test]
    fn reorg_guard_clears_flag_on_panic() {
        let blockchain = make_blockchain();
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard = blockchain.enter_reorg();
            assert!(blockchain.is_reorg_in_progress());
            panic!("simulated apply failure");
        }));
        // guard is dropped by the unwind; flag must be clear below.
        assert!(result.is_err(), "panic must propagate out of the scope");
        assert!(
            !blockchain.is_reorg_in_progress(),
            "flag must be cleared after a panicking guard scope"
        );
    }

    #[cfg(feature = "c-kzg")]
    #[tokio::test]
    async fn kzg_verify_limiter_caps_pending_and_releases_on_cancel() {
        let limiter = Arc::new(KzgVerifyLimiter::new(1, 2));

        // 1st permit takes the only active slot and 1/2 pending slots.
        let first = limiter.acquire().await.expect("first permit");

        // 2nd caller takes the 2/2 pending slot and waits for the active slot.
        let limiter_wait = Arc::clone(&limiter);
        let waiter = tokio::spawn(async move { limiter_wait.acquire().await });
        for _ in 0..32 {
            if limiter.queued.available_permits() == 0 {
                break;
            }
            tokio::task::yield_now().await;
        }
        assert_eq!(limiter.queued.available_permits(), 0);

        // 3rd caller must fail fast with Overloaded instead of queueing unboundedly.
        assert_eq!(
            limiter.acquire().await.err(),
            Some(KzgVerifyAcquireError::Overloaded)
        );

        // Cancelling the waiter must release its queued slot immediately.
        waiter.abort();
        let _ = waiter.await;
        assert_eq!(limiter.queued.available_permits(), 1);

        // Now a new waiter can occupy the freed pending slot and acquire once `first` drops.
        let limiter_next = Arc::clone(&limiter);
        let next_waiter = tokio::spawn(async move { limiter_next.acquire().await });
        for _ in 0..32 {
            if limiter.queued.available_permits() == 0 {
                break;
            }
            tokio::task::yield_now().await;
        }
        drop(first);
        let second = next_waiter
            .await
            .expect("task join")
            .expect("second permit after first drops");
        drop(second);
    }

    /// Cancelling a caller after its verification job has started on the blocking pool
    /// must not free the CPU slot: the permit belongs to the job, so a second
    /// verification starts only once the first has actually returned. Otherwise request
    /// lifetimes shorter than verification jobs would let more than `active` jobs run.
    #[cfg(feature = "c-kzg")]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn kzg_verify_limiter_holds_permit_until_cancelled_job_exits() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use tokio::sync::oneshot;

        const MAX_PENDING: usize = 4;
        let limiter = Arc::new(KzgVerifyLimiter::new(1, MAX_PENDING));
        let first_exited = Arc::new(AtomicBool::new(false));

        // The first job reports that it is running, then blocks until released.
        let (first_started_tx, first_started_rx) = oneshot::channel::<()>();
        let (release_first_tx, release_first_rx) = std::sync::mpsc::channel::<()>();
        let first_caller = tokio::spawn({
            let limiter = Arc::clone(&limiter);
            let exited = Arc::clone(&first_exited);
            async move {
                limiter
                    .run_blocking(move || {
                        let _ = first_started_tx.send(());
                        let _ = release_first_rx.recv();
                        exited.store(true, Ordering::Release);
                    })
                    .await
            }
        });
        first_started_rx.await.expect("first job never started");

        // Cancel the caller while its job is still running.
        first_caller.abort();
        let cancelled = first_caller
            .await
            .expect_err("first caller was not cancelled");
        assert!(cancelled.is_cancelled());
        assert_eq!(
            limiter.active.available_permits(),
            0,
            "cancelling the caller released the CPU slot while its job is still running"
        );

        // The second job records whether the first had exited when it started.
        let queued_before_second = limiter.queued.available_permits();
        let (second_started_tx, mut second_started_rx) = oneshot::channel::<bool>();
        let second_caller = tokio::spawn({
            let limiter = Arc::clone(&limiter);
            let exited = Arc::clone(&first_exited);
            async move {
                limiter
                    .run_blocking(move || {
                        let _ = second_started_tx.send(exited.load(Ordering::Acquire));
                    })
                    .await
            }
        });
        // Once the second caller holds its queued slot it is waiting for the CPU slot,
        // which the running first job still owns.
        while limiter.queued.available_permits() == queued_before_second {
            tokio::task::yield_now().await;
        }
        assert!(
            matches!(
                second_started_rx.try_recv(),
                Err(oneshot::error::TryRecvError::Empty)
            ),
            "second verification started while the first was still running"
        );

        release_first_tx.send(()).expect("first job gone");
        let first_had_exited = second_started_rx.await.expect("second job never started");
        assert!(
            first_had_exited,
            "second verification started before the first exited"
        );
        second_caller
            .await
            .expect("second caller panicked")
            .expect("second verification failed");
        assert_eq!(limiter.active.available_permits(), 1);
    }

    #[cfg(feature = "rayon")]
    #[test]
    fn speculative_trie_batch_dedups_caps_flushes_and_honors_cancel() {
        let store = Store::new("", ethrex_storage::EngineType::InMemory).unwrap();
        let control = TrieWarmControl::new();
        let batch = SpeculativeTrieBatch::new(store.trie_prefetch_handle(), Arc::clone(&control));

        let addr = Address::from_low_u64_be(0x5555);
        let slot_a = H256::from_low_u64_be(1);
        let slot_b = H256::from_low_u64_be(2);

        // Empty record is a no-op; duplicates are deduplicated before queuing.
        batch.record(Vec::new(), Vec::new());
        batch.record(
            vec![(addr, slot_a), (addr, slot_a), (addr, slot_b)],
            vec![addr, addr],
        );
        {
            let state = batch.state.lock().unwrap();
            assert_eq!(state.admitted_slots.len(), 2);
            assert_eq!(state.pending_fresh_slots.len(), 2);
            assert_eq!(state.admitted_accounts.len(), 1);
            assert_eq!(state.pending_fresh_accounts.len(), 1);
        }

        let wait_drained = |batch: &SpeculativeTrieBatch| {
            let deadline = Instant::now() + Duration::from_secs(5);
            while Instant::now() < deadline {
                let drained = {
                    let state = batch.state.lock().unwrap();
                    !state.has_any_pending()
                };
                if drained {
                    return;
                }
                std::thread::yield_now();
            }
            panic!("SpeculativeTrieBatch dispatcher did not drain pending keys");
        };

        // Explicit flush drains pending buffers on `warm-bg`.
        batch.flush_remaining();
        wait_drained(&batch);

        // Reaching chunk threshold triggers an automatic coalesced flush.
        let chunk_slots: Vec<(Address, H256)> = (0..SPECULATIVE_TRIE_CHUNK_SLOTS)
            .map(|i| (addr, H256::from_low_u64_be(100 + i as u64)))
            .collect();
        batch.record(chunk_slots, Vec::new());
        wait_drained(&batch);
        {
            let state = batch.state.lock().unwrap();
            assert_eq!(state.admitted_slots.len(), 2 + SPECULATIVE_TRIE_CHUNK_SLOTS);
        }

        // Per-block cap bounds `admitted_slots` / `admitted_accounts` before prefix expansion.
        let overflow_slots: Vec<(Address, H256)> = (0..(MAX_SPECULATIVE_TRIE_SLOTS + 64))
            .map(|i| (addr, H256::from_low_u64_be(10_000 + i as u64)))
            .collect();
        let overflow_accounts: Vec<Address> = (0..(MAX_SPECULATIVE_TRIE_ACCOUNTS + 64))
            .map(|i| Address::from_low_u64_be(20_000 + i as u64))
            .collect();
        batch.record(overflow_slots, overflow_accounts);
        {
            let state = batch.state.lock().unwrap();
            assert_eq!(state.admitted_slots.len(), MAX_SPECULATIVE_TRIE_SLOTS);
            assert_eq!(state.admitted_accounts.len(), MAX_SPECULATIVE_TRIE_ACCOUNTS);
        }

        // Once cancelled (`trie_warm_done = true`), further records are ignored immediately.
        let done_control = TrieWarmControl::new();
        done_control.cancel();
        let done_store = Store::new("", ethrex_storage::EngineType::InMemory).unwrap();
        let done_batch = SpeculativeTrieBatch::new(done_store.trie_prefetch_handle(), done_control);
        done_batch.record(vec![(addr, slot_a)], vec![addr]);
        {
            let state = done_batch.state.lock().unwrap();
            assert!(state.admitted_slots.is_empty());
            assert!(state.admitted_accounts.is_empty());
        }
        control.cancel();
    }

    #[cfg(feature = "rayon")]
    #[test]
    fn speculative_trie_batch_retries_failed_saturated_sweeps_and_replays_after_commit() {
        let addr_a = Address::from_low_u64_be(0x6101);
        let addr_b = Address::from_low_u64_be(0x6102);
        let slot_a = H256::from_low_u64_be(1);
        let slot_b = H256::from_low_u64_be(2);

        let budget = SpeculativeTrieBatchBudget::new();
        let mut state = SpeculativeTrieBatchState::default();
        // Wave-1 submits slot_a and slot_b, then pops them into an in-flight sweep.
        SpeculativeTrieBatch::insert_keys_locked(
            &mut state,
            vec![(addr_a, slot_a), (addr_b, slot_b)],
            vec![addr_a, addr_b],
            true,
            10,
            &budget,
        );
        let flush_slots: Vec<_> = std::mem::take(&mut state.pending_fresh_slots)
            .into_iter()
            .collect();
        let flush_accounts: Vec<_> = std::mem::take(&mut state.pending_fresh_accounts)
            .into_iter()
            .collect();
        state.flush_requested = false;
        state.in_flight_slots.extend(flush_slots.iter().copied());
        state
            .in_flight_accounts
            .extend(flush_accounts.iter().copied());

        // Even with zero duplicate submissions from later waves, transient failure automatically
        // retries the failed in-flight batch under `MAX_SPECULATIVE_TRIE_FAILED_RETRIES`.
        state.finish_sweep(&flush_slots, &flush_accounts, false, 10, 10, false);
        assert!(state.pending_replay_slots.contains(&(addr_a, slot_a)));
        assert!(state.pending_replay_slots.contains(&(addr_b, slot_b)));
        assert!(state.pending_replay_accounts.contains(&addr_a));
        assert!(state.pending_replay_accounts.contains(&addr_b));
        assert!(state.flush_requested);
        assert_eq!(state.failed_retries, 1);

        // Clean completion at gen 10 stamps generation-local coverage (`warmed_*`).
        let retry_slots: Vec<_> = std::mem::take(&mut state.pending_replay_slots)
            .into_iter()
            .collect();
        let retry_accounts: Vec<_> = std::mem::take(&mut state.pending_replay_accounts)
            .into_iter()
            .collect();
        state.flush_requested = false;
        state.finish_sweep(&retry_slots, &retry_accounts, true, 10, 10, false);
        assert_eq!(state.warmed_commit_gen, Some(10));
        assert!(state.warmed_slots.contains(&(addr_a, slot_a)));
        assert!(state.warmed_accounts.contains(&addr_a));

        // When a trie commit starts (gen 11), `invalidate_stale_warmed` moves warmed keys directly
        // into `pending_replay_*` with `flush_requested = true` — even with ZERO producer
        // resubmission — deferring them until gen 12 without reopening admission capacity.
        state.invalidate_stale_warmed(11);
        assert!(state.pending_replay_slots.contains(&(addr_a, slot_a)));
        assert!(state.pending_replay_slots.contains(&(addr_b, slot_b)));
        assert!(state.pending_replay_accounts.contains(&addr_a));
        assert!(state.pending_replay_accounts.contains(&addr_b));
        assert!(state.has_deferred_work_for_odd_gen(11));
        assert!(!state.has_ready_batch_at(11));
        assert_eq!(state.admitted_slots.len(), 2);
        assert_eq!(state.admitted_accounts.len(), 2);
        assert_eq!(state.commit_replays, 1);

        // Once gen 12 arrives and the replay is popped and exhausts retries, capacity is NOT
        // reopened (`admitted_*` stays monotonic) and duplicate submission cannot re-enqueue it.
        let overlap_slots: Vec<_> = std::mem::take(&mut state.pending_replay_slots)
            .into_iter()
            .collect();
        let overlap_accounts: Vec<_> = std::mem::take(&mut state.pending_replay_accounts)
            .into_iter()
            .collect();
        state.flush_requested = false;
        state.failed_retries = MAX_SPECULATIVE_TRIE_FAILED_RETRIES;
        state.finish_sweep(&overlap_slots, &overlap_accounts, false, 12, 12, false);
        assert!(!state.has_any_pending());
        assert_eq!(state.admitted_slots.len(), 2);
        assert_eq!(state.admitted_accounts.len(), 2);
        SpeculativeTrieBatch::insert_keys_locked(
            &mut state,
            vec![(addr_a, slot_a)],
            vec![addr_a],
            true,
            12,
            &budget,
        );
        assert!(!state.has_any_pending());

        // Same commit transitioning odd (11) -> even (12) shares commit epoch 6 and must NOT
        // charge a second replay allowance even if stale warmed keys are invalidated again.
        state.warmed_commit_gen = Some(10);
        state.warmed_slots.insert((addr_b, slot_b));
        state.invalidate_stale_warmed(12);
        assert_eq!(state.commit_replays, 1);

        // An overlapping trie commit (gen 12 -> 13, still odd!) requeues the batch as deferred
        // work for the odd generation. On queue rejection (`discard_pending`), previously
        // dispatched replay/retry keys stay preserved in `pending_replay_*` (with
        // `flush_requested = true` and monotonic `admitted_*`), while rejected fresh admissions
        // release their admission capacity so later producer waves can resubmit them.
        state.finish_sweep(&overlap_slots, &overlap_accounts, true, 12, 13, false);
        let fresh_addr = Address::from_low_u64_be(0x6199);
        let fresh_slot = H256::from_low_u64_be(99);
        SpeculativeTrieBatch::insert_keys_locked(
            &mut state,
            vec![(fresh_addr, fresh_slot)],
            vec![fresh_addr],
            true,
            13,
            &budget,
        );
        assert!(state.pending_replay_slots.contains(&(addr_a, slot_a)));
        assert!(
            state
                .pending_fresh_slots
                .contains(&(fresh_addr, fresh_slot))
        );
        assert!(state.has_deferred_work_for_odd_gen(13));
        assert!(!state.has_ready_batch_at(13));
        assert_eq!(state.overlap_requeues, 1);
        let has_preserved = state.discard_pending(&budget);
        assert!(has_preserved);
        assert!(state.flush_requested);
        assert!(state.pending_replay_slots.contains(&(addr_a, slot_a)));
        assert!(state.pending_replay_accounts.contains(&addr_a));
        assert!(
            !state
                .pending_fresh_slots
                .contains(&(fresh_addr, fresh_slot))
        );
        assert!(!state.admitted_slots.contains(&(fresh_addr, fresh_slot)));
        assert!(!state.admitted_accounts.contains(&fresh_addr));
        assert_eq!(state.admitted_slots.len(), 2);
        assert_eq!(state.admitted_accounts.len(), 2);

        // Producer calls must honor enqueue backoff (`retry_not_before` / `enqueue_retry_scheduled`)
        // and the bounded retry cap (`MAX_SPECULATIVE_TRIE_ENQUEUE_RETRIES`), and adding a single
        // sub-threshold fresh key when a preserved retry set `flush_requested` must NEVER bypass
        // the retry cap.
        let mut retry_state = SpeculativeTrieBatchState::default();
        retry_state.pending_replay_slots.insert((addr_a, slot_a));
        retry_state.flush_requested = true;
        retry_state.retry_not_before = Some(Instant::now() + Duration::from_secs(60));
        assert!(!retry_state.take_dispatch_action(10));
        retry_state.retry_not_before = None;
        retry_state.enqueue_retry_scheduled = true;
        assert!(!retry_state.take_dispatch_action(10));
        retry_state.enqueue_retry_scheduled = false;
        retry_state.enqueue_retries = MAX_SPECULATIVE_TRIE_ENQUEUE_RETRIES;
        assert!(!retry_state.take_dispatch_action(10));
        retry_state
            .pending_fresh_slots
            .insert((fresh_addr, fresh_slot));
        assert!(
            !retry_state.has_fresh_pending_ready(),
            "sub-threshold fresh key must not inherit preserved flush_requested"
        );
        assert!(!retry_state.take_dispatch_action(10));

        // Seeded-hint revalidation after a commit is treated as retryable work when no keys
        // are in `pending_*`, so queue saturation schedules a retry even without further commits.
        let dummy_hints: Arc<Vec<Arc<ethrex_vm::backends::levm::PrewarmDirtyKeys>>> =
            Arc::new(Vec::new());
        let mut seeded_retry = SpeculativeTrieBatchState {
            seeded_hints: Some(SeededTrieHintsState {
                hints: Arc::downgrade(&dummy_hints),
                coinbase: Address::zero(),
                collected_gen: 10,
                revalidations: 0,
            }),
            ..Default::default()
        };
        assert!(seeded_retry.has_retryable_work(12));
        seeded_retry.retry_not_before = Some(Instant::now() + Duration::from_secs(60));
        assert!(!seeded_retry.take_dispatch_action(12));
        drop(dummy_hints);
    }

    #[cfg(feature = "rayon")]
    #[test]
    fn speculative_trie_batch_commit_listener_replays_without_tokio_or_polling_threads() {
        let store = Store::new("", ethrex_storage::EngineType::InMemory).unwrap();
        let gen0 = store.trie_commit_generation();
        let control = TrieWarmControl::new();
        let batch = SpeculativeTrieBatch::new(store.trie_prefetch_handle(), Arc::clone(&control));
        let addr = Address::from_low_u64_be(0x7301);
        let slot = H256::from_low_u64_be(0xaa);
        {
            let mut state = batch.state.lock().unwrap();
            state.admitted_slots.insert((addr, slot));
            state.warmed_commit_gen = Some(gen0);
            state.warmed_slots.insert((addr, slot));
        }

        // Advance the store's trie commit generation via a real persisted update batch (with no
        // Tokio runtime active at all!) and verify the registered event-driven commit listener
        // catches the transition and replays the warmed slot immediately.
        let root1 = H256::from_low_u64_be(0x7301);
        let root2 = H256::from_low_u64_be(0x7302);
        let block1 = Block::new(
            BlockHeader {
                number: 1,
                state_root: root1,
                ..Default::default()
            },
            ethrex_common::types::BlockBody::default(),
        );
        let block2 = Block::new(
            BlockHeader {
                number: 2,
                parent_hash: block1.hash(),
                state_root: root2,
                ..Default::default()
            },
            ethrex_common::types::BlockBody::default(),
        );
        store
            .store_block_updates_with_parent_state_root(
                ethrex_storage::UpdateBatch {
                    account_updates: vec![(ethrex_trie::Nibbles::default(), vec![0x80])],
                    storage_updates: Vec::new(),
                    blocks: vec![block1],
                    receipts: Vec::new(),
                    code_updates: Vec::new(),
                    commit_depth: None,
                    wait_for_flush: true,
                },
                *ethrex_common::constants::EMPTY_TRIE_HASH,
            )
            .unwrap();
        store
            .store_block_updates_with_parent_state_root(
                ethrex_storage::UpdateBatch {
                    account_updates: vec![(ethrex_trie::Nibbles::default(), vec![0x80])],
                    storage_updates: Vec::new(),
                    blocks: vec![block2],
                    receipts: Vec::new(),
                    code_updates: Vec::new(),
                    commit_depth: Some(0),
                    wait_for_flush: true,
                },
                root1,
            )
            .unwrap();
        let gen_after = store.trie_commit_generation();
        assert!(
            gen_after > gen0,
            "expected trie commit generation to advance"
        );
        let replay_deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let replayed = {
                let state = batch.state.lock().unwrap();
                state.warmed_commit_gen == Some(gen_after)
                    && state.commit_replays >= 1
                    && !state.has_any_pending()
                    && !state.worker_scheduled
            };
            if replayed {
                break;
            }
            assert!(
                Instant::now() < replay_deadline,
                "commit listener did not replay warmed keys after trie commit"
            );
            std::thread::sleep(Duration::from_millis(2));
        }
        // Cancelling `TrieWarmControl` immediately drops the store listener registration.
        control.cancel();
        assert!(control.commit_listener.lock().unwrap().is_none());
    }

    #[cfg(feature = "rayon")]
    #[test]
    fn speculative_trie_batch_revalidates_seeded_hints_after_commit_gen_change() {
        let store = Store::new("", ethrex_storage::EngineType::InMemory).unwrap();
        let control = TrieWarmControl::new();
        let batch = SpeculativeTrieBatch::new(store.trie_prefetch_handle(), Arc::clone(&control));

        let addr = Address::from_low_u64_be(0x7101);
        let slot = H256::from_low_u64_be(0x42);
        let coinbase = Address::from_low_u64_be(0x7199);

        let hint = Arc::new(ethrex_vm::backends::levm::PrewarmDirtyKeys::from_raw_keys(
            vec![(addr, slot)],
            vec![addr],
            U256::one(),
        ));
        let hints_owner = Arc::new(vec![hint]);
        let gen_now = store.trie_commit_generation();
        assert!(gen_now.is_multiple_of(2));
        // Pretend hints were collected at an earlier even generation (`gen_now + 2`), so
        // `gen_now != collected_gen` triggers dispatcher revalidation even though initial
        // `slots`/`accounts` were empty!
        batch.record_and_flush_seeded_with_hints(
            Vec::new(),
            Vec::new(),
            Arc::downgrade(&hints_owner),
            coinbase,
            gen_now.wrapping_add(2),
        );

        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let revalidated = {
                let state = batch.state.lock().unwrap();
                state.admitted_slots.contains(&(addr, slot))
                    && state.admitted_accounts.contains(&addr)
                    && state.admitted_accounts.contains(&coinbase)
                    && state.warmed_commit_gen == Some(gen_now)
                    && !state.has_any_pending()
                    && !state.worker_scheduled
            };
            if revalidated {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "dispatcher did not revalidate seeded hints after commit generation mismatch"
            );
            std::thread::yield_now();
        }
        // Dropping `hints_owner` immediately releases all dirty-key summaries even while `batch`
        // still exists (Weak reference only inside `SpeculativeTrieBatchState`).
        let weak_check = Arc::downgrade(&hints_owner);
        drop(hints_owner);
        assert_eq!(weak_check.strong_count(), 0);
        control.cancel();
    }

    #[cfg(feature = "rayon")]
    #[test]
    fn speculative_trie_batch_retry_cap_persists_across_odd_commit() {
        let mut state = SpeculativeTrieBatchState::default();
        let slot = (Address::from_low_u64_be(0xaa), H256::from_low_u64_be(0xbb));
        state.pending_replay_slots.insert(slot);
        state.flush_requested = true;

        // Simulate MAX_SPECULATIVE_TRIE_ENQUEUE_RETRIES retry wakeups that each hit an odd commit
        // generation first before dispatching at the subsequent even generation.
        for expected_attempt in 1..=MAX_SPECULATIVE_TRIE_ENQUEUE_RETRIES {
            state.retry_not_before = Some(Instant::now());
            // Odd generation: dispatch is ineligible, `retry_not_before` MUST remain armed so the
            // commit listener still charges `enqueue_retries` once the commit finishes.
            assert!(!state.take_dispatch_action(1));
            assert!(state.retry_not_before.is_some());
            assert_eq!(state.enqueue_retries, expected_attempt - 1);

            // Even generation: dispatch claims worker and atomically consumes + charges retry.
            assert!(state.take_dispatch_action(2));
            assert!(state.retry_not_before.is_none());
            assert_eq!(state.enqueue_retries, expected_attempt);
            assert!(state.retry_dispatch_reserved);
            // Simulate queue rejection consuming this retry attempt.
            assert!(state.discard_pending(&SpeculativeTrieBatchBudget::new()));
            assert!(!state.retry_dispatch_reserved);
        }

        // Attempt beyond MAX_SPECULATIVE_TRIE_ENQUEUE_RETRIES must be rejected.
        state.retry_not_before = Some(Instant::now());
        assert!(!state.take_dispatch_action(2));
        assert_eq!(state.enqueue_retries, MAX_SPECULATIVE_TRIE_ENQUEUE_RETRIES);

        // Final reserved enqueue retry (`enqueue_retries = MAX - 1 -> MAX`) retains
        // `retry_dispatch_reserved = true` in shared state across an intervening odd-generation
        // commit deferral so the preserved keys still dispatch once the commit finishes, and once
        // consumed, only fresh work can dispatch thereafter.
        let mut final_retry_state = SpeculativeTrieBatchState::default();
        final_retry_state.pending_replay_slots.insert(slot);
        final_retry_state.flush_requested = true;
        final_retry_state.enqueue_retries = MAX_SPECULATIVE_TRIE_ENQUEUE_RETRIES - 1;
        final_retry_state.retry_not_before = Some(Instant::now() - Duration::from_millis(1));
        assert!(final_retry_state.take_dispatch_action(2));
        assert!(final_retry_state.retry_dispatch_reserved);
        assert!(final_retry_state.allows_retryable_dispatch());
        assert_eq!(
            final_retry_state.enqueue_retries,
            MAX_SPECULATIVE_TRIE_ENQUEUE_RETRIES
        );
        // Simulate an odd commit interrupting before the dispatcher sweeps: `worker_scheduled`
        // releases while `retry_dispatch_reserved` stays armed for the post-commit even gen.
        final_retry_state.worker_scheduled = false;
        assert!(!final_retry_state.take_dispatch_action(3));
        assert!(final_retry_state.retry_dispatch_reserved);
        assert!(final_retry_state.take_dispatch_action(4));
        assert_eq!(
            final_retry_state.enqueue_retries,
            MAX_SPECULATIVE_TRIE_ENQUEUE_RETRIES
        );
        // Once the dispatcher consumes the reservation, only fresh keys remain eligible.
        final_retry_state.worker_scheduled = false;
        final_retry_state.retry_dispatch_reserved = false;
        assert!(!final_retry_state.allows_retryable_dispatch());
        assert!(!final_retry_state.take_dispatch_action(4));
        let fresh_slot = (Address::from_low_u64_be(0x7402), H256::from_low_u64_be(2));
        final_retry_state.pending_fresh_slots.insert(fresh_slot);
        final_retry_state.fresh_flush_requested = true;
        assert!(final_retry_state.take_dispatch_action(4));
        assert!(!final_retry_state.allows_retryable_dispatch());
    }
}

#[cfg(test)]
mod fcu_pool_maintenance_tests {
    use super::*;
    use ethrex_common::types::{BlockBody, EIP1559Transaction, MempoolTransaction, TxKind};
    use ethrex_storage::{EngineType, Store};
    use std::time::{Duration, Instant};

    fn transaction(nonce: u64) -> Transaction {
        Transaction::EIP1559Transaction(EIP1559Transaction {
            chain_id: 1,
            nonce,
            max_fee_per_gas: 10,
            gas_limit: 21_000,
            to: TxKind::Call(Address::repeat_byte(1)),
            ..Default::default()
        })
    }

    /// A blockchain whose store holds a block of `transactions`, each also in the pool.
    async fn blockchain_with_pooled_block(
        transactions: Vec<Transaction>,
    ) -> (Arc<Blockchain>, Block, Vec<H256>) {
        let store = Store::new("", EngineType::InMemory).unwrap();
        let block = Block::new(
            BlockHeader {
                number: 1,
                state_root: H256::repeat_byte(0x5e),
                ..Default::default()
            },
            BlockBody {
                transactions: transactions.clone(),
                ommers: vec![],
                withdrawals: Some(vec![]),
            },
        );
        let block_hash = block.hash();
        store.add_block(block.clone()).await.unwrap();
        store
            .forkchoice_update(vec![(1, block_hash)], 1, block_hash, None, None)
            .await
            .unwrap();
        let blockchain = Arc::new(Blockchain::default_with_store(store));
        let sender = Address::repeat_byte(0x5e);
        let hashes = transactions
            .into_iter()
            .map(|tx| {
                let hash = tx.hash(&NativeCrypto);
                blockchain
                    .mempool
                    .add_transaction(
                        hash,
                        sender,
                        MempoolTransaction::new(tx, sender),
                        None,
                        None,
                    )
                    .unwrap();
                hash
            })
            .collect();
        (blockchain, block, hashes)
    }

    fn pooled(blockchain: &Blockchain, hashes: &[H256]) -> usize {
        hashes
            .iter()
            .filter(|hash| blockchain.mempool.contains_tx(**hash).unwrap())
            .count()
    }

    /// A pass for a head given by hash SHALL read the head's block and remove its
    /// transactions from the pool, noting them as included.
    #[tokio::test]
    async fn a_pass_by_hash_removes_the_head_blocks_transactions() {
        let (blockchain, block, hashes) =
            blockchain_with_pooled_block(vec![transaction(0), transaction(1)]).await;
        assert_eq!(pooled(&blockchain, &hashes), 2);

        let generation = blockchain.invalidate_fcu_pool_maintenance();
        blockchain.enqueue_fcu_pool_maintenance_by_hash(generation, block.hash());
        let deadline = Instant::now() + Duration::from_secs(10);
        while pooled(&blockchain, &hashes) > 0 && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert_eq!(pooled(&blockchain, &hashes), 0);
        assert_eq!(blockchain.mempool.settled_txs(&hashes).unwrap(), hashes);
    }

    /// A pass whose head a newer forkchoice update replaced SHALL remove nothing, and one
    /// for a block not stored SHALL find nothing to remove.
    #[tokio::test]
    async fn a_superseded_or_unknown_head_removes_nothing() {
        let (blockchain, block, hashes) =
            blockchain_with_pooled_block(vec![transaction(0), transaction(1)]).await;

        let superseded = blockchain.invalidate_fcu_pool_maintenance();
        let current = blockchain.invalidate_fcu_pool_maintenance();
        assert!(
            blockchain
                .remove_head_transactions_for_generation(block.hash(), superseded)
                .unwrap()
                .is_none()
        );
        assert_eq!(pooled(&blockchain, &hashes), 2);

        assert!(
            blockchain
                .remove_head_transactions_for_generation(H256::repeat_byte(0xee), current)
                .unwrap()
                .is_none()
        );
        assert_eq!(pooled(&blockchain, &hashes), 2);

        let removed = blockchain
            .remove_head_transactions_for_generation(block.hash(), current)
            .unwrap();
        assert_eq!(removed.map(|block| block.hash()), Some(block.hash()));
        assert_eq!(pooled(&blockchain, &hashes), 0);
    }

    /// An aborted fork-choice commit SHALL preserve the previous generation and pending
    /// deferred-hash maintenance, while a successful commit SHALL advance the generation
    /// and atomically enqueue new maintenance work.
    #[test]
    fn aborted_commit_preserves_pending_and_committed_commit_advances_and_enqueues() {
        let store = Store::new("", EngineType::InMemory).unwrap();
        let blockchain = Arc::new(Blockchain::default_with_store(store));
        let prev_head = H256::repeat_byte(0x42);
        let next_head = H256::repeat_byte(0x43);
        let generation = {
            let mut state = blockchain.fcu_maintenance.state.lock().unwrap();
            state.generation += 1;
            state.running = true;
            state.pending = Some((
                state.generation,
                FcuMaintenanceWork::DeferredHash(prev_head),
            ));
            state.generation
        };

        let maintenance = blockchain.fcu_pool_maintenance_handle();
        maintenance.begin_commit();
        maintenance.abort_commit();
        {
            let state = blockchain.fcu_maintenance.state.lock().unwrap();
            assert!(!state.committing);
            assert_eq!(state.generation, generation);
            assert!(matches!(
                state.pending,
                Some((gen_id, FcuMaintenanceWork::DeferredHash(hash)))
                    if gen_id == generation && hash == prev_head
            ));
        }

        maintenance.begin_commit();
        let next_gen = maintenance.finish_commit(
            Some(next_head),
            Some((&blockchain, FcuMaintenanceWork::DeferredHash(next_head))),
        );
        assert_eq!(next_gen, generation + 1);
        let state = blockchain.fcu_maintenance.state.lock().unwrap();
        assert!(!state.committing);
        assert!(matches!(
            state.pending,
            Some((gen_id, FcuMaintenanceWork::DeferredHash(hash)))
                if gen_id == next_gen && hash == next_head
        ));
    }

    /// Generation-guarded inline removal SHALL skip a superseded generation, return
    /// `CommitInFlight` without blocking while a newer commit is active, and remove
    /// transactions only for the current committed generation.
    #[tokio::test]
    async fn inline_removal_respects_fcu_generation() {
        let (blockchain, block, hashes) =
            blockchain_with_pooled_block(vec![transaction(0), transaction(1)]).await;
        let superseded = blockchain.invalidate_fcu_pool_maintenance();
        let current = blockchain.invalidate_fcu_pool_maintenance();

        assert_eq!(
            blockchain
                .remove_block_transactions_from_pool_for_generation(&block, superseded)
                .unwrap(),
            FcuTxRemovalOutcome::Superseded
        );
        assert_eq!(pooled(&blockchain, &hashes), 2);

        let maintenance = blockchain.fcu_pool_maintenance_handle();
        maintenance.begin_commit();
        assert_eq!(
            blockchain
                .remove_block_transactions_from_pool_for_generation(&block, current)
                .unwrap(),
            FcuTxRemovalOutcome::CommitInFlight
        );
        assert_eq!(pooled(&blockchain, &hashes), 2);
        maintenance.abort_commit();

        assert_eq!(
            blockchain
                .remove_block_transactions_from_pool_for_generation(&block, current)
                .unwrap(),
            FcuTxRemovalOutcome::Removed
        );
        assert_eq!(pooled(&blockchain, &hashes), 0);
        assert_eq!(blockchain.mempool.settled_txs(&hashes).unwrap(), hashes);
    }

    #[tokio::test]
    async fn wait_and_remove_completes_after_rolled_back_commit_and_skips_after_superseding_commit()
    {
        // Case 1: Concurrent FCU rolls back -> waiter resumes and removes transactions before
        // payload building starts.
        let (blockchain, block, hashes) =
            blockchain_with_pooled_block(vec![transaction(0), transaction(1)]).await;
        let current = blockchain.invalidate_fcu_pool_maintenance();
        let maintenance = blockchain.fcu_pool_maintenance_handle();
        maintenance.begin_commit();

        let waiter = tokio::spawn({
            let blockchain = Arc::clone(&blockchain);
            let block = block.clone();
            async move {
                blockchain
                    .wait_and_remove_block_transactions_from_pool_for_generation(&block, current)
                    .await
                    .unwrap()
            }
        });
        tokio::task::yield_now().await;
        assert!(!waiter.is_finished());
        maintenance.abort_commit();
        assert_eq!(waiter.await.unwrap(), Some(current));
        assert_eq!(pooled(&blockchain, &hashes), 0);

        // Case 2: Concurrent FCU commits a different head -> waiter resumes and skips removal
        // without touching the pool.
        let (blockchain2, block2, hashes2) =
            blockchain_with_pooled_block(vec![transaction(0), transaction(1)]).await;
        let current2 = blockchain2.invalidate_fcu_pool_maintenance();
        let maintenance2 = blockchain2.fcu_pool_maintenance_handle();
        maintenance2.begin_commit();

        let waiter2 = tokio::spawn({
            let blockchain = Arc::clone(&blockchain2);
            let block = block2.clone();
            async move {
                blockchain
                    .wait_and_remove_block_transactions_from_pool_for_generation(&block, current2)
                    .await
                    .unwrap()
            }
        });
        tokio::task::yield_now().await;
        assert!(!waiter2.is_finished());
        let other_head = H256::repeat_byte(0x99);
        let _ = maintenance2.finish_commit(Some(other_head), None);
        assert_eq!(waiter2.await.unwrap(), None);
        assert_eq!(pooled(&blockchain2, &hashes2), 2);

        // Case 3: Duplicate FCU repeats the same head without payload attributes -> generation
        // advances, but inline removal still removes the canonical head's transactions before
        // payload building starts and returns the newer generation.
        let (blockchain3, block3, hashes3) =
            blockchain_with_pooled_block(vec![transaction(0), transaction(1)]).await;
        let maintenance3 = blockchain3.fcu_pool_maintenance_handle();
        maintenance3.begin_commit();
        let first_gen = maintenance3.finish_commit(Some(block3.hash()), None);
        maintenance3.begin_commit();
        let duplicate_gen = maintenance3.finish_commit(Some(block3.hash()), None);
        assert_ne!(first_gen, duplicate_gen);
        assert_eq!(
            blockchain3
                .wait_and_remove_block_transactions_from_pool_for_generation(&block3, first_gen)
                .await
                .unwrap(),
            Some(duplicate_gen)
        );
        assert_eq!(pooled(&blockchain3, &hashes3), 0);

        // Case 4: Payload builder mempool eviction is fenced by the store's canonical head —
        // covering both Engine FCU transitions and store-only head updates (e.g. `debug_setHead`).
        let (blockchain4, block4_a, hashes4) =
            blockchain_with_pooled_block(vec![transaction(0), transaction(1)]).await;
        let head_a = block4_a.hash();
        let block4_b = Block::new(
            BlockHeader {
                number: 2,
                parent_hash: head_a,
                state_root: H256::repeat_byte(0x5f),
                ..Default::default()
            },
            BlockBody {
                transactions: vec![],
                ommers: vec![],
                withdrawals: Some(vec![]),
            },
        );
        let head_b = block4_b.hash();
        blockchain4.storage.add_block(block4_b).await.unwrap();
        // Simulate an Engine FCU committing head_a, followed by a store-only rewind/advance to
        // head_b that does not touch `FcuPoolMaintenance`.
        blockchain4
            .storage
            .forkchoice_update(vec![(1, head_a)], 1, head_a, None, None)
            .await
            .unwrap();
        let maintenance4 = blockchain4.fcu_pool_maintenance_handle();
        maintenance4.begin_commit();
        let gen4 = maintenance4.finish_commit(Some(head_a), None);
        // Simulate a concurrent FCU B starting a commit and optimistically flipping the store's
        // latest header before rolling back: while `committing` is true, A must observe
        // `CommitInFlight` rather than `Superseded` so a rolled-back B cannot skip A's cleanup.
        maintenance4.begin_commit();
        blockchain4
            .storage
            .forkchoice_update(vec![(2, head_b)], 2, head_b, None, None)
            .await
            .unwrap();
        assert_eq!(
            blockchain4
                .remove_block_transactions_from_pool_for_generation(&block4_a, gen4)
                .unwrap(),
            FcuTxRemovalOutcome::CommitInFlight,
            "in-flight committing FCU with tentative header flip must return CommitInFlight"
        );
        maintenance4.abort_commit();
        assert_eq!(
            blockchain4
                .remove_block_transactions_from_pool_for_generation(&block4_a, gen4)
                .unwrap(),
            FcuTxRemovalOutcome::Superseded,
            "inline FCU eviction must check live store head even after a store-only head update"
        );
        blockchain4
            .remove_transaction_from_pool_for_parent_head(&hashes4[0], head_a, None)
            .unwrap();
        assert_eq!(
            pooled(&blockchain4, &hashes4),
            2,
            "superseded payload builder must not evict live mempool transactions even after store-only head update"
        );
        blockchain4
            .remove_transaction_from_pool_for_parent_head(&hashes4[0], head_b, None)
            .unwrap();
        assert_eq!(
            pooled(&blockchain4, &hashes4),
            1,
            "builder on current store canonical head may evict invalid transactions even after store-only head update"
        );

        // An evicted payload builder parked on `commit_condvar` must unblock immediately when its
        // `abort_token` is cancelled and must NOT evict from the mempool even if the FCU rolls back.
        let abort_token = CancellationToken::new();
        maintenance4.begin_commit();
        let bc_clone = Arc::clone(&blockchain4);
        let hash_remaining = hashes4[1];
        let abort_clone = abort_token.clone();
        let waiter = std::thread::spawn(move || {
            bc_clone
                .remove_transaction_from_pool_for_parent_head(
                    &hash_remaining,
                    head_b,
                    Some(&abort_clone),
                )
                .unwrap();
        });
        std::thread::sleep(Duration::from_millis(10));
        abort_token.cancel();
        maintenance4.wake_commit_waiters();
        waiter.join().expect("cancelled builder wait must exit");
        maintenance4.abort_commit();
        assert_eq!(
            pooled(&blockchain4, &hashes4),
            1,
            "cancelled builder must not evict mempool transaction after FCU rollback"
        );
    }
}
