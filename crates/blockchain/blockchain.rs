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
pub mod warm_start;
mod witness;

use ::tracing::{info, instrument, warn};
use bytes::Bytes;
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
    BlockNumber, Code, Transaction, WrappedEIP4844Transaction, synthesize_bal_updates,
    validate_block_body,
};
use ethrex_common::types::{EIP7702_DELEGATED_CODE_LEN, is_eip7702_delegation};
use ethrex_common::types::{ELASTICITY_MULTIPLIER, P2PTransaction};
use ethrex_common::types::{Fork, MempoolTransaction};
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
use ethrex_vm::backends::StateRootProvenance;
use ethrex_vm::backends::VMType;
#[cfg(feature = "rayon")]
use ethrex_vm::backends::levm::LEVM;
use ethrex_vm::backends::levm::Wave1DoneSignal;
use ethrex_vm::backends::levm::db::{DatabaseLogger, WitnessReadLog};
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
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::sync::OnceLock;
use std::sync::mpsc::RecvTimeoutError;
use std::sync::{
    Arc, Condvar, Mutex, RwLock,
    atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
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
// Mid-routing per-worker, per-trie slot flush threshold for sharded storage tries:
// large enough that `prefetch_sorted` amortizes RocksDB `multi_get` across the batch,
// small enough that heavy sharded storage tries overlap trie-node loading/insertion
// with execution instead of waiting until drain (even while block warming is running,
// throttled by the scheduler's host-sized runnable worker budget).
const STREAM_STORAGE_FLUSH_BATCH: usize = 64;
// Bounded per-step idle flush quanta while execution is still streaming, so workers
// overlap `STORAGE_TRIE_NODES` reads cleanly while rotating fairly across all 16 logical
// shards and yielding promptly to higher-priority inbox routing and drain work.
const STREAM_WARMING_LOCAL_FLUSH_QUANTUM: usize = 4;
const STREAM_POST_WARM_LOCAL_FLUSH_QUANTUM: usize = 8;
const STREAM_POST_WARM_SHARDED_FLUSH_QUANTUM: usize = 2;
// Bounded FIFO message batch popped per shard claim while routing is still open, so a large
// burst on one shard cannot monopolize SIGMA's 1-worker warming budget or starve peer shards.
/// Minimum initial per-shard `state_trie` lookup/write duration (excluding trie open) that
/// counts as cold-store `ACCOUNT_TRIE` latency for enabling batched shard-inbox `prefetch_sorted`.
const ACCOUNT_TRIE_COLD_SAMPLE_THRESHOLD: std::time::Duration =
    std::time::Duration::from_micros(600);
/// Distinct shards that must observe a cold `ACCOUNT_TRIE` sample in a block before enabling
/// batched shard-inbox `ACCOUNT_TRIE` prefetch (prevents transient OS preemptions on warm
/// 16-core hosts from tripping batching).
const ACCOUNT_TRIE_COLD_MIN_SHARDS: u32 = 4;
/// Minimum number of distinct unseen `ProcessAccount` prefixes in a shard's inbox quantum
/// required to issue a batched `state_trie.prefetch_sorted` call.
const ACCOUNT_TRIE_INBOX_PREFETCH_MIN_BATCH: usize = 2;

const STREAM_INBOX_MSG_QUANTUM: usize = 32;
// Bounded storage-slot hashing/routing work per shard claim while routing is still open, so a
// single giant `ProcessAccount` update yields cleanly across claims while preserving FIFO order.
const STREAM_ROUTING_SLOT_QUANTUM: usize = 64;
// Bounded post-routing slot-application quantum per shard claim during drain, keeping per-claim
// latency < 100 us while avoiding excessive scheduler mutex yields on 50M+ gas blocks.
const STREAM_DRAIN_SLOT_QUANTUM: usize = 256;
// Bounded dirty-node / tombstone commit quantum per shard claim during drain, saturating 8-way
// SIMD Keccak across batched tries while keeping each commit claim strictly O(1) bounded.
const STREAM_COMMIT_NODE_QUANTUM: usize = 256;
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

/// Maximum pending heavy per-block cache bundles (VM account/storage maps, `CachingDatabase`
/// maps, `WarmedTxs`, synthesized BAL account tables) allowed in flight on the drop thread
/// before falling back to synchronous drop on the calling thread.
const MAX_PENDING_HEAVY_DROPS: usize = 4;

/// Maximum estimated heap bytes allowed in flight on the background drop queue across all
/// deferred drops (both heavy per-block bundles and trie roots/path sets) before falling back
/// to synchronous drop on the calling thread.
///
/// Caps estimated in-flight memory retention (for example, a prewarmer cache with a large
/// bytecode budget or a burst of large trie roots) while leaving ample headroom for normal
/// blocks (~2-10 MiB).
const MAX_PENDING_DROP_BYTES: usize = 64 * 1024 * 1024;

/// Pure-memory pipeline cache bundle offloaded to [`drop_queue`] after all backing database,
/// snapshot, and flat-state handles have been dropped synchronously on the caller's thread.
struct PipelineDropBundle {
    vm_caches: ethrex_vm::backends::DeferredDatabaseCaches,
    block_cache_caches: Option<ethrex_vm::backends::DeferredCachingDatabaseCaches>,
    warmed: Option<ethrex_vm::backends::levm::WarmedTxs>,
}

/// Closed set of pure-memory payloads accepted by [`drop_queue`].
///
/// Using a concrete enum instead of a generic `Box<dyn Send>` in production restricts deferred
/// drops to known pure-memory payloads whose extraction helpers (`into_caches_for_drop`,
/// `into_nodes_for_drop`) release `Database`, `FlatStateLayer`, `TrieDB`, and
/// `Weak<dyn Database>` handles inline on the caller's thread (`WarmedTxs` carries only a `usize`
/// cache identity and no database handles).
enum DeferredDropPayload {
    PipelineCaches(Box<PipelineDropBundle>),
    BalSynthesisAccounts(Vec<(Address, H256, BalSynthesisItem)>),
    TrieRoot(NodeRef),
    TrieNodes(Box<ethrex_trie::DeferredTrieNodes>),
    MerkleWorkerGarbage(Box<PendingWorkerDrop>),
    MerkleTeardown(Vec<DeferredMerkleShard>),
    #[cfg(test)]
    Test(Box<dyn Send>),
}

struct DropItem {
    payload: DeferredDropPayload,
    bytes: usize,
    is_heavy: bool,
}

struct DropQueueState {
    queue: std::collections::VecDeque<DropItem>,
    /// Set when worker spawn fails, worker exits, or chained destructor panics force a
    /// `mem::forget` fallback on a panic payload. Guarded by the same mutex as `queue` so
    /// disabling and admission are strictly serialized (zero check-to-enqueue race).
    closed: bool,
    /// Set when `DropQueue` itself drops so test worker threads drain and exit cleanly.
    shutdown: bool,
    cap: usize,
    heavy_in_flight: usize,
    heavy_cap: usize,
    estimators_in_flight: usize,
    estimator_cap: usize,
    reserved_bytes: usize,
    bytes_in_flight: usize,
    bytes_cap: usize,
}

struct DropQueueInner {
    state: std::sync::Mutex<DropQueueState>,
    condvar: std::sync::Condvar,
}

struct DropQueue {
    inner: Arc<DropQueueInner>,
}

impl Drop for DropQueue {
    fn drop(&mut self) {
        let mut state = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
        state.closed = true;
        state.shutdown = true;
        self.inner.condvar.notify_all();
    }
}

/// RAII guard for an off-lock estimator slot (and optional heavy-drop slot) held while computing
/// a bounded heap estimate off-lock. Releases its reservations on early return, panic, or
/// rejected admission; on accepted admission, the estimator slot is released under the lock while
/// any heavy-drop slot transfers to the queued [`DropItem`].
struct EstimatorReservationGuard<'a> {
    inner: &'a DropQueueInner,
    is_heavy: bool,
    reserved_bytes: usize,
    armed: bool,
}

impl EstimatorReservationGuard<'_> {
    fn disarm(mut self) {
        self.armed = false;
    }
}

impl Drop for EstimatorReservationGuard<'_> {
    fn drop(&mut self) {
        if self.armed {
            let mut state = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
            state.estimators_in_flight = state.estimators_in_flight.saturating_sub(1);
            state.reserved_bytes = state.reserved_bytes.saturating_sub(self.reserved_bytes);
            if self.is_heavy {
                state.heavy_in_flight = state.heavy_in_flight.saturating_sub(1);
            }
        }
    }
}

/// Drops a caught panic payload while containing any recursive panics from its `Drop` impl.
/// Returns `true` if the payload was disposed cleanly, or `false` if chained panics forced a
/// `mem::forget` fallback to avoid aborting the process.
fn dispose_panic_payload_bounded(mut payload: Box<dyn std::any::Any + Send>) -> bool {
    const MAX_ATTEMPTS: usize = 8;
    for _ in 0..MAX_ATTEMPTS {
        match std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || drop(payload))) {
            Ok(()) => return true,
            Err(next) => payload = next,
        }
    }
    std::mem::forget(payload);
    false
}

/// Drops `val` on the background drop worker while containing any panicking destructor without
/// invoking external logging/tracing subscribers (which could themselves panic or allocate).
/// Returns `true` unless chained destructor panics forced a `mem::forget` fallback.
fn drop_panic_safe<T>(val: T) -> bool {
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || drop(val))) {
        Ok(()) => true,
        Err(payload) => dispose_panic_payload_bounded(payload),
    }
}

/// Runs a pure-memory recycling/clearing step `f(val)` on the background drop worker inside the
/// same panic-containment boundary as [`drop_panic_safe`]. If `f` panics mid-clear, the partially
/// cleared container is never pushed into any recycler and the panic payload is disposed safely.
fn recycle_panic_safe<T, F: FnOnce(T)>(val: T, f: F) -> bool {
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || f(val))) {
        Ok(()) => true,
        Err(payload) => dispose_panic_payload_bounded(payload),
    }
}

fn run_drop_worker(inner: Arc<DropQueueInner>) {
    // Ensure abnormal worker exit closes the queue under the mutex so producers immediately fall
    // back inline instead of queueing into an orphaned buffer.
    struct WorkerExitGuard<'a>(&'a DropQueueInner);
    impl Drop for WorkerExitGuard<'_> {
        fn drop(&mut self) {
            let mut state = self.0.state.lock().unwrap_or_else(|e| e.into_inner());
            state.closed = true;
            state.shutdown = true;
        }
    }
    let _exit_guard = WorkerExitGuard(&inner);

    loop {
        let item = {
            let mut state = inner.state.lock().unwrap_or_else(|e| e.into_inner());
            loop {
                if let Some(item) = state.queue.pop_front() {
                    break Some(item);
                }
                if state.shutdown {
                    break None;
                }
                state = inner.condvar.wait(state).unwrap_or_else(|e| e.into_inner());
            }
        };
        let Some(item) = item else {
            return;
        };
        let DropItem {
            payload,
            bytes,
            is_heavy,
        } = item;
        // Drop `payload` (including freeing any boxed bundle and disposing of any caught panic
        // payload) OUTSIDE the queue mutex while `heavy_in_flight` and `bytes_in_flight` stay
        // charged. Each component of `PipelineCaches` drops inside its own unwind boundary so
        // independent fields can never trigger a double-panic abort.
        let disposed = match payload {
            DeferredDropPayload::PipelineCaches(bundle) => {
                let PipelineDropBundle {
                    vm_caches,
                    block_cache_caches,
                    warmed,
                } = *bundle;
                recycle_panic_safe(vm_caches, |c| c.recycle_or_drop())
                    & recycle_panic_safe(block_cache_caches, |c| {
                        if let Some(bc) = c {
                            bc.recycle_or_drop();
                        }
                    })
                    & recycle_panic_safe(warmed, |w| {
                        if let Some(warmed) = w {
                            warmed.recycle_or_drop();
                        }
                    })
            }
            DeferredDropPayload::BalSynthesisAccounts(accounts) => drop_panic_safe(accounts),
            DeferredDropPayload::TrieRoot(root) => drop_panic_safe(root),
            DeferredDropPayload::TrieNodes(nodes) => drop_panic_safe(nodes),
            DeferredDropPayload::MerkleWorkerGarbage(item) => drop_panic_safe(item),
            DeferredDropPayload::MerkleTeardown(shards) => drop_panic_safe(shards),
            #[cfg(test)]
            DeferredDropPayload::Test(test_payload) => drop_panic_safe(test_payload),
        };
        let mut state = inner.state.lock().unwrap_or_else(|e| e.into_inner());
        if is_heavy {
            state.heavy_in_flight = state.heavy_in_flight.saturating_sub(1);
        }
        if disposed {
            state.bytes_in_flight = state.bytes_in_flight.saturating_sub(bytes);
        } else {
            // Chained destructor panics forced `mem::forget` on the panic payload: permanently
            // close the queue and shut down the worker once remaining items drain so the thread
            // does not stay parked forever while retaining the item's byte charge.
            state.closed = true;
            state.shutdown = true;
        }
    }
}

impl DropQueue {
    fn new(cap: usize, heavy_cap: usize, bytes_cap: usize) -> Self {
        Self::new_with_spawner(cap, heavy_cap, bytes_cap, |inner| {
            std::thread::Builder::new()
                .name("drop_thread".to_string())
                .spawn(move || run_drop_worker(inner))
                .map(|_| ())
        })
    }

    fn new_with_spawner<F>(cap: usize, heavy_cap: usize, bytes_cap: usize, spawn: F) -> Self
    where
        F: FnOnce(Arc<DropQueueInner>) -> std::io::Result<()>,
    {
        let inner = Arc::new(DropQueueInner {
            state: std::sync::Mutex::new(DropQueueState {
                queue: std::collections::VecDeque::with_capacity(cap),
                closed: false,
                shutdown: false,
                cap,
                heavy_in_flight: 0,
                heavy_cap,
                estimators_in_flight: 0,
                estimator_cap: heavy_cap.max(1),
                reserved_bytes: 0,
                bytes_in_flight: 0,
                bytes_cap,
            }),
            condvar: std::sync::Condvar::new(),
        });
        if spawn(Arc::clone(&inner)).is_err() {
            // Mark closed/shutdown without invoking any external tracing subscriber inside
            // `DROP_QUEUE`'s `OnceLock` initialization (avoiding any reentrant init deadlock).
            let mut state = inner.state.lock().unwrap_or_else(|e| e.into_inner());
            state.closed = true;
            state.shutdown = true;
        }
        Self { inner }
    }

    #[cfg(test)]
    fn heavy_in_flight(&self) -> usize {
        self.inner
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .heavy_in_flight
    }

    #[cfg(test)]
    fn bytes_in_flight(&self) -> usize {
        self.inner
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .bytes_in_flight
    }

    #[cfg(test)]
    fn is_closed(&self) -> bool {
        self.inner
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .closed
    }

    #[cfg(test)]
    #[inline]
    fn enqueue_light_payload(&self, payload: DeferredDropPayload, charge: usize) {
        let mut state = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
        if state.closed || state.queue.len().saturating_add(state.estimators_in_flight) >= state.cap
        {
            drop(state);
            drop(payload);
            return;
        }
        let Some(next_bytes) = state.bytes_in_flight.checked_add(charge) else {
            drop(state);
            drop(payload);
            return;
        };
        if next_bytes > state.bytes_cap {
            drop(state);
            drop(payload);
            return;
        }
        state.bytes_in_flight = next_bytes;
        state.queue.push_back(DropItem {
            payload,
            bytes: charge,
            is_heavy: false,
        });
        drop(state);
        self.inner.condvar.notify_one();
    }

    #[cfg(test)]
    #[inline]
    fn defer_with_bytes<T: Send + 'static>(&self, val: T, heap_bytes: usize) {
        let charge = ethrex_vm::backends::alloc_size_bound(core::mem::size_of::<T>())
            .saturating_add(heap_bytes);
        self.enqueue_light_payload(DeferredDropPayload::Test(Box::new(val)), charge);
    }

    #[inline]
    fn defer_estimated_payload<T, F, M>(
        &self,
        val: T,
        box_overhead: usize,
        is_heavy: bool,
        estimate_heap_bytes_bounded: F,
        wrap: M,
    ) where
        F: FnOnce(&T, usize) -> Option<usize>,
        M: FnOnce(T) -> DeferredDropPayload,
    {
        let (remaining, guard) = {
            let mut state = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
            // Each in-flight estimator reserves a pending queue slot (`queue.len() +
            // estimators_in_flight <= cap`) so concurrent producers never walk payloads for a
            // slot another estimator is already sizing to fill.
            if state.closed
                || state.queue.len().saturating_add(state.estimators_in_flight) >= state.cap
                || state.estimators_in_flight >= state.estimator_cap
                || (is_heavy && state.heavy_in_flight >= state.heavy_cap)
            {
                drop(state);
                drop(val);
                return;
            }
            let remaining = state.bytes_cap.saturating_sub(state.bytes_in_flight);
            if box_overhead > remaining {
                drop(state);
                drop(val);
                return;
            }
            state.estimators_in_flight += 1;
            if is_heavy {
                state.heavy_in_flight += 1;
            }
            (
                remaining - box_overhead,
                EstimatorReservationGuard {
                    inner: &self.inner,
                    is_heavy,
                    reserved_bytes: 0,
                    armed: true,
                },
            )
        };
        // Compute the bounded heap estimate OFF-LOCK so concurrent drops and worker completions
        // are never blocked by cache/trie walks, and short-circuit early on over-budget.
        let Some(heap_bytes) = estimate_heap_bytes_bounded(&val, remaining) else {
            drop(guard);
            drop(val);
            return;
        };
        let charge = box_overhead.saturating_add(heap_bytes);
        {
            let mut state = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
            // Transfer the pending slot reservation out of `estimators_in_flight` under the lock
            // before admitting into `queue` (preserving `queue.len() + estimators_in_flight <= cap`).
            guard.disarm();
            state.estimators_in_flight = state.estimators_in_flight.saturating_sub(1);
            let next_bytes = state.bytes_in_flight.checked_add(charge);
            if state.closed
                || state.queue.len() >= state.cap
                || next_bytes.is_none_or(|n| n > state.bytes_cap)
            {
                if is_heavy {
                    state.heavy_in_flight = state.heavy_in_flight.saturating_sub(1);
                }
                drop(state);
                drop(val);
                return;
            }
            state.bytes_in_flight = next_bytes.unwrap_or(state.bytes_cap);
            state.queue.push_back(DropItem {
                payload: wrap(val),
                bytes: charge,
                is_heavy,
            });
            drop(state);
            self.inner.condvar.notify_one();
        }
    }

    #[cfg(test)]
    #[inline]
    fn defer_heavy_with<T: Send + 'static, F: FnOnce(&T, usize) -> Option<usize>>(
        &self,
        val: T,
        estimate_heap_bytes_bounded: F,
    ) {
        let box_overhead = ethrex_vm::backends::alloc_size_bound(core::mem::size_of::<T>());
        self.defer_estimated_payload(val, box_overhead, true, estimate_heap_bytes_bounded, |v| {
            DeferredDropPayload::Test(Box::new(v))
        });
    }

    #[cfg(test)]
    #[inline]
    fn defer_heavy_with_bytes<T: Send + 'static>(&self, val: T, heap_bytes: usize) {
        self.defer_heavy_with(val, |_, budget| {
            (heap_bytes <= budget).then_some(heap_bytes)
        });
    }

    #[inline]
    fn defer_pipeline_bundle(&self, bundle: PipelineDropBundle) {
        let box_overhead =
            ethrex_vm::backends::alloc_size_bound(core::mem::size_of::<PipelineDropBundle>());
        self.defer_estimated_payload(
            bundle,
            box_overhead,
            true,
            |bundle, budget| {
                // Fast O(1) pre-check: reject bundles whose combined backing tables plus the
                // atomic precompile-cache `used_bytes` lower bound already exceed `budget` before
                // walking any per-entry maps or warmed slots.
                let fixed_vm = bundle.vm_caches.fixed_table_bytes()?;
                let (fixed_bc, min_entries_bc) = match &bundle.block_cache_caches {
                    Some(c) => (c.fixed_table_bytes()?, c.min_entries_bytes()),
                    None => (0, 0),
                };
                let fixed_warmed = match &bundle.warmed {
                    Some(w) => w.fixed_table_bytes()?,
                    None => 0,
                };
                let fixed_total = fixed_vm.checked_add(fixed_bc)?.checked_add(fixed_warmed)?;
                let min_total = fixed_total.checked_add(min_entries_bc)?;
                if min_total > budget {
                    return None;
                }
                let mut used = fixed_total;
                let vm_entries = bundle
                    .vm_caches
                    .estimated_entries_bytes_bounded(budget - min_total)?;
                used = used.checked_add(vm_entries)?;
                if let Some(c) = &bundle.block_cache_caches {
                    let bc_entries = c.estimated_entries_bytes_bounded(budget - used)?;
                    used = used.checked_add(bc_entries)?;
                }
                if let Some(w) = &bundle.warmed {
                    let warmed_entries = w.estimated_entries_bytes_bounded(budget - used)?;
                    used = used.checked_add(warmed_entries)?;
                }
                (used <= budget).then_some(used)
            },
            |bundle| DeferredDropPayload::PipelineCaches(Box::new(bundle)),
        );
    }

    #[inline]
    fn defer_bal_synthesis_accounts(&self, accounts: Vec<(Address, H256, BalSynthesisItem)>) {
        // `Vec` is stored inline inside `DeferredDropPayload::BalSynthesisAccounts` (no extra box).
        self.defer_estimated_payload(
            accounts,
            0,
            true,
            bal_synthesis_accounts_estimated_bytes_bounded,
            DeferredDropPayload::BalSynthesisAccounts,
        );
    }

    #[inline]
    fn defer_root(&self, root: NodeRef) {
        // `NodeRef` is stored inline inside `DeferredDropPayload::TrieRoot` (no extra box).
        self.defer_estimated_payload(
            root,
            0,
            false,
            NodeRef::estimated_in_memory_bytes_bounded,
            DeferredDropPayload::TrieRoot,
        );
    }

    /// Offloads dropping an owned [`NodeRef`] whose exact in-memory heap byte size has already
    /// been computed off-lock (for example, summed in parallel across committed shard subtrees).
    /// Acquires `DROP_QUEUE` once in O(1) without re-walking the tree, falling back to inline
    /// drop if the queue is closed, full, or out of byte budget.
    #[inline]
    fn defer_root_with_bytes(&self, root: NodeRef, charge: usize) {
        let mut state = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
        if state.closed || state.queue.len().saturating_add(state.estimators_in_flight) >= state.cap
        {
            drop(state);
            drop(root);
            return;
        }
        let Some(next_bytes) = state.bytes_in_flight.checked_add(charge) else {
            drop(state);
            drop(root);
            return;
        };
        if next_bytes > state.bytes_cap {
            drop(state);
            drop(root);
            return;
        }
        state.bytes_in_flight = next_bytes;
        state.queue.push_back(DropItem {
            payload: DeferredDropPayload::TrieRoot(root),
            bytes: charge,
            is_heavy: false,
        });
        drop(state);
        self.inner.condvar.notify_one();
    }

    /// Offloads dropping an owned [`NodeRef`] whose `Branch` children already have partial
    /// precomputed byte sizes (`child_bytes[i] = Some(bytes)`), walking only the missing children
    /// off-lock so completed shard work is never redone.
    #[inline]
    fn defer_root_with_partial_child_bytes(&self, root: NodeRef, child_bytes: [Option<usize>; 16]) {
        self.defer_estimated_payload(
            root,
            0,
            false,
            move |root, budget| {
                let NodeRef::Node(node, _) = root else {
                    return Some(0);
                };
                let Node::Branch(branch) = node.as_ref() else {
                    return root.estimated_in_memory_bytes_bounded(budget);
                };
                let mut total = root.root_self_in_memory_bytes()?;
                if total > budget {
                    return None;
                }
                for b in child_bytes.into_iter().flatten() {
                    total = total.checked_add(b)?;
                    if total > budget {
                        return None;
                    }
                }
                for (choice, known) in branch.choices.iter().zip(child_bytes) {
                    if known.is_none() {
                        let b = choice.estimated_in_memory_bytes_bounded(budget - total)?;
                        total = total.checked_add(b)?;
                    }
                }
                (total <= budget).then_some(total)
            },
            DeferredDropPayload::TrieRoot,
        );
    }

    /// O(1) snapshot of the currently available byte budget if `DROP_QUEUE` is open and has a
    /// free queue slot; returns `None` when closed or count-full so bounded-quantum workers can
    /// skip pre-sizing when the queue cannot admit the item anyway.
    #[inline]
    fn available_budget_for_light(&self) -> Option<usize> {
        let state = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
        if state.closed || state.queue.len().saturating_add(state.estimators_in_flight) >= state.cap
        {
            return None;
        }
        Some(state.bytes_cap.saturating_sub(state.bytes_in_flight))
    }

    #[inline]
    fn try_defer_merkle_garbage(
        &self,
        mut item: PendingWorkerDrop,
    ) -> Result<(), (PendingWorkerDrop, DropRejectReason)> {
        let box_overhead =
            ethrex_vm::backends::alloc_size_bound(core::mem::size_of::<PendingWorkerDrop>());
        // Fast O(1) path: `Buffer`, `PrefixSet`, single-leaf/hashed `TrieNodes`, and any item
        // whose bounded size was already cached on a prior attempt never walk a trie or hold an
        // estimator slot — compute `charge` before locking and acquire `DROP_QUEUE` once.
        match item.fast_estimated_bytes() {
            PendingDropFastBytes::Exact(heap_bytes) => {
                let Some(charge) = box_overhead.checked_add(heap_bytes) else {
                    return Err((item, DropRejectReason::OverBudget));
                };
                let mut state = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
                if state.closed
                    || state.queue.len().saturating_add(state.estimators_in_flight) >= state.cap
                {
                    drop(state);
                    return Err((item, DropRejectReason::QueueFullOrClosed));
                }
                let Some(next_bytes) = state.bytes_in_flight.checked_add(charge) else {
                    drop(state);
                    return Err((item, DropRejectReason::OverBudget));
                };
                if next_bytes > state.bytes_cap {
                    drop(state);
                    return Err((item, DropRejectReason::OverBudget));
                }
                state.bytes_in_flight = next_bytes;
                state.queue.push_back(DropItem {
                    payload: DeferredDropPayload::MerkleWorkerGarbage(Box::new(item)),
                    bytes: charge,
                    is_heavy: false,
                });
                drop(state);
                self.inner.condvar.notify_one();
                return Ok(());
            }
            PendingDropFastBytes::Overflow => return Err((item, DropRejectReason::OverBudget)),
            PendingDropFastBytes::NeedsWalk => {}
        }

        // Off-lock bounded estimation path for uncached multi-node trie drops: reserve a pending
        // queue slot and an exclusive byte slice (`reserved <= bytes_cap - bytes_in_flight -
        // reserved_bytes`) under the lock so concurrent workers never collectively oversubscribe
        // the remaining byte budget with speculative walks, then drop the lock, walk once and
        // cache the result on `item`, and re-acquire solely to admit.
        let min_rejected_budget = item.rejected_over_budget();
        let (reserved, walk_budget, guard) = {
            let mut state = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
            if state.closed
                || state.queue.len().saturating_add(state.estimators_in_flight) >= state.cap
            {
                drop(state);
                return Err((item, DropRejectReason::QueueFullOrClosed));
            }
            let total_remaining = state.bytes_cap.saturating_sub(state.bytes_in_flight);
            if box_overhead > total_remaining
                || min_rejected_budget.is_some_and(|prev| total_remaining - box_overhead <= prev)
            {
                drop(state);
                return Err((item, DropRejectReason::OverBudget));
            }
            if state.estimators_in_flight >= state.estimator_cap {
                drop(state);
                return Err((item, DropRejectReason::EstimatorsBusy));
            }
            let unreserved = total_remaining.saturating_sub(state.reserved_bytes);
            let remaining_slots = state.estimator_cap - state.estimators_in_flight;
            let reserved = unreserved / remaining_slots;
            if box_overhead > reserved
                || min_rejected_budget.is_some_and(|prev| reserved - box_overhead <= prev)
            {
                let reason = if state.reserved_bytes > 0 {
                    DropRejectReason::EstimatorsBusy
                } else {
                    DropRejectReason::OverBudget
                };
                drop(state);
                return Err((item, reason));
            }
            state.estimators_in_flight += 1;
            state.reserved_bytes = state.reserved_bytes.saturating_add(reserved);
            (
                reserved,
                reserved - box_overhead,
                EstimatorReservationGuard {
                    inner: &self.inner,
                    is_heavy: false,
                    reserved_bytes: reserved,
                    armed: true,
                },
            )
        };
        let Some(heap_bytes) = item.estimate_and_cache_bytes_bounded(walk_budget) else {
            drop(guard);
            return Err((item, DropRejectReason::OverBudget));
        };
        let Some(charge) = box_overhead.checked_add(heap_bytes) else {
            drop(guard);
            return Err((item, DropRejectReason::OverBudget));
        };
        let mut state = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.disarm();
        state.estimators_in_flight = state.estimators_in_flight.saturating_sub(1);
        state.reserved_bytes = state.reserved_bytes.saturating_sub(reserved);
        let next_bytes = state.bytes_in_flight.checked_add(charge);
        if state.closed || state.queue.len() >= state.cap {
            drop(state);
            return Err((item, DropRejectReason::QueueFullOrClosed));
        }
        if next_bytes.is_none_or(|n| n > state.bytes_cap) {
            drop(state);
            return Err((item, DropRejectReason::OverBudget));
        }
        state.bytes_in_flight = next_bytes.unwrap_or(state.bytes_cap);
        state.queue.push_back(DropItem {
            payload: DeferredDropPayload::MerkleWorkerGarbage(Box::new(item)),
            bytes: charge,
            is_heavy: false,
        });
        drop(state);
        self.inner.condvar.notify_one();
        Ok(())
    }

    #[inline]
    fn defer_merkle_teardown(&self, shards: Vec<DeferredMerkleShard>) {
        if shards.is_empty() {
            return;
        }
        self.defer_estimated_payload(
            shards,
            0,
            false,
            |shards, budget| {
                let mut used = ethrex_vm::backends::alloc_size_bound(
                    shards
                        .capacity()
                        .saturating_mul(core::mem::size_of::<DeferredMerkleShard>()),
                );
                if used > budget {
                    return None;
                }
                for s in shards {
                    let b = s.estimated_bytes_bounded(budget - used)?;
                    used = used.checked_add(b)?;
                }
                (used <= budget).then_some(used)
            },
            DeferredDropPayload::MerkleTeardown,
        );
    }

    #[inline]
    fn defer_trie(&self, trie: Trie) {
        // Always release `TrieDB` synchronously on the caller's thread, even if we drop inline.
        let deferred = trie.into_nodes_for_drop();
        let overhead = ethrex_vm::backends::alloc_size_bound(core::mem::size_of::<
            ethrex_trie::DeferredTrieNodes,
        >());
        self.defer_estimated_payload(
            deferred,
            overhead,
            false,
            ethrex_trie::DeferredTrieNodes::estimated_bytes_bounded,
            |d| DeferredDropPayload::TrieNodes(Box::new(d)),
        );
    }
}

/// Background thread for dropping large pure-memory structures off the critical path.
/// Accepts only the closed [`DeferredDropPayload`] variants and drops them on a dedicated thread,
/// avoiding recursive deallocation costs (~500us for state trie roots and VM cache maps) on hot
/// paths while guaranteeing no storage/snapshot handles can enter the queue.
fn drop_queue() -> Option<&'static DropQueue> {
    static DROP_QUEUE: OnceLock<DropQueue> = OnceLock::new();
    if let Some(queue) = DROP_QUEUE.get() {
        return Some(queue);
    }
    ethrex_common::utils::try_with_unpinned_thread_affinity(|| {
        DROP_QUEUE.get_or_init(|| {
            DropQueue::new(
                DROP_QUEUE_CAP,
                MAX_PENDING_HEAVY_DROPS,
                MAX_PENDING_DROP_BYTES,
            )
        })
    })
}

/// Offloads dropping synthesized BAL accounts to `drop_queue()` subject to
/// [`MAX_PENDING_HEAVY_DROPS`], [`MAX_PENDING_DROP_BYTES`], and [`DROP_QUEUE_CAP`].
#[inline]
fn defer_drop_bal_synthesis_accounts(accounts: Vec<(Address, H256, BalSynthesisItem)>) {
    if let Some(queue) = drop_queue() {
        queue.defer_bal_synthesis_accounts(accounts);
    }
}

/// Offloads dropping an owned in-memory trie [`NodeRef`] to `drop_queue()` after bounding its
/// resident in-memory node bytes against the remaining queue budget.
#[inline]
fn defer_drop_root(root: NodeRef) {
    if let Some(queue) = drop_queue() {
        queue.defer_root(root);
    }
}

/// Drops a [`Trie`]'s backing [`ethrex_trie::TrieDB`] synchronously on the calling thread and
/// offloads only its owned in-memory nodes and path sets to `drop_queue()` if within the byte
/// budget.
#[inline]
fn defer_drop_trie(trie: Trie) {
    if let Some(queue) = drop_queue() {
        queue.defer_trie(trie);
    }
}

/// Maximum number of sealed [`PrewarmedTrieHandoff`] containers allowed in flight (reserved,
/// queued, or actively dropping) on [`HANDOFF_DROP_QUEUE`]. Dedicated from [`DROP_QUEUE`] so a
/// large handoff never crowds out VM/block cache deferred drops and accepted handoffs always have
/// a pre-reserved reclamation slot.
#[cfg(feature = "rayon")]
const MAX_PENDING_HANDOFF_DROPS: usize = 3;

#[cfg(any(feature = "rayon", test))]
enum HandoffDropItem {
    #[cfg(feature = "rayon")]
    Handoff(Arc<ethrex_storage::PrewarmedTrieHandoff>),
    #[cfg(test)]
    Test(Box<dyn Send>),
}

#[cfg(any(feature = "rayon", test))]
struct HandoffDropState {
    queue: std::collections::VecDeque<HandoffDropItem>,
    cap: usize,
    reserved: usize,
    in_flight: usize,
    closed: bool,
    shutdown: bool,
}

#[cfg(any(feature = "rayon", test))]
struct HandoffDropInner {
    state: std::sync::Mutex<HandoffDropState>,
    condvar: std::sync::Condvar,
}

#[cfg(any(feature = "rayon", test))]
struct HandoffDropQueue {
    inner: Arc<HandoffDropInner>,
}

#[cfg(any(feature = "rayon", test))]
impl Drop for HandoffDropQueue {
    fn drop(&mut self) {
        let mut state = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
        state.closed = true;
        state.shutdown = true;
        self.inner.condvar.notify_all();
    }
}

#[cfg(any(feature = "rayon", test))]
struct HandoffDropPermit {
    inner: Arc<HandoffDropInner>,
    armed: bool,
}

#[cfg(any(feature = "rayon", test))]
impl HandoffDropPermit {
    /// Enqueues `handoff` into the pre-reserved slot without blocking and without dropping inline
    /// on the calling thread.
    #[cfg(feature = "rayon")]
    fn submit(mut self, handoff: Arc<ethrex_storage::PrewarmedTrieHandoff>) {
        self.submit_item(HandoffDropItem::Handoff(handoff));
    }

    fn submit_item(&mut self, item: HandoffDropItem) {
        self.armed = false;
        let mut state = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
        state.reserved = state.reserved.saturating_sub(1);
        if state.closed {
            drop(state);
            drop(item);
            return;
        }
        state.queue.push_back(item);
        drop(state);
        self.inner.condvar.notify_one();
    }
}

#[cfg(any(feature = "rayon", test))]
impl Drop for HandoffDropPermit {
    fn drop(&mut self) {
        if self.armed {
            let mut state = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
            state.reserved = state.reserved.saturating_sub(1);
        }
    }
}

/// Owned handle to a published [`PrewarmedTrieHandoff`] paired with its pre-reserved
/// [`HandoffDropPermit`].
///
/// Because a `PublishedTrieHandoff` can only be constructed after reserving a bounded
/// reclamation slot on [`HANDOFF_DROP_QUEUE`], EVERY disposal path — mismatched parent/fork,
/// witness collection, synthesized BAL, slot overwrite, normal merkle completion, early error,
/// or stack unwind — seals the handoff and enqueues it onto the background drop thread without
/// ever blocking or running its destructor inline on the payload thread.
#[cfg(feature = "rayon")]
pub(crate) struct PublishedTrieHandoff {
    handoff: Option<Arc<ethrex_storage::PrewarmedTrieHandoff>>,
    permit: Option<HandoffDropPermit>,
}

#[cfg(feature = "rayon")]
impl PublishedTrieHandoff {
    #[inline]
    pub(crate) fn handoff(&self) -> Arc<ethrex_storage::PrewarmedTrieHandoff> {
        Arc::clone(
            self.handoff
                .as_ref()
                .expect("PublishedTrieHandoff live before Drop"),
        )
    }

    #[inline]
    pub(crate) fn seal(&self) {
        if let Some(h) = &self.handoff {
            h.seal();
        }
    }

    #[inline]
    pub(crate) fn is_empty(&self) -> bool {
        self.handoff.as_ref().is_none_or(|h| h.is_empty())
    }

    #[inline]
    pub(crate) fn parent_state_root(&self) -> Option<H256> {
        self.handoff.as_ref().map(|h| h.parent_state_root())
    }
}

#[cfg(feature = "rayon")]
impl Drop for PublishedTrieHandoff {
    fn drop(&mut self) {
        if let Some(h) = self.handoff.take() {
            h.seal();
            if h.is_empty() {
                // Empty shell has zero heap maps; drop it cheaply and release the permit right
                // away so the reclamation slot returns to the pool immediately.
                drop(h);
                drop(self.permit.take());
            } else if let Some(permit) = self.permit.take() {
                permit.submit(h);
            }
        }
    }
}

#[cfg(any(feature = "rayon", test))]
fn handoff_drop_worker_loop(inner: Arc<HandoffDropInner>) {
    loop {
        let item = {
            let mut state = inner.state.lock().unwrap_or_else(|e| e.into_inner());
            loop {
                if let Some(item) = state.queue.pop_front() {
                    state.in_flight += 1;
                    break Some(item);
                }
                if state.shutdown {
                    break None;
                }
                state = inner.condvar.wait(state).unwrap_or_else(|e| e.into_inner());
            }
        };
        let Some(item) = item else {
            return;
        };
        let disposed = match item {
            #[cfg(feature = "rayon")]
            HandoffDropItem::Handoff(h) => drop_panic_safe(h),
            #[cfg(test)]
            HandoffDropItem::Test(t) => drop_panic_safe(t),
        };
        let mut state = inner.state.lock().unwrap_or_else(|e| e.into_inner());
        state.in_flight = state.in_flight.saturating_sub(1);
        if !disposed {
            state.closed = true;
            state.shutdown = true;
        }
    }
}

#[cfg(any(feature = "rayon", test))]
impl HandoffDropQueue {
    fn new(cap: usize) -> Self {
        Self::new_with_spawner(cap, |inner| {
            std::thread::Builder::new()
                .name("handoff_drop_thread".to_string())
                .spawn(move || handoff_drop_worker_loop(inner))
        })
    }

    fn new_with_spawner<F>(cap: usize, spawn: F) -> Self
    where
        F: FnOnce(Arc<HandoffDropInner>) -> std::io::Result<std::thread::JoinHandle<()>>,
    {
        let inner = Arc::new(HandoffDropInner {
            state: std::sync::Mutex::new(HandoffDropState {
                queue: std::collections::VecDeque::with_capacity(cap),
                cap,
                reserved: 0,
                in_flight: 0,
                closed: false,
                shutdown: false,
            }),
            condvar: std::sync::Condvar::new(),
        });
        if let Err(err) = spawn(Arc::clone(&inner)) {
            warn!("Failed to spawn handoff drop thread ({err}); disabling trie handoff offload");
            let mut state = inner.state.lock().unwrap_or_else(|e| e.into_inner());
            state.closed = true;
        }
        Self { inner }
    }

    /// Reserves a guaranteed reclamation slot before constructing/publishing a handoff.
    /// Returns `None` when the bounded queue is saturated or closed so the producer skips
    /// allocating a handoff rather than risking inline teardown on the payload thread.
    fn try_reserve(&self) -> Option<HandoffDropPermit> {
        let mut state = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
        let occupied = state
            .queue
            .len()
            .saturating_add(state.in_flight)
            .saturating_add(state.reserved);
        if state.closed || occupied >= state.cap {
            return None;
        }
        state.reserved += 1;
        Some(HandoffDropPermit {
            inner: Arc::clone(&self.inner),
            armed: true,
        })
    }

    #[cfg(feature = "rayon")]
    fn try_create_published(
        &self,
        parent_state_root: H256,
        constrained_memory: bool,
    ) -> Option<PublishedTrieHandoff> {
        let permit = self.try_reserve()?;
        let handoff = Arc::new(ethrex_storage::PrewarmedTrieHandoff::for_host(
            parent_state_root,
            constrained_memory,
        ));
        Some(PublishedTrieHandoff {
            handoff: Some(handoff),
            permit: Some(permit),
        })
    }
}

#[cfg(feature = "rayon")]
fn handoff_drop_queue() -> Option<&'static HandoffDropQueue> {
    static HANDOFF_DROP_QUEUE: OnceLock<HandoffDropQueue> = OnceLock::new();
    if let Some(queue) = HANDOFF_DROP_QUEUE.get() {
        return Some(queue);
    }
    ethrex_common::utils::try_with_unpinned_thread_affinity(|| {
        HANDOFF_DROP_QUEUE.get_or_init(|| HandoffDropQueue::new(MAX_PENDING_HANDOFF_DROPS))
    })
}

#[cfg(feature = "rayon")]
pub(crate) fn try_create_published_trie_handoff(
    parent_state_root: H256,
    constrained_memory: bool,
) -> Option<PublishedTrieHandoff> {
    handoff_drop_queue()?.try_create_published(parent_state_root, constrained_memory)
}

/// Releases all backing database, snapshot, and flat-state handles held by the block pipeline
/// synchronously on the caller's thread and offloads only the owned pure-memory maps to `queue`.
fn teardown_pipeline_caches(
    mut vm: Evm,
    original_store: Arc<dyn ethrex_vm::backends::LevmDatabase>,
    block_cache: Arc<CachingDatabase>,
    warmed_owned: Option<ethrex_vm::backends::levm::WarmedTxs>,
    queue: &DropQueue,
) {
    vm.db.store = original_store;
    let vm_caches = vm.into_caches_for_drop();
    let block_cache_caches = match Arc::try_unwrap(block_cache) {
        Ok(owned) => Some(owned.into_caches_for_drop()),
        Err(shared) => {
            drop(shared);
            None
        }
    };
    queue.defer_pipeline_bundle(PipelineDropBundle {
        vm_caches,
        block_cache_caches,
        warmed: warmed_owned,
    });
}

fn bal_synthesis_accounts_estimated_bytes_bounded(
    accounts: &Vec<(Address, H256, BalSynthesisItem)>,
    budget: usize,
) -> Option<usize> {
    let mut total = ethrex_vm::backends::alloc_size_bound(
        accounts
            .capacity()
            .saturating_mul(core::mem::size_of::<(Address, H256, BalSynthesisItem)>()),
    );
    if total > budget {
        return None;
    }
    for (_, _, item) in accounts {
        total = total
            .checked_add(ethrex_vm::backends::hash_map_table_bytes::<H256, U256>(
                item.added_storage.capacity(),
            ))?
            .checked_add(
                item.code
                    .as_ref()
                    .map_or(0, ethrex_vm::backends::code_heap_bytes),
            )?;
        if total > budget {
            return None;
        }
    }
    Some(total)
}

// Result type for execute_block_pipeline
type BlockExecutionPipelineResult = (
    BlockExecutionResult,
    AccountUpdatesList,
    Option<Vec<AccountUpdate>>,
    Option<BlockAccessList>,     // produced BAL (Some on Amsterdam+ blocks)
    usize,                       // max queue length
    [Instant; 6],                // timing instants
    Option<(Instant, Instant)>,  // pure VM execution bounds (when telemetry is active)
    Option<(Duration, Instant)>, // warmer duration and completion timestamp
    u64,                         // merkleizer thread PendingTrieRoots wait (microseconds)
    Option<InternalBlockStateChanges>, // changes for the flat state cache, once the block is stored
);

type AddBlockPipelineInnerResult = (
    Option<BlockAccessList>,
    Option<ExecutionWitness>,
    Result<(), ChainError>,
    Option<DeferredBlockLogs>,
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
    reorg_in_progress: AtomicBool,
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
    /// Single bounded latest-head coalesced worker for post-FCU mempool housekeeping
    /// (`remove_stale_txs` + EIP-8141 frame-tx revalidation), keeping full-pool scans off
    /// the synchronous `engine_forkchoiceUpdated` response path.
    fcu_maintenance: FcuPoolMaintenance,
    /// Shared foreground-activity and shutdown coordinator for keys-only warm-start.
    foreground: Arc<warm_start::ForegroundCoordinator>,
    /// Single-shot handle to the dedicated keys-only warm-start OS worker thread.
    warm_start: OnceLock<warm_start::WarmStartHandle>,
    /// Builds the witnesses `--precompute-witnesses` stores, off the payload's path. `None`
    /// when witnesses are not precomputed.
    witness_worker: Option<witness::WitnessWorker>,
}

/// Compile-time flag indicating whether block/payload Prometheus telemetry is enabled.
///
/// `ethrex-rpc` checks this constant so builds without the workspace `metrics` feature keep
/// RPC-side and blockchain-side block telemetry consistently disabled.
pub const BLOCK_METRICS_ENABLED: bool = cfg!(feature = "metrics");

/// Installs lock-free `Store` persist/pending-root telemetry hooks and anchors the shared
/// monotonic boot clock and `METRICS_BLOCKS` collectors when any telemetry consumer
/// (Prometheus metrics or performance logs) is enabled. Leaves `Store` persistence
/// telemetry disabled when both consumers are off so disabled builds pay zero storage
/// clock/atomic/TLS overhead.
fn init_block_telemetry(store: &Store, perf_logs_enabled: bool) {
    let _ = ethrex_metrics::init_boot_instant();
    if perf_logs_enabled {
        store.persist_stats().enable_telemetry();
    }
    #[cfg(feature = "metrics")]
    {
        let _ = &*METRICS_BLOCKS;
        store
            .persist_stats()
            .install_hooks(ethrex_storage::PersistTelemetryHooks {
                on_block_persisted: |persist, queue_wait| {
                    let persist_ms = persist.as_secs_f64() * 1000.0;
                    let queue_wait_ms = queue_wait.as_secs_f64() * 1000.0;
                    METRICS_BLOCKS.observe_persist_completion(persist_ms, queue_wait_ms);
                },
                on_trie_root_wait: |waited| {
                    METRICS_BLOCKS.observe_persist_trie_root_wait_ms(waited.as_secs_f64() * 1000.0);
                },
            });
    }
}

/// Timing context handed from `engine_newPayload` to the block import pipeline for
/// per-block correlation without locks or heap allocations.
#[derive(Debug, Clone, Copy, Default)]
pub struct PayloadTelemetry {
    /// Whether this import originated from `engine_newPayload` (vs sync/replay pipeline).
    pub is_payload: bool,
    /// Monotonic Auth-RPC HTTP ingress timestamp (shared for restart-window consistency).
    pub ingress_at: Option<Instant>,
    /// Time spent from Auth-RPC HTTP ingress until the block was enqueued on the executor.
    pub pre_enqueue: Option<Duration>,
    /// Time spent waiting on the block executor channel before dequeue.
    pub queue_wait: Option<Duration>,
    /// Monotonic timestamp when `block_executor` dequeued the payload (covers prewarmer
    /// cancellation, parent lookup, and VM state-view setup under the `setup` phase).
    pub dequeued_at: Option<Instant>,
    /// Coherent dequeue-time persist worker snapshot captured immediately adjacent to
    /// `dequeued_at` (before queue-wait metric publication and prewarmer cancellation).
    /// `None` if the bounded seqlock retry did not observe a stable snapshot.
    pub persist_start: Option<ethrex_storage::PersistStatsSnapshot>,
    /// Thread-local wait on `PendingTrieRoots` during pre-enqueue parent-state checks.
    pub pre_enqueue_trie_wait: Duration,
}

/// Total pipeline duration threshold (ms) above which a block is always sampled in the
/// structured correlation log.
const TAIL_SAMPLE_THRESHOLD_MS: f64 = 50.0;
/// Block executor queue wait threshold (ms) above which a block is always sampled.
const QUEUE_WAIT_SAMPLE_THRESHOLD_MS: f64 = 5.0;
/// Deterministic block-number stride for periodic correlation sampling so candidate and
/// control nodes sample the exact same blocks for matched-block comparison.
const CORRELATION_SAMPLE_STRIDE: u64 = 16;

#[inline]
fn correlation_sample_reason(
    block_number: u64,
    gas_used: u64,
    total_ms: f64,
    queue_wait_ms: Option<f64>,
    persist_backlog: Option<usize>,
    trie_root_wait_ms: f64,
) -> Option<&'static str> {
    if total_ms >= TAIL_SAMPLE_THRESHOLD_MS {
        Some("tail")
    } else if persist_backlog.is_some_and(|b| b > 0) || trie_root_wait_ms > 0.0 {
        Some("persist_backlog")
    } else if queue_wait_ms.is_some_and(|ms| ms >= QUEUE_WAIT_SAMPLE_THRESHOLD_MS) {
        Some("queue_wait")
    } else if gas_used >= ethrex_metrics::GAS_TIER_HEAVY_MIN {
        Some("heavy_gas")
    } else if block_number.is_multiple_of(CORRELATION_SAMPLE_STRIDE) {
        Some("periodic")
    } else {
        None
    }
}

/// Fixed-size `Copy` correlation record emitted via [`DeferredBlockLogs::emit`] off the
/// `engine_newPayload` executor critical path.
#[derive(Clone, Copy)]
struct BlockCorrelationRecord {
    sample_reason: &'static str,
    source: ethrex_metrics::ImportSource,
    block_number: u64,
    block_hash: H256,
    parent_hash: H256,
    gas_used: u64,
    parent_gas_used: u64,
    restart_age_s: u64,
    pre_enqueue_ms: Option<f64>,
    queue_wait_ms: Option<f64>,
    persist_backlog: Option<usize>,
    persist_last_ms: Option<f64>,
    persist_queue_wait_ms: Option<f64>,
    trie_root_wait_ms: f64,
    setup_ms: f64,
    validate_ms: f64,
    exec_ms: f64,
    merkle_concurrent_ms: f64,
    merkle_drain_ms: f64,
    store_ms: f64,
    total_ms: f64,
}

fn emit_correlation_record(record: BlockCorrelationRecord) {
    let restart_window =
        ethrex_metrics::RestartWindow::from_age_secs(record.restart_age_s).as_str();
    info!(
        target: "ethrex::telemetry::block",
        sample_reason = record.sample_reason,
        source = record.source.as_str(),
        block_number = record.block_number,
        block_hash = %record.block_hash,
        parent_hash = %record.parent_hash,
        gas_used = record.gas_used,
        gas_tier = ethrex_metrics::GasTier::from_gas_used(record.gas_used).as_str(),
        parent_gas_used = record.parent_gas_used,
        parent_gas_tier = ethrex_metrics::GasTier::from_gas_used(record.parent_gas_used).as_str(),
        restart_age_s = record.restart_age_s,
        restart_window,
        pre_enqueue_ms = record.pre_enqueue_ms,
        queue_wait_ms = record.queue_wait_ms,
        persist_backlog = record.persist_backlog,
        persist_last_ms = record.persist_last_ms,
        persist_queue_wait_ms = record.persist_queue_wait_ms,
        trie_root_wait_ms = record.trie_root_wait_ms,
        setup_ms = record.setup_ms,
        validate_ms = record.validate_ms,
        exec_ms = record.exec_ms,
        merkle_concurrent_ms = record.merkle_concurrent_ms,
        merkle_drain_ms = record.merkle_drain_ms,
        store_ms = record.store_ms,
        total_ms = record.total_ms,
        "block_phase_correlation"
    );
}

#[derive(Clone, Copy)]
struct DeferredPerfLogs {
    gas_used: u64,
    gas_limit: u64,
    block_number: u64,
    block_hash: H256,
    transactions_count: usize,
    merkle_queue_length: usize,
    timings: PipelineTimings,
    correlation: Option<BlockCorrelationRecord>,
}

impl DeferredPerfLogs {
    fn emit(self) {
        Blockchain::print_add_block_pipeline_logs(
            self.gas_used,
            self.gas_limit,
            self.block_number,
            self.block_hash,
            self.transactions_count,
            self.merkle_queue_length,
            self.timings,
        );
        if let Some(record) = self.correlation {
            emit_correlation_record(record);
        }
    }
}

/// Fixed-size `Copy` performance and correlation logs returned from block import so the
/// Engine API executor can hand log emission off to [`DeferredLogWorker`] without ever
/// formatting or blocking on stdout.
#[derive(Clone, Copy)]
pub struct DeferredBlockLogs {
    perf_logs: Option<DeferredPerfLogs>,
    first_amsterdam_block: Option<(u64, H256)>,
}

impl DeferredBlockLogs {
    /// Emits the legacy block-pipeline performance log, optional sampled correlation
    /// record, and first-Amsterdam activation banner (in that exact order).
    pub fn emit(self) {
        if let Some(perf) = self.perf_logs {
            perf.emit();
        }
        if let Some((block_number, block_hash)) = self.first_amsterdam_block {
            glamsterdam::log_once(block_number, block_hash);
        }
    }
}

struct DeferredLogQueueInner {
    ring: VecDeque<(u64, DeferredPerfLogs)>,
    capacity: usize,
}

struct DeferredLogQueue {
    inner: Mutex<DeferredLogQueueInner>,
    /// Monotonic enqueue sequence assigned to both ring entries and the one-time Amsterdam
    /// banner so ordering stays exact even across forks with non-monotonic block heights.
    next_seq: AtomicU64,
    /// Single unified count of all pending + in-flight work units (queued/emitting perf logs,
    /// newly latched/emitting Amsterdam banner, and unreported/emitting drop counts). Every
    /// unit is added *before* becoming visible to the worker and subtracted *after* its
    /// emission finishes, so `outstanding_work == 0` is an exact, race-free drained check.
    outstanding_work: AtomicU64,
    started: AtomicBool,
    closed: AtomicBool,
    abandoned: AtomicBool,
    idle_notify: tokio::sync::Notify,
    exit_state: (Mutex<bool>, Condvar),
    dropped: AtomicU64,
    /// Independent lossless slot `(enqueue_seq, block_number, block_hash)` for the one-time
    /// first-Amsterdam activation banner so a full ring or momentary `try_lock` miss can
    /// never permanently suppress it or reorder it ahead of earlier queued blocks.
    amsterdam_banner: OnceLock<(u64, u64, H256)>,
    amsterdam_banner_emitted: AtomicBool,
    /// Worker thread handle used for `Thread::unpark()` wakeups. Because `park`/`unpark`
    /// retains a pending wakeup permit, a banner, drop, or drain notification can never be
    /// lost in the window between dropping `inner` and entering `std::thread::park()`.
    worker_thread: OnceLock<std::thread::Thread>,
    worker_active: AtomicBool,
}

impl DeferredLogQueue {
    #[inline]
    fn has_pending_banner(&self) -> bool {
        self.amsterdam_banner.get().is_some()
            && !self.amsterdam_banner_emitted.load(Ordering::Acquire)
    }

    #[inline]
    fn banner_precedes_seq(&self, seq: u64) -> bool {
        self.amsterdam_banner
            .get()
            .is_some_and(|&(banner_seq, _, _)| {
                banner_seq < seq && !self.amsterdam_banner_emitted.load(Ordering::Acquire)
            })
    }

    #[inline]
    fn take_pending_banner(&self) -> Option<(u64, H256)> {
        let &(_, block_number, block_hash) = self.amsterdam_banner.get()?;
        if !self.amsterdam_banner_emitted.swap(true, Ordering::AcqRel) {
            Some((block_number, block_hash))
        } else {
            None
        }
    }

    #[inline]
    fn take_ready_banner(&self, perf_seq: Option<u64>) -> Option<(u64, H256)> {
        let &(banner_seq, block_number, block_hash) = self.amsterdam_banner.get()?;
        if perf_seq.is_some_and(|seq| seq < banner_seq) {
            return None;
        }
        if !self.amsterdam_banner_emitted.swap(true, Ordering::AcqRel) {
            Some((block_number, block_hash))
        } else {
            None
        }
    }

    /// Latches the one-time Amsterdam banner on a banner-only submission, incrementing
    /// `outstanding_work` *before* publishing into `OnceLock` so the worker can never
    /// underflow `outstanding_work` and `is_drained()` never observes a false-idle window.
    /// Never calls `idle_notify.notify_waiters()` on the producer thread (using lock-free
    /// `wake_worker()` on any rare duplicate-race rollback instead).
    #[inline]
    fn latch_banner(&self, seq: u64, block_number: u64, block_hash: H256) {
        if self.amsterdam_banner.get().is_some() {
            return;
        }
        self.outstanding_work.fetch_add(1, Ordering::Release);
        if self
            .amsterdam_banner
            .set((seq, block_number, block_hash))
            .is_err()
        {
            self.outstanding_work.fetch_sub(1, Ordering::AcqRel);
        }
    }

    /// Records a dropped performance log (with an optional accompanying Amsterdam banner),
    /// reserving *all* work units in `outstanding_work` before publishing either the banner
    /// or `dropped` so the worker can never finish one and hit `outstanding_work == 0`
    /// before the other is published.
    #[inline]
    fn record_drop(&self, seq: u64, banner: Option<(u64, H256)>) {
        let want_banner = banner.is_some() && self.amsterdam_banner.get().is_none();
        let units = 1 + u64::from(want_banner);
        self.outstanding_work.fetch_add(units, Ordering::Release);
        if want_banner
            && let Some((block_number, block_hash)) = banner
            && self
                .amsterdam_banner
                .set((seq, block_number, block_hash))
                .is_err()
        {
            self.outstanding_work.fetch_sub(1, Ordering::AcqRel);
        }
        self.dropped.fetch_add(1, Ordering::Release);
    }

    /// Lock-free exact drained check over the single unified `outstanding_work` counter.
    #[inline]
    fn is_drained(&self) -> bool {
        self.outstanding_work.load(Ordering::Acquire) == 0
    }

    #[inline]
    fn wake_worker(&self) {
        if let Some(thread) = self.worker_thread.get() {
            thread.unpark();
        }
    }
}

struct DeferredLogWorkerExitGuard(Arc<DeferredLogQueue>);

impl Drop for DeferredLogWorkerExitGuard {
    fn drop(&mut self) {
        self.0.worker_active.store(false, Ordering::Release);
        {
            let mut exited = self
                .0
                .exit_state
                .0
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            *exited = true;
            self.0.exit_state.1.notify_all();
        }
        self.0.idle_notify.notify_waiters();
    }
}

/// Cloneable handle allowing production shutdown (e.g. `BoundRpc::serve`) to drain
/// accepted off-executor log records, drop warnings, and any pending activation banner up
/// to a bounded deadline without blocking a Tokio worker or acquiring the queue mutex.
#[derive(Clone)]
pub struct DeferredLogDrainHandle {
    queue: Arc<DeferredLogQueue>,
}

impl DeferredLogDrainHandle {
    /// No-op handle for tests that construct a closed worker channel without a log worker.
    pub fn noop() -> Self {
        Self {
            queue: Arc::new(DeferredLogQueue {
                inner: Mutex::new(DeferredLogQueueInner {
                    ring: VecDeque::new(),
                    capacity: 0,
                }),
                next_seq: AtomicU64::new(1),
                outstanding_work: AtomicU64::new(0),
                started: AtomicBool::new(true),
                closed: AtomicBool::new(true),
                abandoned: AtomicBool::new(false),
                idle_notify: tokio::sync::Notify::new(),
                exit_state: (Mutex::new(true), Condvar::new()),
                dropped: AtomicU64::new(0),
                amsterdam_banner: OnceLock::new(),
                amsterdam_banner_emitted: AtomicBool::new(false),
                worker_thread: OnceLock::new(),
                worker_active: AtomicBool::new(false),
            }),
        }
    }

    /// Waits up to `timeout` for all accepted log records, drop warnings, and any pending
    /// Amsterdam banner to finish emitting. Returns `true` if the worker reached idle before
    /// the deadline, or `false` if output remained stalled past `timeout`.
    pub async fn drain_bounded(&self, timeout: Duration) -> bool {
        self.drain_until(Instant::now() + timeout).await
    }

    /// Waits until `deadline` for all accepted log records, drop warnings, and any pending
    /// Amsterdam banner to finish emitting on the background logger thread. Uses only atomic
    /// reads and `tokio::sync::Notify` — never acquires `inner`, never spawns a blocking
    /// task, never performs stdout I/O, and always returns by `deadline`.
    pub async fn drain_until(&self, deadline: Instant) -> bool {
        if self.queue.is_drained() {
            return true;
        }
        if !self.queue.worker_active.load(Ordering::Acquire) {
            return self.queue.is_drained();
        }
        // `unpark()` retains a wakeup permit, so even if the worker is between dropping
        // `inner` and entering `std::thread::park()`, it will immediately wake and inspect
        // `ring`, `amsterdam_banner`, and `dropped`.
        self.queue.wake_worker();
        let tokio_deadline = tokio::time::Instant::from_std(deadline);
        loop {
            let notified = self.queue.idle_notify.notified();
            tokio::pin!(notified);
            // Register waiter before re-checking atomic idle state so no notification can be
            // missed between `is_drained()` and `.await`.
            notified.as_mut().enable();
            if self.queue.is_drained() {
                return true;
            }
            if !self.queue.worker_active.load(Ordering::Acquire) {
                return self.queue.is_drained();
            }
            if Instant::now() >= deadline {
                let drained = self.queue.is_drained();
                if !drained {
                    self.queue.abandoned.store(true, Ordering::Release);
                }
                return drained;
            }
            self.queue.wake_worker();
            if tokio::time::timeout_at(tokio_deadline, notified)
                .await
                .is_err()
            {
                let drained = self.queue.is_drained();
                if !drained {
                    self.queue.abandoned.store(true, Ordering::Release);
                }
                return drained;
            }
        }
    }
}

/// Bounded, non-blocking off-executor log worker for [`DeferredBlockLogs`].
///
/// The producer (`block_executor`) uses `Mutex::try_lock()` into a preallocated `VecDeque`
/// and `Thread::unpark()` wakeups so enqueue never spins, never allocates, never loses a
/// wakeup permit, and never blocks behind a slow stdout consumer; if the worker is
/// momentarily popping or the ring is full, performance/correlation logs are dropped and
/// counted instead of stalling the next queued `engine_newPayload`, while the one-time
/// Amsterdam activation banner is latched in an independent `OnceLock` slot ordered by
/// monotonic enqueue sequence so it cannot be permanently suppressed or overtake earlier
/// entries even across forks. Dropping the worker signals shutdown and performs a bounded
/// wait before detaching so a stalled log sink can never hang `block_executor` exit;
/// production shutdown also awaits [`DeferredLogDrainHandle::drain_until`].
pub struct DeferredLogWorker {
    queue: Arc<DeferredLogQueue>,
    drop_join_timeout: Duration,
}

impl DeferredLogWorker {
    /// Default preallocated ring capacity for off-executor block log emission.
    pub const DEFAULT_CAPACITY: usize = 256;
    /// Maximum time `Drop` waits for the logger thread to exit before detaching it so a
    /// permanently stalled log sink cannot hang `block_executor` teardown.
    const DEFAULT_DROP_JOIN_TIMEOUT: Duration = Duration::from_secs(2);

    /// Spawns the background log worker with a preallocated `capacity`-slot ring.
    pub fn spawn(capacity: usize) -> std::io::Result<Self> {
        Self::spawn_with_emitters(
            capacity,
            Self::DEFAULT_DROP_JOIN_TIMEOUT,
            DeferredPerfLogs::emit,
            glamsterdam::log_once,
            |dropped| {
                warn!(
                    target: "ethrex::telemetry::block",
                    dropped_logs = dropped,
                    "Dropped deferred block telemetry logs while logger queue was full or busy"
                );
            },
            #[cfg(test)]
            None,
            #[cfg(test)]
            None,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn spawn_with_emitters<FPerf, FBanner, FDropped>(
        capacity: usize,
        drop_join_timeout: Duration,
        emit_perf: FPerf,
        emit_banner: FBanner,
        emit_dropped: FDropped,
        #[cfg(test)] before_park_hook: Option<Box<dyn Fn() + Send + 'static>>,
        #[cfg(test)] on_idle_lock_hook: Option<Box<dyn Fn() + Send + 'static>>,
    ) -> std::io::Result<Self>
    where
        FPerf: Fn(DeferredPerfLogs) + Send + 'static,
        FBanner: Fn(u64, H256) + Send + 'static,
        FDropped: Fn(u64) + Send + 'static,
    {
        let queue = Arc::new(DeferredLogQueue {
            inner: Mutex::new(DeferredLogQueueInner {
                ring: VecDeque::with_capacity(capacity),
                capacity,
            }),
            next_seq: AtomicU64::new(1),
            outstanding_work: AtomicU64::new(0),
            started: AtomicBool::new(false),
            closed: AtomicBool::new(false),
            abandoned: AtomicBool::new(false),
            idle_notify: tokio::sync::Notify::new(),
            exit_state: (Mutex::new(false), Condvar::new()),
            dropped: AtomicU64::new(0),
            amsterdam_banner: OnceLock::new(),
            amsterdam_banner_emitted: AtomicBool::new(false),
            worker_thread: OnceLock::new(),
            worker_active: AtomicBool::new(true),
        });
        let bg_queue = Arc::clone(&queue);
        let handle = std::thread::Builder::new()
            .name("block_telemetry_logger".to_string())
            .spawn(move || {
                let _exit_guard = DeferredLogWorkerExitGuard(Arc::clone(&bg_queue));
                let _ = bg_queue.worker_thread.set(std::thread::current());
                loop {
                    let (next_perf, next_banner, dropped) = {
                        let mut guard = bg_queue.inner.lock().unwrap_or_else(|e| e.into_inner());
                        let has_ring = !guard.ring.is_empty();
                        let banner_first = guard
                            .ring
                            .front()
                            .is_some_and(|&(front_seq, _)| bg_queue.banner_precedes_seq(front_seq));
                        let has_banner = bg_queue.has_pending_banner();
                        let has_dropped = bg_queue.dropped.load(Ordering::Acquire) > 0;

                        if has_ring || has_banner || has_dropped {
                            let (perf, banner) = if banner_first {
                                (None, bg_queue.take_pending_banner())
                            } else {
                                let perf = guard.ring.pop_front();
                                let banner =
                                    bg_queue.take_ready_banner(perf.as_ref().map(|(seq, _)| *seq));
                                (perf.map(|(_, p)| p), banner)
                            };
                            let dropped = if has_dropped {
                                bg_queue.dropped.swap(0, Ordering::AcqRel)
                            } else {
                                0
                            };
                            (perf, banner, dropped)
                        } else {
                            #[cfg(test)]
                            if let Some(hook) = &on_idle_lock_hook {
                                hook();
                            }
                            let closed = bg_queue.closed.load(Ordering::Acquire);
                            drop(guard);
                            bg_queue.started.store(true, Ordering::Release);
                            bg_queue.idle_notify.notify_waiters();
                            if closed {
                                break;
                            }
                            (None, None, 0)
                        }
                    };
                    if next_perf.is_none() && next_banner.is_none() && dropped == 0 {
                        #[cfg(test)]
                        if let Some(hook) = &before_park_hook {
                            hook();
                        }
                        std::thread::park();
                        continue;
                    }
                    let completed =
                        dropped + u64::from(next_perf.is_some()) + u64::from(next_banner.is_some());
                    if dropped > 0 {
                        emit_dropped(dropped);
                    }
                    if let Some(perf) = next_perf {
                        emit_perf(perf);
                    }
                    if let Some((block_number, block_hash)) = next_banner {
                        emit_banner(block_number, block_hash);
                    }
                    if bg_queue
                        .outstanding_work
                        .fetch_sub(completed, Ordering::AcqRel)
                        == completed
                    {
                        bg_queue.idle_notify.notify_waiters();
                    }
                }
            })?;
        let _ = queue.worker_thread.set(handle.thread().clone());
        // Detach `handle` immediately: `Drop` synchronizes on `exit_state` with a strict
        // deadline and never calls untimed `JoinHandle::join()` (which can block indefinitely
        // on stalled post-closure thread-local destructors).
        drop(handle);
        Ok(Self {
            queue,
            drop_join_timeout,
        })
    }

    /// Returns a cloneable drain handle for bounded shutdown draining.
    pub fn drain_handle(&self) -> DeferredLogDrainHandle {
        DeferredLogDrainHandle {
            queue: Arc::clone(&self.queue),
        }
    }

    /// Non-blocking, zero-spin, zero-allocation handoff to the background log worker.
    ///
    /// Assigns a monotonic enqueue sequence to every non-empty payload so the one-time
    /// Amsterdam activation banner preserves exact submission order even across forks with
    /// non-monotonic block heights. When `perf_logs` is accepted into the ring, any
    /// accompanying banner is latched under the same `inner` lock *after* pushing
    /// `perf_logs`, guaranteeing the activation block's performance log prints before its
    /// banner. On full-ring or busy-lock drops, the drop counter is incremented, any banner
    /// is latched in its independent lossless slot, and the worker is woken via
    /// `Thread::unpark()` so even a final drop right before idle is reported.
    #[inline]
    pub fn try_enqueue(&self, logs: DeferredBlockLogs) -> bool {
        if logs.perf_logs.is_none() && logs.first_amsterdam_block.is_none() {
            return false;
        }
        let seq = self.queue.next_seq.fetch_add(1, Ordering::Relaxed);
        let Some(perf) = logs.perf_logs else {
            if let Some((block_number, block_hash)) = logs.first_amsterdam_block {
                self.queue.latch_banner(seq, block_number, block_hash);
                self.queue.wake_worker();
                return true;
            }
            return false;
        };
        match self.queue.inner.try_lock() {
            Ok(mut guard) => {
                if self.queue.closed.load(Ordering::Acquire) || guard.ring.len() >= guard.capacity {
                    self.queue.record_drop(seq, logs.first_amsterdam_block);
                    drop(guard);
                    self.queue.wake_worker();
                    false
                } else {
                    let want_banner = logs.first_amsterdam_block.is_some()
                        && self.queue.amsterdam_banner.get().is_none();
                    let units = 1 + u64::from(want_banner);
                    self.queue
                        .outstanding_work
                        .fetch_add(units, Ordering::Release);
                    guard.ring.push_back((seq, perf));
                    if want_banner
                        && let Some((block_number, block_hash)) = logs.first_amsterdam_block
                        && self
                            .queue
                            .amsterdam_banner
                            .set((seq, block_number, block_hash))
                            .is_err()
                    {
                        self.queue.outstanding_work.fetch_sub(1, Ordering::AcqRel);
                    }
                    drop(guard);
                    self.queue.wake_worker();
                    true
                }
            }
            Err(_) => {
                self.queue.record_drop(seq, logs.first_amsterdam_block);
                self.queue.wake_worker();
                false
            }
        }
    }
}

impl Drop for DeferredLogWorker {
    fn drop(&mut self) {
        self.queue.closed.store(true, Ordering::Release);
        self.queue.wake_worker();
        if self.queue.abandoned.load(Ordering::Acquire) {
            // Shutdown drain already timed out on a stalled log sink; skip waiting so
            // `block_executor` does not block a second time on teardown.
            return;
        }
        let deadline = Instant::now() + self.drop_join_timeout;
        let mut guard = self
            .queue
            .exit_state
            .0
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        while !*guard {
            let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                break;
            };
            let (g, wait_res) = self
                .queue
                .exit_state
                .1
                .wait_timeout(guard, remaining)
                .unwrap_or_else(|e| e.into_inner());
            guard = g;
            if wait_res.timed_out() {
                break;
            }
        }
    }
}

#[derive(Clone, Copy)]
struct PipelineTimings {
    setup_ms: f64,
    validate_ms: f64,
    exec_ms: f64,
    merkle_concurrent_ms: f64,
    merkle_drain_ms: f64,
    #[cfg(feature = "metrics")]
    merkle_total_ms: f64,
    overlap_pct: f64,
    store_ms: f64,
    warmer_ms: f64,
    warmer_early_ms: f64,
    merkle_start_delay_ms: f64,
    total_ms: f64,
    throughput: f64,
}

impl PipelineTimings {
    #[inline]
    fn from_instants(
        gas_used: u64,
        setup_start: Instant,
        warmer_timing: Option<(Duration, Instant)>,
        [
            start_instant,
            block_validated_instant,
            exec_merkle_start,
            exec_start_instant,
            vm_exec_end_instant,
            merkle_start_instant,
            exec_end_instant,
            merkle_end_instant,
            stored_instant,
        ]: [Instant; 9],
    ) -> Self {
        let setup_ms = start_instant
            .saturating_duration_since(setup_start)
            .as_secs_f64()
            * 1000.0;
        let total_ms = stored_instant
            .saturating_duration_since(setup_start)
            .as_secs_f64()
            * 1000.0;
        let throughput = if total_ms > 0.0 {
            (gas_used as f64 / 1e9) / (total_ms / 1000.0)
        } else {
            0.0
        };
        let validate_ms = block_validated_instant
            .saturating_duration_since(start_instant)
            .as_secs_f64()
            * 1000.0;
        let exec_ms = exec_end_instant
            .saturating_duration_since(exec_merkle_start)
            .as_secs_f64()
            * 1000.0;
        // Pure merkle drain ends at `merkle_end_instant` (excluding warmer join/cleanup).
        let merkle_drain_ms = merkle_end_instant
            .saturating_duration_since(exec_end_instant)
            .as_secs_f64()
            * 1000.0;
        // Post-exec/merkle finalization (warmer join/cleanup, witness/BAL encode, storage).
        let post_exec_merkle_end = exec_end_instant.max(merkle_end_instant);
        let store_ms = stored_instant
            .saturating_duration_since(post_exec_merkle_end)
            .as_secs_f64()
            * 1000.0;
        // Measure merkleizer wall-clock lifetime from `merkle_start_instant` and wall-clock
        // overlap as the intersection of `[exec_start_instant, vm_exec_end_instant]` (pure VM
        // execution) with `[merkle_start_instant, merkle_end_instant]` (which on the streaming
        // path includes time waiting for streamed updates, matching `merkle_concurrent_ms` /
        // `merkle_overlap_pct` help text). Neither pre-start BAL prefetch nor post-VM
        // receipt/BAL checks inflate VM overlap.
        let actual_merkle_ms = merkle_end_instant
            .saturating_duration_since(merkle_start_instant)
            .as_secs_f64()
            * 1000.0;
        #[cfg(feature = "metrics")]
        let merkle_total_ms = actual_merkle_ms;
        let overlap_start = merkle_start_instant.max(exec_start_instant);
        let overlap_end = merkle_end_instant.min(vm_exec_end_instant);
        let merkle_concurrent_ms = overlap_end
            .saturating_duration_since(overlap_start)
            .as_secs_f64()
            * 1000.0;
        let overlap_pct = if actual_merkle_ms > 0.0 {
            (merkle_concurrent_ms / actual_merkle_ms) * 100.0
        } else {
            0.0
        };
        // Compare warmer completion directly against `exec_end_instant` so differing start
        // instants never misclassify a late warmer as early.
        let (warmer_ms, warmer_early_ms) = match warmer_timing {
            Some((dur, warmer_end)) => {
                let early_ms = if exec_end_instant >= warmer_end {
                    exec_end_instant.duration_since(warmer_end).as_secs_f64() * 1000.0
                } else {
                    -(warmer_end.duration_since(exec_end_instant).as_secs_f64() * 1000.0)
                };
                (dur.as_secs_f64() * 1000.0, early_ms)
            }
            None => (0.0, 0.0),
        };
        let merkle_start_delay_ms = merkle_start_instant
            .saturating_duration_since(exec_merkle_start)
            .as_secs_f64()
            * 1000.0;
        Self {
            setup_ms,
            validate_ms,
            exec_ms,
            merkle_concurrent_ms,
            merkle_drain_ms,
            #[cfg(feature = "metrics")]
            merkle_total_ms,
            overlap_pct,
            store_ms,
            warmer_ms,
            warmer_early_ms,
            merkle_start_delay_ms,
            total_ms,
            throughput,
        }
    }
}

#[derive(Default)]
struct FcuMaintenanceState {
    generation: u64,
    pending: Option<(u64, FcuMaintenanceWork)>,
    running: bool,
}

/// The new head a post-FCU mempool housekeeping pass runs for.
struct ValidatedTxHeadContext {
    header_no: BlockNumber,
    header: BlockHeader,
    chain_id: u64,
    is_frame_tx: bool,
    tx_cost: U256,
}

struct PendingFramePaymasterCheck {
    paymaster: Address,
    code_is_canonical: bool,
    max_cost: U256,
    is_fee_bump_replacement: bool,
}

pub(crate) enum FcuMaintenanceWork {
    /// The head block, whose transactions the FCU already removed from the pool.
    Block(Box<Block>),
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
struct FcuPoolMaintenance {
    eviction_lock: std::sync::Mutex<()>,
    state: std::sync::Mutex<FcuMaintenanceState>,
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
    storage: Store,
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
#[derive(Default)]
struct SpeculativeTrieBatchState {
    /// Seeded: contracts control raw storage slot keys.
    seen_slots: SeededHashSet<(Address, H256)>,
    seen_accounts: SeededHashSet<Address>,
    pending_slots: Vec<(Address, H256)>,
    pending_accounts: Vec<Address>,
    flush_requested: bool,
    worker_scheduled: bool,
}

#[cfg(feature = "rayon")]
impl SpeculativeTrieBatchState {
    fn has_ready_batch(&self) -> bool {
        if self.pending_slots.is_empty() && self.pending_accounts.is_empty() {
            return false;
        }
        self.flush_requested
            || self.pending_slots.len() >= SPECULATIVE_TRIE_CHUNK_SLOTS
            || self.pending_accounts.len() >= SPECULATIVE_TRIE_CHUNK_ACCOUNTS
    }

    /// Explicitly discards unscheduled pending keys and releases their deduplication claims so
    /// queue-capacity rejection or worker unwind never strands pending flushes or leaks budget.
    fn discard_pending(&mut self, budget: &SpeculativeTrieBatchBudget) {
        for slot in self.pending_slots.drain(..) {
            self.seen_slots.remove(&slot);
        }
        for account in self.pending_accounts.drain(..) {
            self.seen_accounts.remove(&account);
        }
        self.flush_requested = false;
        self.worker_scheduled = false;
        budget.sync_from_seen(self.seen_slots.len(), self.seen_accounts.len());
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
            Ordering::Relaxed,
        );
        self.remaining_accounts.store(
            MAX_SPECULATIVE_TRIE_ACCOUNTS.saturating_sub(seen_accounts),
            Ordering::Relaxed,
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
    storage: Store,
    trie_warm_done: Arc<AtomicBool>,
}

#[cfg(feature = "rayon")]
impl SpeculativeTrieBatch {
    fn new(storage: Store, trie_warm_done: Arc<AtomicBool>) -> Self {
        Self {
            state: Arc::new(std::sync::Mutex::new(SpeculativeTrieBatchState::default())),
            budget: Arc::new(SpeculativeTrieBatchBudget::new()),
            storage,
            trie_warm_done,
        }
    }

    fn record(&self, slots: Vec<(Address, H256)>, accounts: Vec<Address>) {
        self.record_inner(slots, accounts, false);
    }

    /// Deduplicates, caps, and immediately dispatches unwarmed trie keys from prewarm-seeded
    /// transactions using the in-block `3..=8` depth bounds for both storage and account tries
    /// (keeping full `0..=8` shallow-storage probing exclusively in the 12s idle-slot prewarmer).
    fn record_and_flush_seeded(&self, slots: Vec<(Address, H256)>, accounts: Vec<Address>) {
        self.record_inner(slots, accounts, true);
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
            for slot in slots {
                if state.seen_slots.len() >= MAX_SPECULATIVE_TRIE_SLOTS {
                    break;
                }
                if state.seen_slots.insert(slot) {
                    state.pending_slots.push(slot);
                }
            }
            for account in accounts {
                if state.seen_accounts.len() >= MAX_SPECULATIVE_TRIE_ACCOUNTS {
                    break;
                }
                if state.seen_accounts.insert(account) {
                    state.pending_accounts.push(account);
                }
            }
            self.budget
                .sync_from_seen(state.seen_slots.len(), state.seen_accounts.len());
            if force_flush
                && (!state.pending_slots.is_empty() || !state.pending_accounts.is_empty())
            {
                state.flush_requested = true;
            }
            if !state.worker_scheduled && state.has_ready_batch() {
                state.worker_scheduled = true;
                true
            } else {
                false
            }
        };
        if spawn_dispatcher {
            self.spawn_dispatcher();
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
            if state.pending_slots.is_empty() && state.pending_accounts.is_empty() {
                return;
            }
            state.flush_requested = true;
            if !state.worker_scheduled {
                state.worker_scheduled = true;
                true
            } else {
                false
            }
        };
        if spawn_dispatcher {
            self.spawn_dispatcher();
        }
    }

    /// Spawns the single bounded dispatcher loop on `warm-bg` (with bounded retry-lane admission
    /// if the primary best-effort queue is temporarily saturated). Pending keys remain owned by
    /// `self.state` until popped by the dispatcher, avoiding concurrent flush/reinsertion races
    /// and coalescing concurrent producers into single sorted parallel `shard-read` sweeps.
    fn spawn_dispatcher(&self) {
        let shared = Arc::clone(&self.state);
        let shared_fallback = Arc::clone(&self.state);
        let budget = Arc::clone(&self.budget);
        let storage = self.storage.clone();
        let trie_warm_done = Arc::clone(&self.trie_warm_done);
        let expired = Arc::clone(&self.trie_warm_done);
        let enqueued =
            ethrex_vm::backends::levm::spawn_warm_io_expiring_retriable(expired, move || {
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
                            state.discard_pending(&self.budget);
                        }
                    }
                }
                let mut guard = ResetWorkerGuard {
                    shared: Arc::clone(&shared),
                    budget: Arc::clone(&budget),
                    active: true,
                };
                loop {
                    if trie_warm_done.load(Ordering::Acquire) {
                        if let Ok(mut state) = shared.lock() {
                            state.pending_slots.clear();
                            state.pending_accounts.clear();
                            state.flush_requested = false;
                            state.worker_scheduled = false;
                            guard.active = false;
                        }
                        return;
                    }
                    let (flush_slots, flush_accounts) = {
                        let Ok(mut state) = shared.lock() else {
                            return;
                        };
                        if !state.has_ready_batch() {
                            state.worker_scheduled = false;
                            guard.active = false;
                            return;
                        }
                        state.flush_requested = false;
                        (
                            std::mem::take(&mut state.pending_slots),
                            std::mem::take(&mut state.pending_accounts),
                        )
                    };
                    let _ = storage.prefetch_trie_nodes_with_depth_ranges(
                        &flush_slots,
                        &flush_accounts,
                        SPECULATIVE_TRIE_PREFETCH_MIN_DEPTH..=SPECULATIVE_TRIE_PREFETCH_MAX_DEPTH,
                        SPECULATIVE_TRIE_PREFETCH_MIN_DEPTH..=SPECULATIVE_TRIE_PREFETCH_MAX_DEPTH,
                        Some(&trie_warm_done),
                    );
                }
            });
        if !enqueued && let Ok(mut state) = shared_fallback.lock() {
            state.discard_pending(&self.budget);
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
    /// Parent state root the cache and decoded trie handoff were built on.
    #[cfg(feature = "rayon")]
    pub(crate) parent_state_root: H256,
    /// Fork the cache was warmed under.
    pub(crate) fork: Fork,
    /// Unix timestamp (seconds) after which a non-matching entry is considered stale and
    /// evicted off-lock so pinned RocksDB snapshots cannot leak across skipped/reorged slots.
    #[cfg_attr(not(feature = "rayon"), allow(dead_code))]
    pub(crate) deadline_unix: u64,
    pub(crate) cache: Arc<CachingDatabase>,
    /// The flat state view the prewarmer attached to `cache`, if any.
    pub(crate) flat_view: Option<Arc<FlatStateView>>,
    /// Trie-layer disk commit generation captured before `cache` served any reads, so
    /// merkleization only trusts live-read cache hits when no disk commit overlapped.
    pub(crate) commit_generation: u64,
    #[cfg(feature = "rayon")]
    pub(crate) prewarmed_txs: Arc<ethrex_vm::backends::levm::PrewarmedTxMap>,
    #[cfg(feature = "rayon")]
    pub(crate) prewarmed_trie_nodes: Option<PublishedTrieHandoff>,
}

impl PrewarmedCache {
    /// Consumes the published entry if its `(parent_hash, fork)` matches the incoming block.
    ///
    /// A non-matching entry whose slot deadline has not yet passed is preserved (so a side-branch
    /// or reorg block does not discard a live canonical prewarm cache), whereas a non-matching
    /// expired entry is evicted and dropped strictly outside the mutex so pinned RocksDB
    /// snapshots cannot be retained indefinitely.
    pub(crate) fn take_matching_or_evict_expired(
        &self,
        parent_hash: H256,
        fork: Fork,
        now_unix: u64,
    ) -> Option<PrewarmedEntry> {
        let mut expired: Option<PrewarmedEntry> = None;
        let matched = self.0.lock().ok().and_then(|mut slot| {
            let entry = slot.as_ref()?;
            if entry.parent_hash == parent_hash && entry.fork == fork {
                slot.take()
            } else if now_unix >= entry.deadline_unix {
                expired = slot.take();
                None
            } else {
                None
            }
        });
        // Drop any expired entry (and its pinned RocksDB snapshot) strictly outside the lock.
        drop(expired);
        matched
    }

    /// Evicts any published entry whose handoff lifetime has elapsed, dropping it (and its pinned
    /// RocksDB snapshot) strictly outside the mutex. Used by the idle prewarmer worker so
    /// snapshots cannot stay pinned indefinitely if block imports pause or collect witnesses.
    #[cfg(feature = "rayon")]
    pub(crate) fn evict_expired(&self, now_unix: u64, grace_secs: u64) {
        let expired = self.0.lock().ok().and_then(|mut slot| {
            let is_expired = slot
                .as_ref()
                .is_some_and(|entry| now_unix >= entry.deadline_unix.saturating_add(grace_secs));
            if is_expired { slot.take() } else { None }
        });
        drop(expired);
    }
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
    /// Pre-chunked `(slot_key, value)` slice (`<= STREAM_ROUTING_SLOT_QUANTUM`) used when a
    /// `Shared` flat-cache batch contains a large account so the merkle worker never copies or
    /// scans more than one routing quantum per claim.
    Chunk(Vec<(H256, U256)>),
    Shared {
        batch: Arc<[AccountUpdate]>,
        index: usize,
    },
}

impl ProcessAccountStorage {
    fn is_empty(&self) -> bool {
        self.len() == 0
    }

    fn len(&self) -> usize {
        match self {
            Self::Empty => 0,
            Self::Owned(map) => map.len(),
            Self::Chunk(slots) => slots.len(),
            Self::Shared { batch, index } => batch
                .get(*index)
                .map_or(0, |update| update.added_storage.len()),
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
    // From main thread (broadcast to all shards)
    FinishRouting,
    CollectState,
    // Cross-shard storage messages (routed by storage key bucket)
    MerklizeStorage {
        prefix: H256,
        key: H256,
        value: U256,
        storage_root: H256,
    },
    MerklizeStorageBatch {
        prefix: H256,
        storage_root: H256,
        slots: Vec<(H256, U256)>,
    },
    DeleteStorage(H256),
    // Cross-shard storage results (routed by account bucket)
    StorageShard {
        prefix: H256,
        index: u8,
        subroot: Box<BranchNode>,
        node_chunks: std::collections::LinkedList<Vec<TrieNode>>,
    },
    #[cfg(test)]
    TestPanicWithDroppingPayload,
}

/// Chunked storage-trie node output kept in bounded segments until coordinator flattening so
/// neither incremental commits nor `StorageShard` reassembly relocates or copies a growing
/// `Vec<TrieNode>` on a worker thread.
struct StorageNodeChunks(std::collections::LinkedList<Vec<TrieNode>>);

impl StorageNodeChunks {
    fn into_vec(self) -> Vec<TrieNode> {
        let mut chunks = self.0;
        if chunks.len() == 1 {
            return chunks.pop_front().expect("single chunk");
        }
        let total: usize = chunks.iter().map(Vec::len).sum();
        let mut out = Vec::with_capacity(total);
        for chunk in chunks {
            out.extend(chunk);
        }
        out
    }
}

/// Fixed-chunk append-only list (`LinkedList<Vec<T>>`, chunk cap `INBOX_SEGMENT_CAP`) guaranteeing
/// strictly O(1) worst-case `push` with zero backlog relocation on growth; flattened on the
/// coordinator.
struct SegmentedList<T> {
    chunks: std::collections::LinkedList<Vec<T>>,
    len: usize,
}

impl<T> Default for SegmentedList<T> {
    fn default() -> Self {
        Self {
            chunks: std::collections::LinkedList::new(),
            len: 0,
        }
    }
}

impl<T> SegmentedList<T> {
    #[inline]
    fn len(&self) -> usize {
        self.len
    }

    #[inline]
    fn push(&mut self, item: T) {
        let needs_new = self
            .chunks
            .back()
            .is_none_or(|c| c.len() >= INBOX_SEGMENT_CAP);
        if needs_new {
            self.chunks.push_back(Vec::with_capacity(INBOX_SEGMENT_CAP));
        }
        self.chunks
            .back_mut()
            .expect("chunk just pushed")
            .push(item);
        self.len += 1;
    }

    fn into_iter_flat(self) -> impl Iterator<Item = T> {
        self.chunks.into_iter().flatten()
    }
}

struct CollectedStateMsg {
    index: u8,
    subroot: Box<BranchNode>,
    /// Precomputed exact in-memory heap byte size of `subroot.choices[index]`, calculated in
    /// parallel on the shard worker so the coordinator can enqueue the assembled state-trie root
    /// onto `DROP_QUEUE` in O(1) without serially re-walking all 16 subtrees.
    subroot_bytes: Option<usize>,
    state_node_chunks: std::collections::LinkedList<Vec<TrieNode>>,
    storage_nodes: SegmentedList<(H256, StorageNodeChunks)>,
    /// `(hashed address, storage root)` of every account whose storage this worker resolved,
    /// the root it wrote into the account's state trie leaf.
    storage_roots: SegmentedList<(H256, H256)>,
    /// `(hashed address, parent storage root)` of every account this worker removed or whose
    /// storage it cleared, captured from the parent state trie before overwriting it.
    prior_storage_roots: SegmentedList<(H256, H256)>,
    /// `(hashed address, parent code hash)` for accounts whose code changed or carried a code
    /// payload, captured once from the worker's existing parent state-trie read so `code_updates`
    /// can omit bytecodes that round-tripped back to their parent hash without extra DB lookups.
    prior_code_hashes: std::collections::BTreeMap<H256, H256>,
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
    node_chunks: std::collections::LinkedList<Vec<TrieNode>>,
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

impl Blockchain {
    fn host_merkle_pool_threads() -> usize {
        ethrex_common::utils::effective_fast_cpus().clamp(1, 16)
    }

    fn build_merkle_pool_inner(
        num_threads: usize,
        register_batched_reads: bool,
    ) -> Arc<rayon::ThreadPool> {
        let num_threads = num_threads.clamp(1, 16);
        let mut builder = rayon::ThreadPoolBuilder::new()
            .num_threads(num_threads)
            .thread_name(|i| format!("merkle-worker-{i}"));
        if register_batched_reads {
            builder = builder.start_handler(|_| {
                ethrex_storage::read_batches_on_this_thread();
            });
        }
        Arc::new(
            builder
                .build()
                .expect("Failed to create merkle thread pool"),
        )
    }

    /// Build a fresh host-sized merkleization pool (`min(effective_fast_cpus(), 16)` threads).
    ///
    /// The 16 logical nibble shards are multiplexed onto this pool by [`MerkleScheduler`]
    /// using explicit dependency completion, so any pool size in `1..=16` runs deadlock-free
    /// without oversubscribing low-core hosts.
    pub fn build_merkle_pool() -> Arc<rayon::ThreadPool> {
        Self::build_merkle_pool_inner(Self::host_merkle_pool_threads(), false)
    }

    #[cfg(test)]
    pub(crate) fn build_merkle_pool_with_threads(num_threads: usize) -> Arc<rayon::ThreadPool> {
        Self::build_merkle_pool_inner(num_threads, false)
    }

    /// This `Blockchain`'s merkleization pool, building it on first use while unpinned so its
    /// process-lifetime workers never inherit a temporary narrowed affinity mask.
    fn merkle_pool(&self) -> &rayon::ThreadPool {
        if let Some(pool) = self.merkle_pool.get() {
            return pool;
        }
        ethrex_common::utils::try_with_unpinned_thread_affinity(|| {
            self.merkle_pool.get_or_init(Self::build_merkle_pool)
        })
        .expect("Failed to restore baseline thread affinity before creating merkle thread pool")
    }

    /// Builds the persistent merkleization pool now, unless it is already seeded,
    /// registering its host-sized (`1..=16`) process-lifetime workers for inline RocksDB
    /// batched reads (`io_uring`).
    ///
    /// At most two merkle pools per process register (1 for L1 or standalone L2, 2 for
    /// `ethrex l2 --dev` which runs L1 and L2 in the same process), so repeated
    /// `init_blockchain` calls in multi-restart test harnesses cannot starve `shard-read`
    /// or global Rayon registration slots.
    ///
    /// Node startup calls this so a pool that cannot be created fails the process at
    /// boot, rather than panicking inside the merkleizer during the first block.
    pub fn preinitialize_merkle_pool(&self) {
        const MAX_REGISTERED_MERKLE_POOLS: usize = 2;
        static REGISTERED_MERKLE_POOLS: AtomicUsize = AtomicUsize::new(0);

        if self.merkle_pool.get().is_some() {
            return;
        }
        ethrex_common::utils::try_with_unpinned_thread_affinity(|| {
            let _ = self.merkle_pool.get_or_init(|| {
                let mut taken = REGISTERED_MERKLE_POOLS.load(Ordering::Acquire);
                let register = loop {
                    if taken >= MAX_REGISTERED_MERKLE_POOLS {
                        break false;
                    }
                    match REGISTERED_MERKLE_POOLS.compare_exchange_weak(
                        taken,
                        taken + 1,
                        Ordering::AcqRel,
                        Ordering::Acquire,
                    ) {
                        Ok(_) => break true,
                        Err(actual) => taken = actual,
                    }
                };
                Self::build_merkle_pool_inner(Self::host_merkle_pool_threads(), register)
            });
        })
        .expect(
            "Failed to restore baseline thread affinity before preinitializing merkle thread pool",
        );
    }

    /// Whether the merkleization pool has been built yet.
    ///
    /// Exposed so tests can assert that a `Blockchain` which never merkleizes does
    /// not pay for the pool.
    pub fn merkle_pool_initialized(&self) -> bool {
        self.merkle_pool.get().is_some()
    }

    fn ensure_vm_persistent_worker_hook() {
        ethrex_vm::set_persistent_worker_start_hook(|| {
            ethrex_storage::read_batches_on_this_thread();
        });
    }

    pub fn new(store: Store, blockchain_opts: BlockchainOptions) -> Self {
        Self::ensure_vm_persistent_worker_hook();
        let mempool = if blockchain_opts.blob_eager_provider {
            Mempool::new_with_eager_provider(blockchain_opts.max_mempool_size)
        } else if blockchain_opts.blob_sampling_enabled {
            Mempool::new_with_sampling(blockchain_opts.max_mempool_size)
        } else {
            Mempool::new(blockchain_opts.max_mempool_size)
        };
        let flat_state_budget = store.flat_state_cache_budget();
        init_block_telemetry(&store, blockchain_opts.perf_logs_enabled);
        let witness_worker = if blockchain_opts.precompute_witnesses {
            witness::WitnessWorker::spawn(store.clone())
                .inspect_err(|error| {
                    warn!(%error, "Failed to start the witness thread; witnesses are built while importing");
                })
                .ok()
        } else {
            None
        };
        Self {
            storage: store,
            mempool,
            is_synced: AtomicBool::new(false),
            snap_syncing: AtomicBool::new(false),
            reorg_in_progress: AtomicBool::new(false),
            payloads: Arc::new(TokioMutex::new(Vec::new())),
            options: blockchain_opts,
            merkle_pool: OnceLock::new(),
            prewarmed: PrewarmedCache::default(),
            flat_state: Arc::new(FlatStateCache::new(flat_state_budget, true)),
            fcu_maintenance: FcuPoolMaintenance::default(),
            foreground: Arc::new(warm_start::ForegroundCoordinator::new()),
            warm_start: OnceLock::new(),
            witness_worker,
        }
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
        Self::ensure_vm_persistent_worker_hook();
        let flat_state_budget = store.flat_state_cache_budget();
        let options = BlockchainOptions {
            // No test exercises prewarming, and its threads would outlive the
            // test that created them.
            mempool_prewarm_enabled: false,
            ..Default::default()
        };
        init_block_telemetry(&store, options.perf_logs_enabled);
        Self {
            storage: store,
            mempool: Mempool::new(MAX_MEMPOOL_SIZE_DEFAULT),
            is_synced: AtomicBool::new(false),
            snap_syncing: AtomicBool::new(false),
            reorg_in_progress: AtomicBool::new(false),
            payloads: Arc::new(TokioMutex::new(Vec::new())),
            options,
            merkle_pool: OnceLock::new(),
            prewarmed: PrewarmedCache::default(),
            flat_state: Arc::new(FlatStateCache::new(flat_state_budget, true)),
            fcu_maintenance: FcuPoolMaintenance::default(),
            foreground: Arc::new(warm_start::ForegroundCoordinator::new()),
            warm_start: OnceLock::new(),
            witness_worker: None,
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
        Self::ensure_vm_persistent_worker_hook();
        let options = BlockchainOptions {
            min_tip_wei: 0,
            // Every caller is a test harness, so match `for_test_harness`: the
            // prewarmer's threads would outlive the test that created them.
            mempool_prewarm_enabled: false,
            ..BlockchainOptions::default()
        };
        let flat_state_budget = store.flat_state_cache_budget();
        init_block_telemetry(&store, options.perf_logs_enabled);
        Self {
            storage: store,
            mempool: Mempool::new(MAX_MEMPOOL_SIZE_DEFAULT),
            is_synced: AtomicBool::new(false),
            snap_syncing: AtomicBool::new(false),
            reorg_in_progress: AtomicBool::new(false),
            payloads: Arc::new(TokioMutex::new(Vec::new())),
            options,
            merkle_pool: OnceLock::new(),
            prewarmed: PrewarmedCache::default(),
            flat_state: Arc::new(FlatStateCache::new(flat_state_budget, true)),
            fcu_maintenance: FcuPoolMaintenance::default(),
            foreground: Arc::new(warm_start::ForegroundCoordinator::new()),
            warm_start: OnceLock::new(),
            witness_worker: None,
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
    pub(crate) fn flat_state_active(&self) -> bool {
        self.flat_state.is_enabled()
            && (!self.flat_state.needs_complete_flat_key_values()
                || self.storage.flat_key_values_complete())
    }

    /// Marks foreground execution/RPC/payload-building activity and immediately cancels any
    /// running warm-start slice. Held via RAII [`warm_start::ForegroundGuard`] (wait-free drop).
    pub fn enter_foreground_activity(&self) -> warm_start::ForegroundGuard {
        let wake = self
            .warm_start
            .get()
            .map(warm_start::WarmStartHandle::worker_thread);
        self.foreground.enter(wake)
    }

    /// Returns `true` while any foreground execution, Engine API request, payload build,
    /// reorg, state sync, or shutdown is active.
    pub fn is_foreground_busy(&self) -> bool {
        self.foreground.is_active()
            || self.is_reorg_in_progress()
            || self.state_sync_needs_trie_nodes()
    }

    pub(crate) fn try_arm_warm_slice(&self) -> Option<Arc<AtomicBool>> {
        self.foreground.try_arm_warm_slice_with(|| {
            self.is_reorg_in_progress() || self.state_sync_needs_trie_nodes()
        })
    }

    pub(crate) fn foreground_coordinator(&self) -> Arc<warm_start::ForegroundCoordinator> {
        Arc::clone(&self.foreground)
    }

    /// Returns `true` if the dedicated warm-start worker was configured and spawned.
    pub fn has_warm_start_worker(&self) -> bool {
        self.warm_start.get().is_some()
    }

    /// Configures keys-only warm-start persistence for `datadir` (single-shot).
    ///
    /// Performs **zero file I/O** on the calling thread so Auth-RPC readiness can never be
    /// delayed by checkpoint files or stalled storage. Initializes an empty [`FlatStateCache`]
    /// tip to the verified canonical head (pure in-memory) and spawns a parked OS worker thread
    /// that loads the checkpoint only after [`Self::notify_rpc_ready`] is called.
    pub fn configure_warm_start(self: &Arc<Self>, datadir: std::path::PathBuf) {
        if (!self.flat_state.is_enabled() && !self.storage.has_read_cache())
            || self.warm_start.get().is_some()
        {
            return;
        }
        let chain_config = self.storage.get_chain_config();
        let (head_version, head_header) = {
            let (ver, snap) = self.storage.canonical_head_snapshot();
            if ver > 0 {
                (ver, snap)
            } else {
                let Ok(head_num) = self.storage.get_latest_block_number() else {
                    return;
                };
                let Ok(Some(hdr)) = self.storage.get_block_header(head_num) else {
                    return;
                };
                (0, hdr)
            }
        };

        // If `regenerate_head_state` replayed 0 blocks, adopt the verified durable head
        // synchronously (pure in-memory) so background refill only ever uses `try_view_at`
        // without moving the tip.
        let head_fork = chain_config.fork(head_header.timestamp);
        let _ = self
            .flat_state
            .init_tip_if_empty(head_header.hash(), head_fork);

        match warm_start::WarmStartHandle::spawn(self, datadir, head_version, head_header) {
            Ok(handle) => {
                // Single-shot installation; if a concurrent caller raced, dropping `handle`
                // signals its worker to exit cleanly.
                let worker_thread = handle.worker_thread();
                if self.warm_start.set(handle).is_ok() {
                    self.flat_state.set_tip_wake(worker_thread);
                }
            }
            Err(err) => {
                warn!("{err}; continuing without keys-only warm-start");
            }
        }
    }

    /// Signals that Auth-RPC listeners are bound and actively serving, allowing the dedicated
    /// warm-start worker to load any checkpoint and begin cancellable idle-slot warming.
    pub fn notify_rpc_ready(&self) {
        if let Some(handle) = self.warm_start.get() {
            handle.notify_rpc_ready();
        }
    }

    /// Notifies the warm-start worker of a monotonically versioned canonical head snapshot
    /// (from `engine_forkchoiceUpdated` or sync completion), discarding out-of-order updates
    /// and driving idle-slot refill resumption and periodic checkpointing.
    pub fn notify_canonical_head_advanced(&self, version: u64, head: BlockHeader) {
        if let Some(handle) = self.warm_start.get() {
            handle.notify_canonical_head(version, head);
        }
    }

    /// Permanently closes warm-start admission and cancels any in-flight refill or periodic
    /// checkpointing. Call at the beginning of graceful shutdown before draining Auth-RPC and
    /// flushing the database.
    pub fn begin_warm_start_shutdown(&self) {
        self.foreground.begin_shutdown();
        if let Some(handle) = self.warm_start.get() {
            handle.notify_shutdown();
        }
    }

    /// Waits up to `timeout` for any in-flight warm-start database read to finish and release
    /// its [`Store`] reference before calling `store.shutdown()`. Returns `true` iff all
    /// warm-start DB reads have drained (or no warm-start worker was spawned).
    pub async fn drain_warm_start_db_reads(&self, timeout: std::time::Duration) -> bool {
        if let Some(handle) = self.warm_start.get() {
            handle.wait_for_db_reads_idle(timeout).await
        } else {
            true
        }
    }

    /// Requests one final crash-durable keys-only checkpoint from the single-publisher
    /// warm-start OS thread with a hard absolute `deadline` and atomic commit-state handoff.
    ///
    /// Reserves a commit margin INSIDE `deadline` so `renameat` + dir `fsync` is never started
    /// right at expiry and the caller NEVER waits past `deadline`.
    ///
    /// Intended to be called *after* `store.shutdown().await` succeeds so optional checkpoint
    /// I/O never delays database durability, and because it runs on the independent OS worker
    /// thread it cannot block Tokio runtime teardown if the filesystem stalls past `deadline`.
    pub async fn checkpoint_warm_start_keys_until(&self, deadline: std::time::Instant) -> bool {
        let Some(handle) = self.warm_start.get() else {
            return false;
        };
        let now = std::time::Instant::now();
        if now >= deadline {
            return false;
        }
        const SHUTDOWN_COMMIT_MARGIN: std::time::Duration = std::time::Duration::from_millis(250);
        let commit_cutoff = deadline
            .checked_sub(SHUTDOWN_COMMIT_MARGIN)
            .filter(|&c| c > now)
            .unwrap_or(deadline);
        let commit_state = Arc::new(warm_start::ShutdownCommitState::new());
        let Some(mut rx) =
            handle.request_shutdown_checkpoint(commit_cutoff, Arc::clone(&commit_state))
        else {
            return false;
        };
        let tokio_cutoff = tokio::time::Instant::from_std(commit_cutoff);
        match tokio::time::timeout_at(tokio_cutoff, &mut rx).await {
            Ok(Ok(wrote)) => wrote,
            Ok(Err(_)) => false,
            Err(_) => {
                if commit_state.try_cancel() {
                    // Cancelled cleanly BEFORE `renameat`: worker will delete temp file and
                    // will NEVER replace the existing checkpoint after we return.
                    warn!(
                        "Timed out waiting for optional shutdown warm-start checkpoint; cancelled before rename"
                    );
                    false
                } else {
                    // Worker already entered atomic `renameat` + dir `fsync` before `commit_cutoff`;
                    // wait strictly up to the remaining advertised `deadline` (never past it).
                    let tokio_deadline = tokio::time::Instant::from_std(deadline);
                    tokio::time::timeout_at(tokio_deadline, rx)
                        .await
                        .ok()
                        .and_then(Result::ok)
                        .unwrap_or(false)
                }
            }
        }
    }

    /// The flat state view `block` executes with, moving the cache to the block's parent if
    /// it can (see [`FlatStateCache::attach`]), and the cache's generation its changes are
    /// stamped with (see [`FlatStateCache::attach_with_generation`]). No view while the cache
    /// is not active; a cache waiting for the flat key-value table is
    /// emptied, so it starts over once the table is complete.
    ///
    /// A parent the cache cannot reach empties it only when the parent is canonical and within
    /// [`flat_state_cache::UNDO_DEPTH`] blocks of the head: the chain moved on without the
    /// cache. A payload forked off an older ancestor runs without it instead, leaving the cache
    /// where the next canonical block expects it.
    fn attach_flat_state(
        &self,
        block: &Block,
        parent_state_root: H256,
        fork: Fork,
        fills: bool,
    ) -> (Option<Arc<FlatStateView>>, u64) {
        if !self.flat_state.is_enabled() {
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
        self.flat_state.attach_with_generation_and_root(
            parent_hash,
            parent_state_root,
            fork,
            fills,
            || {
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
            },
        )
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
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::Acquire)
            .is_ok()
            .then(|| {
                self.foreground.cancel_active_slice();
                // Also pause STATE_HISTORY pruning for the whole pass:
                // `Overlay::from_journal` reads entries with no snapshot
                // isolation, and syncer-driven forkchoice updates bypass this
                // mutex, so a concurrent finality advance could otherwise prune
                // the journal out from under overlay construction.
                self.storage.set_journal_pruning_paused(true);
                ReorgGuard { blockchain: self }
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
        block: &Block,
        parent_header: &BlockHeader,
        parent_trie_ctx: TrieReadContext,
        mut vm: Evm,
        bal: Option<Arc<BlockAccessList>>,
        witness_log: Option<WitnessReadLog>,
        body_check: BodyCheck,
    ) -> Result<BlockExecutionPipelineResult, ChainError> {
        let start_instant = Instant::now();
        let collect_witness = witness_log.is_some();

        let chain_config = self.storage.get_chain_config();

        // Validate the block pre-execution
        validate_block_pre_execution(block, parent_header, &chain_config, ELASTICITY_MULTIPLIER)?;
        self.validate_l1_transaction_types(block)?;
        match body_check {
            BodyCheck::Verify => validate_block_body(&block.header, &block.body, &NativeCrypto)
                .map_err(|e| ChainError::InvalidBlock(InvalidBlockError::InvalidBody(e)))?,
            // The header's body commitments were computed from this body, so they
            // match by construction. Debug builds still compare them, so a caller
            // that marks a block assembled any other way fails loudly in tests.
            BodyCheck::DerivedFromBody => debug_assert!(
                validate_block_body(&block.header, &block.body, &NativeCrypto).is_ok(),
                "a block whose header was built from its body does not match that header"
            ),
        }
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

        let block_validated_instant = Instant::now();
        let exec_merkle_start = block_validated_instant;
        let queue_length = AtomicUsize::new(0);
        let queue_length_ref = &queue_length;
        let mut max_queue_length = 0;

        // Wrap the store with CachingDatabase so both warming and execution
        // can benefit from shared caching of state lookups. If the mempool
        // prewarmer published a cache built on this block's parent state,
        // seed execution with it when the parent hash and fork match (why
        // both must match: see `PrewarmedCache` and the `CachingDatabase`
        // invariant). Witness collection uses it too: its reads are logged
        // above the cache, where a cached entry hides nothing.
        let original_store = vm.db.store.clone();
        let block_fork = chain_config.fork(block.header.timestamp);
        let now_unix = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        #[cfg_attr(not(feature = "rayon"), allow(unused_mut))]
        let mut prewarmed = self.prewarmed.take_matching_or_evict_expired(
            block.header.parent_hash,
            block_fork,
            now_unix,
        );
        // Keep discovery enabled even when a mempool prewarmer cache is present:
        // `warm_units_discovering` already skips every unit seeded from `prewarmed`, so only
        // unseeded private/MEV/late-arriving transactions ever run discovery passes, and they
        // need batched `io_uring` `multi_get` prefetch when touching cold NVMe slots.
        #[cfg(feature = "rayon")]
        let discovery = true;
        #[cfg(feature = "rayon")]
        let prewarmed_txs = prewarmed.as_ref().map(|e| e.prewarmed_txs.clone());
        #[cfg(feature = "rayon")]
        let mut prewarmed_trie_nodes: Option<PublishedTrieHandoff> =
            prewarmed.as_mut().and_then(|e| {
                let published = e.prewarmed_trie_nodes.take()?;
                published.seal();
                if published.is_empty() || e.parent_state_root != parent_header.state_root {
                    // Dropping `published` submits non-empty handoffs via their pre-reserved
                    // permit or releases the permit immediately if empty.
                    drop(published);
                    None
                } else {
                    Some(published)
                }
            });
        // The flat state cache keeps account states and slots across blocks (see
        // `FlatStateCache`). A block with an access list reads through it without filling
        // it. The block's changes are applied to the cache once
        // the block is stored, whatever view it ran with (`add_block_pipeline_inner`).
        // The generation is read under the attach's own lock, after any emptying the attach did
        // itself: an emptying after it (a deep reorg), even one landing right after the lock is
        // released, discards the block's changes instead of applying them.
        let (flat_view, flat_generation) =
            self.attach_flat_state(block, parent_header.state_root, block_fork, bal.is_none());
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
                let cache = Arc::new(if collect_witness {
                    CachingDatabase::new(
                        original_store.clone(),
                        self.options.precompile_cache_enabled,
                    )
                } else {
                    CachingDatabase::new_pooled(
                        original_store.clone(),
                        self.options.precompile_cache_enabled,
                    )
                });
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

        // Execution recovers senders one at a time as it reaches them, relying on the warmer
        // to recover them all in parallel first. With an access list the warmer reads the
        // list instead, and witness collection executes sequentially, so recover them in
        // parallel here; a failure is reported by execution.
        if collect_witness && bal.is_some() {
            let _ = block.body.get_transactions_with_sender(&NativeCrypto);
        }
        // Without a BAL, execution takes the warmer's result for each transaction that read
        // nothing an earlier transaction changed. Witness collection executes every
        // transaction itself: a result taken from the warmer was read beneath the witness
        // log, which would miss those reads. The warmer still runs, filling the cache.
        let warmed_owned =
            (cfg!(feature = "rayon") && bal.is_none() && !collect_witness).then(|| {
                ethrex_vm::backends::levm::WarmedTxs::new_pooled(block.body.transactions.len())
            });
        let warmed = warmed_owned.as_ref();
        // Register parent store identity synchronously BEFORE spawning the warmer or starting
        // execution so `same_parent_store` is guaranteed true from TX 0 even without prewarm.
        #[cfg(feature = "rayon")]
        if let Some(warmed) = warmed {
            warmed.set_parent_store(&caching_store);
        }
        #[cfg(feature = "rayon")]
        let seeded_trie_hints: Vec<Arc<ethrex_vm::backends::levm::PrewarmDirtyKeys>> =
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
            };
        // Replace the VM's store with the caching version
        vm.db.store = caching_store.clone();
        // Witness collection logs execution's reads right above the block's caches: every
        // read execution makes goes through the log whatever cache answers it, while the
        // warmer and the prewarmer read the caches directly and log nothing.
        if let Some(log) = &witness_log {
            vm.db.store = Arc::new(DatabaseLogger::with_log(caching_store.clone(), log));
        }

        let cancelled = AtomicBool::new(false);
        #[cfg(feature = "rayon")]
        let trie_warm_done = Arc::new(AtomicBool::new(false));
        #[cfg(feature = "rayon")]
        struct TrieWarmDoneGuard(Arc<AtomicBool>);
        #[cfg(feature = "rayon")]
        impl Drop for TrieWarmDoneGuard {
            fn drop(&mut self) {
                self.0.store(true, Ordering::Release);
            }
        }
        #[cfg(feature = "rayon")]
        let _trie_warm_done_guard = TrieWarmDoneGuard(trie_warm_done.clone());
        // Signaled as soon as Wave-1 warming completes (or the warmer thread exits), directly
        // waking `MerkleScheduler` to transition `ExecWarming -> ExecPostWarm` with zero polling.
        let warming_done = WarmingSignal::new(!cfg!(feature = "rayon"));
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
        // It reads the shared cache directly, beneath any witness log, so a witness
        // records none of it.
        #[cfg(feature = "rayon")]
        if self.options.bal_prefetch_enabled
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
        // When a BAL block runs sequential warming without `WarmedTxs` reuse (`--no-bal-prefetch`
        // + `--no-bal-parallel-exec`), share a block classifier sampler across the warmer and
        // sequential executor and commit it only after both threads finish.
        #[cfg(feature = "rayon")]
        let bal_cold_sampler = (!collect_witness
            && warmed.is_none()
            && bal_warmer.is_some()
            && !self.options.bal_prefetch_enabled
            && !bal_parallel_exec_enabled)
            .then(|| ethrex_vm::backends::levm::ColdBlockSampler::new(block.header.number));
        #[cfg(feature = "rayon")]
        let bal_cold_sampler_ref = bal_cold_sampler.as_ref();

        // Only attach the decoded trie handoff on the streaming path (skipping synthesized
        // BAL, empty handoffs, and mismatched parent roots). Witness nodes are read through
        // a trie context of their own, never through the handoff.
        // Keep `_handoff_guard` (`Option<PublishedTrieHandoff>`) alive on the payload thread
        // across `std::thread::scope` so worker `drop(scheduler)` never deallocates remaining
        // handoff maps inside `merkle_drain`, and `PublishedTrieHandoff::drop` always enqueues
        // via its pre-reserved permit on normal completion, early error, or unwind.
        #[cfg(feature = "rayon")]
        let (streaming_trie_handoff, _handoff_guard) = match prewarmed_trie_nodes.take() {
            Some(published)
                if !merkleizes_synthesized_updates
                    && !published.is_empty()
                    && published.parent_state_root() == Some(parent_header.state_root) =>
            {
                let for_merkle = published.handoff();
                (Some(for_merkle), Some(published))
            }
            Some(published) => {
                drop(published);
                (None, None)
            }
            None => (None, None),
        };
        #[cfg(not(feature = "rayon"))]
        let streaming_trie_handoff: Option<Arc<ethrex_storage::PrewarmedTrieHandoff>> = None;

        let block_cache_ref = block_cache.as_ref();
        // Ensure any stale narrowed affinity from a prior failed restore is cleared before
        // spawning child threads, regardless of whether this block runs sequentially or in parallel.
        let baseline_ready = ethrex_common::utils::restore_pending_thread_affinity();
        let inherited_baseline = ethrex_common::utils::pending_thread_baseline_affinity();
        let mut core0_isolation = (runs_sequential && baseline_ready)
            .then(ethrex_common::utils::Core0IsolationSession::start);
        let (execution_result, merkleization_result, warmer_timing) = std::thread::scope(
            |s| -> Result<_, ChainError> {
                #[cfg(feature = "rayon")]
                let vm_type = vm.vm_type;
                let cancelled_ref = &cancelled;
                #[cfg(feature = "rayon")]
                let trie_warm_done_for_warmer = trie_warm_done.clone();
                let warming_done_ref = &warming_done;
                #[cfg(feature = "rayon")]
                let bal_prefetch_enabled = self.options.bal_prefetch_enabled;
                // The warmer reads the shared cache directly, beneath any witness log.
                #[cfg(feature = "rayon")]
                let warm_handle = Some(
                        std::thread::Builder::new()
                            .name("block_executor_warmer".to_string())
                            .spawn_scoped(s, move || {
                                ethrex_common::utils::seed_inherited_baseline_affinity(
                                    inherited_baseline,
                                );
                                // Ensure `warming_done` is always signaled and no warmer panic
                                // can escape through `std::thread::scope`'s implicit join (for
                                // example if spawning the merkleizer fails and exits the scope
                                // early before the explicit `warm_handle.join()`).
                                struct WarmingDoneGuard<'a>(&'a WarmingSignal);
                                impl Drop for WarmingDoneGuard<'_> {
                                    fn drop(&mut self) {
                                        self.0.signal();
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
                                            if let Err(e) = LEVM::warm_block(
                                                block,
                                                caching_store,
                                                vm_type,
                                                &NativeCrypto,
                                                cancelled_ref,
                                                None,
                                                None,
                                                false,
                                                None,
                                                bal_cold_sampler_ref,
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
                                                self.storage.clone(),
                                                trie_warm_done_for_warmer,
                                            )
                                        });
                                        if let Some(ref batch) = trie_batch
                                            && ethrex_vm::backends::levm::should_speculative_trie_prefetch()
                                            && let Some(warmed) = warmed
                                            && warmed.has_seeded_trie_work(&seeded_trie_hints)
                                        {
                                            let (slots, accounts) = warmed
                                                .collect_seeded_unwarmed_trie_keys(
                                                    &seeded_trie_hints,
                                                    block.header.coinbase,
                                                    batch,
                                                    &|| cancelled_ref.load(Ordering::Acquire),
                                                );
                                            batch.record_and_flush_seeded(slots, accounts);
                                        } else if let Some(warmed) = warmed {
                                            warmed.clear_seeded_unwarmed_trie_views();
                                        }
                                        let writes_sink: Option<
                                            &dyn ethrex_vm::backends::levm::WarmWritesSink,
                                        > = trie_batch
                                            .as_ref()
                                            .map(|b| b as &dyn ethrex_vm::backends::levm::WarmWritesSink);
                                        if let Err(e) = LEVM::warm_block(
                                            block,
                                            caching_store,
                                            vm_type,
                                            &NativeCrypto,
                                            cancelled_ref,
                                            writes_sink,
                                            warmed,
                                            discovery,
                                            Some(warming_done_ref as &dyn Wave1DoneSignal),
                                            None,
                                        ) {
                                            debug!("Block warming failed (non-fatal): {e}");
                                        }
                                    }
                                })) {
                                    Ok(()) => {
                                        let end = Instant::now();
                                        Some((end.saturating_duration_since(start), end))
                                    }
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
                                        None
                                    }
                                }
                            })
                            .map_err(|e| {
                                ChainError::Custom(format!("Failed to spawn warmer thread: {e}"))
                            }),
                )
                .transpose()?;
                #[cfg(feature = "rayon")]
                if warm_handle.is_none() {
                    warming_done_ref.signal();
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
                        self.storage.clone(),
                        slots,
                        accounts,
                        0..=SPECULATIVE_TRIE_PREFETCH_MAX_DEPTH,
                        0..=SPECULATIVE_TRIE_PREFETCH_MAX_DEPTH,
                        trie_warm_done.clone(),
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
                // for flat state cache, merkle_start, merkle_end, merkle_trie_wait_us).
                type MerkleResult = Result<
                    (
                        AccountUpdatesList,
                        Option<Vec<AccountUpdate>>,
                        Vec<(H256, H256)>,
                        Vec<(Address, H256)>,
                        Vec<Arc<[AccountUpdate]>>,
                        Instant,
                        Instant,
                        u64,
                    ),
                    StoreError,
                >;
                #[cfg(feature = "rayon")]
                let merkle_trie_warm_done = Arc::clone(&trie_warm_done);
                let merkleize_handle = std::thread::Builder::new()
                    .name("block_executor_merkleizer".to_string())
                    .spawn_scoped(s, move || -> MerkleResult {
                        ethrex_common::utils::seed_inherited_baseline_affinity(inherited_baseline);
                        #[cfg(feature = "rayon")]
                        let _merkle_trie_warm_guard = TrieWarmDoneGuard(merkle_trie_warm_done);
                        let merkle_trie_wait_before_us = self
                            .options
                            .perf_logs_enabled
                            .then(ethrex_storage::thread_trie_root_wait_us);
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
                                        Some(parent_trie_ctx),
                                        flat_state_active,
                                        block_cache_ref,
                                        cache_commit_gen,
                                    )?;
                                (list, None, storage_roots, Vec::new(), Vec::new())
                            }
                            Some(rx) => self.handle_merkleization_with_handoff(
                                rx,
                                parent_header_ref,
                                Some(parent_trie_ctx),
                                streaming_trie_handoff,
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
                        let merkle_trie_wait_us =
                            merkle_trie_wait_before_us.map_or(0, |before| {
                                ethrex_storage::thread_trie_root_wait_us().saturating_sub(before)
                            });
                        Ok((
                            account_updates_list,
                            streaming_witness,
                            storage_roots,
                            prior_storage_roots,
                            flat_write_batches,
                            merkle_start_instant,
                            merkle_end_instant,
                            merkle_trie_wait_us,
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
                let core0_isolation = core0_isolation.take();
                let execution_result: Result<_, ChainError> =
                    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        let mut core0_session = core0_isolation;
                        let _exec_cancel_guard = WarmCancelGuard {
                            cancelled: cancelled_ref,
                            warmed,
                        };
                        // Cheap Arc pointer bump: `execute_block_pipeline` takes
                        // ownership, but the header-commitment check below still needs
                        // the input BAL on the parallel path (produced_bal == None).
                        let header_bal = bal.clone();
                        // Pin sequential Core-0 block execution to its reserved physical core
                        // (or allowed Intel hybrid P-cores when `< 3` fast physical cores exist),
                        // after warmer & merkleizer threads are already spawned so they do not
                        // inherit the narrower affinity mask. Restored on drop.
                        // Ensure the process-wide `receipts-hasher` thread is initialized with
                        // the default affinity mask before narrowing this thread, only when
                        // sequential execution will actually use it (>= 16 txs).
                        #[cfg(feature = "rayon")]
                        if runs_sequential && block.body.transactions.len() >= 16 {
                            ethrex_vm::backends::levm::init_receipts_hasher();
                        }
                        let _pcore_pin = core0_session.as_mut().map_or_else(
                            || {
                                runs_sequential
                                    .then(ethrex_common::utils::HybridPCorePinGuard::enter)
                            },
                            |session| Some(session.pin_executor()),
                        );
                        #[cfg(feature = "rayon")]
                        let bal_exec_scope = bal_cold_sampler_ref
                            .map(|_| ethrex_common::utils::backend_read_metrics::Scope::enter());
                        let telemetry_active = self.telemetry_active();
                        let exec_start_instant = telemetry_active.then(Instant::now);
                        let result = vm.execute_block_pipeline(
                            block,
                            tx,
                            queue_length_ref,
                            bal,
                            bal_parallel_exec_enabled,
                            warmed,
                        );
                        let vm_exec_end_instant = telemetry_active.then(Instant::now);
                        let vm_exec_bounds = exec_start_instant.zip(vm_exec_end_instant);
                        #[cfg(feature = "rayon")]
                        if let (Some(sampler), Some(scope)) = (bal_cold_sampler_ref, bal_exec_scope)
                        {
                            let (disk, total) = scope.take();
                            sampler.record_execution_reads(disk, total);
                        }
                        drop(_pcore_pin);
                        drop(core0_session);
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
                        Ok((
                            execution_result,
                            produced_bal,
                            vm_exec_bounds,
                            exec_end_instant,
                        ))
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
                trie_warm_done.store(true, Ordering::Release);
                #[cfg(feature = "rayon")]
                let warmer_timing = warm_handle.and_then(|handle| match handle.join() {
                    Ok(timing) => timing,
                    Err(payload) => {
                        ethrex_vm::backends::levm::dispose_panic_payload(payload);
                        if let Err(log_payload) =
                            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                                warn!("Warming thread panicked");
                            }))
                        {
                            ethrex_vm::backends::levm::dispose_panic_payload(log_payload);
                        }
                        None
                    }
                });
                #[cfg(feature = "rayon")]
                if let Some(warmed) = warmed {
                    warmed.finish_cold_classifier();
                } else if let Some(sampler) = bal_cold_sampler_ref {
                    sampler.finish();
                }
                #[cfg(not(feature = "rayon"))]
                let warmer_timing = None;
                Ok((execution_result, merkleization_result, warmer_timing))
            },
        )?;
        // Release all backing database, snapshot, and flat-state handles synchronously on this
        // thread BEFORE propagating execution/merkleization errors, and offload only the owned
        // pure-memory maps to the bounded background drop queue.
        #[cfg(not(feature = "rayon"))]
        drop(caching_store);
        drop(flat_view);
        if let Some(queue) = drop_queue() {
            teardown_pipeline_caches(vm, original_store, block_cache, warmed_owned, queue);
        } else {
            vm.db.store = original_store;
            drop(vm);
            drop(block_cache);
            drop(warmed_owned);
        }
        #[cfg(feature = "rayon")]
        drop(_handoff_guard);

        let (
            account_updates_list,
            streaming_witness,
            storage_roots,
            prior_storage_roots,
            flat_write_batches,
            merkle_start_instant,
            merkle_end_instant,
            merkle_trie_wait_us,
        ) = merkleization_result?;
        let (execution_result, produced_bal, vm_exec_bounds, exec_end_instant) = execution_result?;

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

        // Witness collection forces the streaming merkleizer (synthesized
        // updates are disabled above), so the streaming witness is the only
        // possible source of accumulated updates.
        let accumulated_updates = streaming_witness;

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
            ],
            vm_exec_bounds,
            warmer_timing,
            merkle_trie_wait_us,
            flat_state_changes,
        ))
    }

    #[cfg(test)]
    #[allow(clippy::too_many_arguments)]
    fn handle_merkleization(
        &self,
        rx: Receiver<Vec<AccountUpdate>>,
        parent_header: &BlockHeader,
        preopened_ctx: Option<TrieReadContext>,
        queue_length: &AtomicUsize,
        max_queue_length: &mut usize,
        collect_witness: bool,
        warming_done: &WarmingSignal,
        report_storage_roots: bool,
        block_cache: &CachingDatabase,
        cache_commit_gen: u64,
    ) -> Result<StreamingMerkleOutput, StoreError> {
        self.handle_merkleization_with_handoff(
            rx,
            parent_header,
            preopened_ctx,
            None,
            queue_length,
            max_queue_length,
            collect_witness,
            warming_done,
            report_storage_roots,
            block_cache,
            cache_commit_gen,
        )
    }

    #[instrument(
        level = "trace",
        name = "Trie update",
        skip_all,
        fields(namespace = "block_execution")
    )]
    #[allow(clippy::too_many_arguments)]
    fn handle_merkleization_with_handoff(
        &self,
        rx: Receiver<Vec<AccountUpdate>>,
        parent_header: &BlockHeader,
        preopened_ctx: Option<TrieReadContext>,
        prewarmed_trie_nodes: Option<Arc<ethrex_storage::PrewarmedTrieHandoff>>,
        queue_length: &AtomicUsize,
        max_queue_length: &mut usize,
        collect_witness: bool,
        warming_done: &WarmingSignal,
        report_storage_roots: bool,
        block_cache: &CachingDatabase,
        cache_commit_gen: u64,
    ) -> Result<StreamingMerkleOutput, StoreError> {
        self.handle_merkleization_inner_with_handoff(
            rx,
            parent_header,
            preopened_ctx,
            prewarmed_trie_nodes,
            queue_length,
            max_queue_length,
            collect_witness,
            warming_done,
            report_storage_roots,
            block_cache,
            cache_commit_gen,
            #[cfg(test)]
            None,
            #[cfg(test)]
            None,
        )
    }

    #[allow(clippy::too_many_arguments)]
    #[cfg(test)]
    fn handle_merkleization_inner(
        &self,
        rx: Receiver<Vec<AccountUpdate>>,
        parent_header: &BlockHeader,
        preopened_ctx: Option<TrieReadContext>,
        queue_length: &AtomicUsize,
        max_queue_length: &mut usize,
        collect_witness: bool,
        warming_done: &WarmingSignal,
        report_storage_roots: bool,
        block_cache: &CachingDatabase,
        cache_commit_gen: u64,
        test_counters: Option<&SubtrieTestCounters>,
        budgets_override: Option<MerkleWorkerBudgets>,
    ) -> Result<StreamingMerkleOutput, StoreError> {
        self.handle_merkleization_inner_with_handoff(
            rx,
            parent_header,
            preopened_ctx,
            None,
            queue_length,
            max_queue_length,
            collect_witness,
            warming_done,
            report_storage_roots,
            block_cache,
            cache_commit_gen,
            test_counters,
            budgets_override,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn handle_merkleization_inner_with_handoff(
        &self,
        rx: Receiver<Vec<AccountUpdate>>,
        parent_header: &BlockHeader,
        preopened_ctx: Option<TrieReadContext>,
        prewarmed_trie_nodes: Option<Arc<ethrex_storage::PrewarmedTrieHandoff>>,
        queue_length: &AtomicUsize,
        max_queue_length: &mut usize,
        collect_witness: bool,
        warming_done: &WarmingSignal,
        report_storage_roots: bool,
        block_cache: &CachingDatabase,
        cache_commit_gen: u64,
        #[cfg(test)] test_counters: Option<&SubtrieTestCounters>,
        #[cfg(test)] budgets_override: Option<MerkleWorkerBudgets>,
    ) -> Result<StreamingMerkleOutput, StoreError> {
        let parent_state_root = parent_header.state_root;
        let trie_ctx = match preopened_ctx {
            Some(ctx) => {
                debug_assert_eq!(ctx.state_root(), parent_state_root);
                ctx
            }
            None => self.storage.open_trie_read_context(parent_state_root)?,
        };
        let active_handoff = (!trie_ctx.overlay_serves())
            .then_some(prewarmed_trie_nodes)
            .flatten()
            .filter(|h| !h.is_empty() && h.parent_state_root() == trie_ctx.state_root());
        if let Some(ref h) = active_handoff {
            h.seal();
        }

        // Host-sized runnable worker budget across execution warming, post-warm overlap,
        // and post-execution drain: keeps 16 logical nibble shards while never oversubscribing
        // low-core hosts (e.g. 6-thread SIGMA) or deadlocking on small pools (down to 1 thread).
        let fast_cpus = ethrex_common::utils::effective_fast_cpus();
        let pool_threads = self.merkle_pool().current_num_threads();
        #[cfg(test)]
        let budgets = budgets_override
            .unwrap_or_else(|| MerkleWorkerBudgets::for_host(fast_cpus, pool_threads));
        #[cfg(not(test))]
        let budgets = MerkleWorkerBudgets::for_host(fast_cpus, pool_threads);
        let scheduler = Arc::new(MerkleScheduler::new_with_handoff(
            trie_ctx.clone(),
            active_handoff,
            budgets,
            report_storage_roots,
            warming_done.is_done(),
        ));
        warming_done.attach(&scheduler);
        let scheduler_ref = scheduler.as_ref();
        let num_workers = budgets.drain;

        // Run workers + coordination on the persistent pool.
        // Workers are spawned as pool tasks; the coordination logic (dispatching messages,
        // collecting results) runs on the calling thread via `in_place_scope`, so it executes
        // concurrently with the pool tasks without consuming a registered `io_uring` pool thread.
        let result = self.merkle_pool().in_place_scope(|s| {
            // Ensure any early error return or panic on the coordinator immediately wakes and
            // stops all pool workers BEFORE `in_place_scope` joins them.
            struct SchedulerAbortGuard<'a>(&'a MerkleScheduler);
            impl Drop for SchedulerAbortGuard<'_> {
                fn drop(&mut self) {
                    self.0.abort();
                }
            }
            let _abort_guard = SchedulerAbortGuard(scheduler_ref);

            for worker_idx in 0..num_workers {
                s.spawn(move |_| {
                    run_merkle_worker_loop(
                        scheduler_ref,
                        worker_idx as u8,
                        #[cfg(test)]
                        test_counters,
                    );
                });
            }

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
            let mut wiped_storages: FxHashSet<H256> = Default::default();

            let mut accumulator: Option<SeededHashMap<Address, AccountUpdate>> =
                collect_witness.then(SeededHashMap::default);
            let mut flat_write_batches: Option<Vec<Arc<[AccountUpdate]>>> =
                report_storage_roots.then(Vec::new);

            // Use a bounded receive timeout on `std::sync::mpsc::Receiver` so a worker failure
            // surfaces promptly even if the producer holds `tx` open without sending further
            // batches; normal blocks deliver a tx every ~50–200 µs and never hit the timeout.
            loop {
                if scheduler_ref.is_shutdown() {
                    break;
                }
                let mut updates = match rx.recv_timeout(Duration::from_millis(2)) {
                    Ok(updates) => updates,
                    Err(RecvTimeoutError::Timeout) => continue,
                    Err(RecvTimeoutError::Disconnected) => break,
                };
                let current_length = queue_length.fetch_sub(1, Ordering::Acquire);
                *max_queue_length = current_length.max(*max_queue_length);
                if scheduler_ref.is_shutdown() {
                    break;
                }
                if updates.is_empty() {
                    continue;
                }
                // Accumulate updates for witness generation if enabled
                if let Some(acc) = &mut accumulator {
                    for update in &updates {
                        if scheduler_ref.is_shutdown() {
                            break;
                        }
                        match acc.entry(update.address) {
                            Entry::Vacant(e) => {
                                e.insert(update.clone());
                            }
                            Entry::Occupied(mut e) => {
                                e.get_mut().merge(update.clone());
                            }
                        }
                    }
                    if scheduler_ref.is_shutdown() {
                        break;
                    }
                }

                let mut touched_mask = 0u16;
                if let Some(batches) = &mut flat_write_batches {
                    // Extract deployed bytecode before freezing into a tight `Arc<[AccountUpdate]>`:
                    // `FlatStateCache` never reads `code`, and `Arc::from(Vec)` sheds any spare
                    // vector capacity left over from LEVM's dirty-account preallocation.
                    let mut update_has_code = Vec::with_capacity(updates.len());
                    for update in &mut updates {
                        if scheduler_ref.is_shutdown() {
                            break;
                        }
                        let code = update.code.take();
                        update_has_code.push(code.is_some());
                        record_account_code(
                            update.address,
                            update.removed,
                            update.info.as_ref(),
                            code,
                        );
                    }
                    if scheduler_ref.is_shutdown() {
                        break;
                    }
                    let batch: Arc<[AccountUpdate]> = Arc::from(updates);
                    batches.push(Arc::clone(&batch));

                    for (index, (update, has_code)) in batch.iter().zip(update_has_code).enumerate()
                    {
                        if scheduler_ref.is_shutdown() {
                            break;
                        }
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
                                            parent_state_cache_consistent(
                                                block_cache,
                                                &trie_ctx,
                                                parent_state_root,
                                                cache_commit_gen,
                                            )
                                        }),
                                    )
                                }
                            };

                        if update.removed || update.removed_storage {
                            wiped_storages.insert(hashed_address);
                        }
                        let bucket = hashed_address.as_fixed_bytes()[0] >> 4;
                        if update.removed {
                            has_storage.insert(hashed_address);
                            scheduler_ref.push_request_unnotified(
                                bucket,
                                WorkerRequest::ProcessAccount {
                                    prefix: hashed_address,
                                    parent_state,
                                    info: Some(Default::default()),
                                    storage: ProcessAccountStorage::Empty,
                                    removed: true,
                                    removed_storage: update.removed_storage,
                                    has_code,
                                },
                            );
                        } else if update.added_storage.len() > STREAM_ROUTING_SLOT_QUANTUM
                            || update.added_storage.capacity() > STREAM_ROUTING_SLOT_QUANTUM * 2
                        {
                            // Split giant or sparse-capacity shared updates into dense
                            // `STREAM_ROUTING_SLOT_QUANTUM` chunks on the coordinator thread,
                            // waking idle workers IMMEDIATELY after the first 64 slots so
                            // hashing/routing/prefetch overlap with streaming the remaining chunks
                            // and no worker ever scans an oversized hash table.
                            if touched_mask != 0 {
                                scheduler_ref.notify_urgent_mask(touched_mask);
                                touched_mask = 0;
                            }
                            has_storage.insert(hashed_address);
                            let mut iter = update.added_storage.iter().map(|(&k, &v)| (k, v));
                            let first_chunk: Vec<(H256, U256)> =
                                iter.by_ref().take(STREAM_ROUTING_SLOT_QUANTUM).collect();
                            scheduler_ref.push_request_unnotified(
                                bucket,
                                WorkerRequest::ProcessAccount {
                                    prefix: hashed_address,
                                    parent_state,
                                    info: update.info.clone(),
                                    storage: ProcessAccountStorage::Chunk(first_chunk),
                                    removed: false,
                                    removed_storage: update.removed_storage,
                                    has_code,
                                },
                            );
                            scheduler_ref.notify_urgent_mask(1u16 << bucket);
                            loop {
                                if scheduler_ref.is_shutdown() {
                                    break;
                                }
                                let next_chunk: Vec<(H256, U256)> =
                                    iter.by_ref().take(STREAM_ROUTING_SLOT_QUANTUM).collect();
                                if next_chunk.is_empty() {
                                    break;
                                }
                                scheduler_ref.push_request_unnotified(
                                    bucket,
                                    WorkerRequest::ProcessAccount {
                                        prefix: hashed_address,
                                        parent_state: None,
                                        info: None,
                                        storage: ProcessAccountStorage::Chunk(next_chunk),
                                        removed: false,
                                        removed_storage: false,
                                        has_code: false,
                                    },
                                );
                                scheduler_ref.notify_urgent_mask(1u16 << bucket);
                            }
                        } else {
                            let storage = if update.added_storage.is_empty() {
                                ProcessAccountStorage::Empty
                            } else {
                                ProcessAccountStorage::Shared {
                                    batch: Arc::clone(&batch),
                                    index,
                                }
                            };
                            if update.removed_storage || !storage.is_empty() {
                                has_storage.insert(hashed_address);
                            }
                            scheduler_ref.push_request_unnotified(
                                bucket,
                                WorkerRequest::ProcessAccount {
                                    prefix: hashed_address,
                                    parent_state,
                                    info: update.info.clone(),
                                    storage,
                                    removed: false,
                                    removed_storage: update.removed_storage,
                                    has_code,
                                },
                            );
                        }
                        touched_mask |= 1u16 << bucket;
                    }
                } else {
                    for update in updates {
                        if scheduler_ref.is_shutdown() {
                            break;
                        }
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
                                            parent_state_cache_consistent(
                                                block_cache,
                                                &trie_ctx,
                                                parent_state_root,
                                                cache_commit_gen,
                                            )
                                        }),
                                    )
                                }
                            };

                        let has_code = update.code.is_some();
                        record_account_code(
                            update.address,
                            update.removed,
                            update.info.as_ref(),
                            update.code,
                        );
                        if update.removed || update.removed_storage {
                            wiped_storages.insert(hashed_address);
                        }
                        let bucket = hashed_address.as_fixed_bytes()[0] >> 4;
                        if update.removed {
                            has_storage.insert(hashed_address);
                            scheduler_ref.push_request_unnotified(
                                bucket,
                                WorkerRequest::ProcessAccount {
                                    prefix: hashed_address,
                                    parent_state,
                                    info: Some(Default::default()),
                                    storage: ProcessAccountStorage::Empty,
                                    removed: true,
                                    removed_storage: update.removed_storage,
                                    has_code,
                                },
                            );
                        } else if update.added_storage.len() > STREAM_ROUTING_SLOT_QUANTUM
                            || update.added_storage.capacity() > STREAM_ROUTING_SLOT_QUANTUM * 2
                        {
                            // Split giant or sparse-capacity owned updates into dense
                            // `STREAM_ROUTING_SLOT_QUANTUM` chunks on the coordinator thread so
                            // no worker ever scans an arbitrary-capacity hash table.
                            if touched_mask != 0 {
                                scheduler_ref.notify_urgent_mask(touched_mask);
                                touched_mask = 0;
                            }
                            has_storage.insert(hashed_address);
                            let mut iter = update.added_storage.into_iter();
                            let first_chunk: Vec<(H256, U256)> =
                                iter.by_ref().take(STREAM_ROUTING_SLOT_QUANTUM).collect();
                            scheduler_ref.push_request_unnotified(
                                bucket,
                                WorkerRequest::ProcessAccount {
                                    prefix: hashed_address,
                                    parent_state,
                                    info: update.info,
                                    storage: ProcessAccountStorage::Chunk(first_chunk),
                                    removed: false,
                                    removed_storage: update.removed_storage,
                                    has_code,
                                },
                            );
                            scheduler_ref.notify_urgent_mask(1u16 << bucket);
                            loop {
                                if scheduler_ref.is_shutdown() {
                                    break;
                                }
                                let next_chunk: Vec<(H256, U256)> =
                                    iter.by_ref().take(STREAM_ROUTING_SLOT_QUANTUM).collect();
                                if next_chunk.is_empty() {
                                    break;
                                }
                                scheduler_ref.push_request_unnotified(
                                    bucket,
                                    WorkerRequest::ProcessAccount {
                                        prefix: hashed_address,
                                        parent_state: None,
                                        info: None,
                                        storage: ProcessAccountStorage::Chunk(next_chunk),
                                        removed: false,
                                        removed_storage: false,
                                        has_code: false,
                                    },
                                );
                                scheduler_ref.notify_urgent_mask(1u16 << bucket);
                            }
                        } else {
                            let storage = if update.added_storage.is_empty() {
                                ProcessAccountStorage::Empty
                            } else {
                                ProcessAccountStorage::Owned(update.added_storage)
                            };
                            if update.removed_storage || !storage.is_empty() {
                                has_storage.insert(hashed_address);
                            }
                            scheduler_ref.push_request_unnotified(
                                bucket,
                                WorkerRequest::ProcessAccount {
                                    prefix: hashed_address,
                                    parent_state,
                                    info: update.info,
                                    storage,
                                    removed: false,
                                    removed_storage: update.removed_storage,
                                    has_code,
                                },
                            );
                        }
                        touched_mask |= 1u16 << bucket;
                    }
                }

                if touched_mask != 0 {
                    scheduler_ref.notify_urgent_mask(touched_mask);
                }
            }

            if let Some(err) = scheduler_ref.take_error() {
                return Err(err);
            }

            // Execution has finished streaming updates: step the scheduler up to its host-sized
            // drain budget and enqueue `FinishRouting` and `CollectState` for all 16 logical
            // shards. Storage-less accounts are appended directly on the coordinator below so
            // account-only blocks never enqueue unbounded worker batches.
            scheduler_ref.enter_drain();

            for i in 0..16u8 {
                scheduler_ref.push_request_unnotified(i, WorkerRequest::FinishRouting);
                scheduler_ref.push_request_unnotified(i, WorkerRequest::CollectState);
            }
            scheduler_ref.notify_urgent_mask(0xFFFF);

            scheduler_ref.wait_until_done();
            if let Some(err) = scheduler_ref.take_error() {
                return Err(err);
            }

            let collected = scheduler_ref.take_collected()?;
            let mut root = BranchNode::default();
            let mut total_state_nodes = 0usize;
            let mut total_storage_nodes = 0usize;
            for msg in &collected {
                total_state_nodes += msg.state_node_chunks.iter().map(Vec::len).sum::<usize>();
                total_storage_nodes += msg.storage_nodes.len();
            }
            let storage_less_count = hashed_address_cache
                .values()
                .filter(|h| !has_storage.contains(*h))
                .count();
            let mut state_updates = Vec::with_capacity(total_state_nodes + 1);
            let mut storage_updates: Vec<(H256, Vec<TrieNode>)> =
                Vec::with_capacity(total_storage_nodes + storage_less_count);
            for &hashed_account in hashed_address_cache.values() {
                if !has_storage.contains(&hashed_account) {
                    storage_updates.push((hashed_account, Vec::new()));
                }
            }
            let mut storage_roots = Vec::new();
            let mut hashed_prior_storage_roots = Vec::new();
            let mut prior_code_by_hashed: FxHashMap<H256, H256> = Default::default();
            let mut shard_subroot_bytes: [Option<usize>; 16] = [None; 16];
            for CollectedStateMsg {
                index,
                mut subroot,
                subroot_bytes,
                state_node_chunks,
                storage_nodes,
                storage_roots: worker_roots,
                prior_storage_roots: worker_prior_roots,
                prior_code_hashes: worker_prior_codes,
            } in collected
            {
                for (prefix, chunks) in storage_nodes.into_iter_flat() {
                    storage_updates.push((prefix, chunks.into_vec()));
                }
                for chunk in state_node_chunks {
                    state_updates.extend(chunk);
                }
                storage_roots.extend(worker_roots.into_iter_flat());
                hashed_prior_storage_roots.extend(worker_prior_roots.into_iter_flat());
                prior_code_by_hashed.extend(worker_prior_codes);
                root.choices[index as usize] = std::mem::take(&mut subroot.choices[index as usize]);
                shard_subroot_bytes[index as usize] = subroot_bytes;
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

            let non_empty_choices = root.choices.iter().filter(|c| c.is_valid()).count();
            let collapsed = collapse_root_node(&trie_ctx, None, root)?;
            let state_trie_hash = if let Some(root) = collapsed {
                let mut root = NodeRef::from(root);
                let hash =
                    root.commit_sequential(Nibbles::default(), &mut state_updates, &NativeCrypto);
                if non_empty_choices >= 2 {
                    let all_known = shard_subroot_bytes
                        .into_iter()
                        .try_fold(0usize, |acc, opt| opt.and_then(|b| acc.checked_add(b)));
                    if let Some(children_bytes) = all_known
                        && let Some(root_bytes) = root
                            .root_self_in_memory_bytes()
                            .and_then(|self_b| self_b.checked_add(children_bytes))
                    {
                        if let Some(queue) = drop_queue() {
                            queue.defer_root_with_bytes(root, root_bytes);
                        }
                    } else if let Some(queue) = drop_queue() {
                        queue.defer_root_with_partial_child_bytes(root, shard_subroot_bytes);
                    }
                } else {
                    defer_drop_root(root);
                }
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
                    wiped_storages: wiped_storages.into_iter().collect(),
                    code_updates,
                },
                accumulated_updates,
                storage_roots,
                prior_storage_roots,
                flat_write_batches.unwrap_or_default(),
            ))
        });
        // Release all `TrieReadContext` / DB handles inline on the coordinator thread while
        // offloading pure-memory shard bookkeeping + any spilled garbage to `DROP_QUEUE`.
        let teardown = scheduler.take_teardown_garbage();
        drop(scheduler);
        if let Some(queue) = drop_queue() {
            queue.defer_merkle_teardown(teardown);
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
    #[allow(clippy::too_many_arguments)]
    fn handle_merkleization_bal_from_updates(
        &self,
        prepared: SeededHashMap<Address, BalSynthesisItem>,
        parent_header: &BlockHeader,
        preopened_ctx: Option<TrieReadContext>,
        report_storage_roots: bool,
        block_cache: &CachingDatabase,
        cache_commit_gen: u64,
    ) -> Result<(AccountUpdatesList, Vec<(H256, H256)>), StoreError> {
        self.handle_merkleization_bal_from_updates_inner(
            prepared,
            parent_header,
            preopened_ctx,
            report_storage_roots,
            block_cache,
            cache_commit_gen,
            #[cfg(test)]
            None,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn handle_merkleization_bal_from_updates_inner(
        &self,
        prepared: SeededHashMap<Address, BalSynthesisItem>,
        parent_header: &BlockHeader,
        preopened_ctx: Option<TrieReadContext>,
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
        let trie_ctx = match preopened_ctx {
            Some(ctx) => {
                debug_assert_eq!(ctx.state_root(), parent_state_root);
                ctx
            }
            None => self.storage.open_trie_read_context(parent_state_root)?,
        };

        // Batch-hash addresses via SIMD Keccak-256. Bytecode updates are collected in
        // Stage C from the shard workers' existing parent state-trie reads so no extra
        // serial parent-account lookups are issued.
        let mut accounts: Vec<(Address, H256, BalSynthesisItem)> = prepared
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
                                        parent_state_cache_consistent(
                                            block_cache,
                                            trie_ctx_ref,
                                            parent_state_root,
                                            cache_commit_gen,
                                        )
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
                                        if !value.is_zero() {
                                            trie.insert(
                                                hashed_key.as_bytes().to_vec(),
                                                value.encode_to_vec(),
                                            )?;
                                        }
                                    }
                                    for (hashed_key, value) in &hashed_storage {
                                        if value.is_zero() {
                                            trie.record_pending_removal(hashed_key.as_bytes());
                                            trie.remove(hashed_key.as_bytes())?;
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
                .filter(|_| {
                    parent_state_cache_consistent(
                        block_cache,
                        &trie_ctx,
                        parent_state_root,
                        cache_commit_gen,
                    )
                }) {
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
                let (_, _, item) = &mut accounts[idx];
                if let Some(ch) = item.code_hash
                    && let Some(code) = item.code.take()
                {
                    code_updates.push((ch, code));
                }
            }
        }

        // === Stage D: Finalize root ===
        let state_trie_hash = if let Some(root) = collapse_root_node(&trie_ctx, None, root)? {
            let mut root = NodeRef::from(root);
            let hash =
                root.commit_sequential(Nibbles::default(), &mut state_updates, &NativeCrypto);
            defer_drop_root(root);
            hash.finalize(&NativeCrypto)
        } else {
            state_updates.push((Nibbles::default(), vec![RLP_NULL]));
            *EMPTY_TRIE_HASH
        };
        // Offload dropping synthesized per-account storage maps off the merkleization thread.
        defer_drop_bal_synthesis_accounts(accounts);

        Ok((
            AccountUpdatesList {
                state_trie_hash,
                state_updates,
                storage_updates,
                wiped_storages: Vec::new(),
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
        let trie_ctx = self
            .storage
            .open_trie_read_context(parent_header.state_root)
            .map_err(|_| ChainError::ParentStateNotFound)?;
        let reads = logger
            .log()
            .take()
            .map_err(|e| ChainError::WitnessGeneration(e.to_string()))?;
        let inputs = witness::WitnessInputs::new(block, account_updates, reads);
        witness::collect_witness_parts(&self.storage, &trie_ctx, inputs)?
            .into_execution_witness(self.storage.get_chain_config())
    }

    /// The witness of a stored block, serialized as `debug_executionWitness` answers with.
    ///
    /// Re-executes the block on its parent's state, logging what it reads, and replays the
    /// reads and the block's updates against that state, without writing anything.
    pub fn build_block_witness_json(&self, block_hash: BlockHash) -> Result<Bytes, ChainError> {
        if let BlockchainType::L2(_) = self.options.r#type {
            return Err(ChainError::WitnessGeneration(
                "L2Config not found for witness generation".to_string(),
            ));
        }
        let block = self
            .storage
            .get_block_by_hash_sync(block_hash)?
            .ok_or_else(|| ChainError::WitnessGeneration("Block not found".to_string()))?;
        let parent_header = self
            .storage
            .get_block_header_by_hash(block.header.parent_hash)?
            .ok_or(ChainError::ParentNotFound)?;
        // One snapshot for execution and for the replay.
        let parent_state = Arc::new(
            self.storage
                .unshared_state_view(parent_header.state_root)?
                .ok_or(ChainError::ParentStateNotFound)?,
        );
        let trie_ctx = parent_state.trie_read_context();
        let vm_db: DynVmDatabase = Box::new(StoreVmDatabase::from_state_view(
            self.storage.clone(),
            parent_header,
            parent_state,
        ));
        let logger = Arc::new(DatabaseLogger::new(Arc::new(vm_db)));
        let mut vm = Evm::new_from_db_for_l1(logger.clone(), ethrex_crypto::native_crypto_arc());
        attach_stateless_validator(&mut vm);
        vm.execute_block(&block)?;
        let account_updates = vm.get_state_transitions()?;
        drop(vm);
        let reads = logger
            .log()
            .take()
            .map_err(|e| ChainError::WitnessGeneration(e.to_string()))?;
        drop(logger);

        let inputs = witness::WitnessInputs::new(&block, account_updates, reads);
        let parts = witness::collect_witness_parts(&self.storage, &trie_ctx, inputs)?;
        drop(trie_ctx);
        validate_state_root(&block.header, parts.post_state_root())?;
        Ok(parts.into_rpc_json()?.into())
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

    fn store_block_with_depth_and_parent_root(
        &self,
        block: Block,
        account_updates_list: AccountUpdatesList,
        execution_result: BlockExecutionResult,
        commit_depth: Option<usize>,
        parent_state_root: Option<H256>,
    ) -> Result<(), ChainError> {
        // Check state root matches the one in block header
        validate_state_root(&block.header, account_updates_list.state_trie_hash)?;

        let update_batch = UpdateBatch {
            account_updates: account_updates_list.state_updates,
            storage_updates: account_updates_list.storage_updates,
            wiped_storages: account_updates_list.wiped_storages,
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
                .store_block_updates_with_parent_state_root(update_batch, root),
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
        let (_, _, result, deferred_logs) = self.add_block_pipeline_inner(
            block,
            bal,
            false,
            None,
            None,
            BodyCheck::Verify,
            PayloadTelemetry::default(),
        )?;
        if let Some(logs) = deferred_logs {
            logs.emit();
        }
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
        self.add_block_pipeline_bounded_with_body_check(block, bal, commit_depth, BodyCheck::Verify)
    }

    /// Same as [`add_block_pipeline_bounded`] for callers that have already verified
    /// `validate_block_body(&block.header, &block.body, &NativeCrypto)` (such as
    /// `ethrex import` / `import-bench`), avoiding a second full transaction/withdrawal
    /// trie rebuild.
    pub fn add_block_pipeline_bounded_verified(
        &self,
        block: Block,
        bal: Option<Arc<BlockAccessList>>,
        commit_depth: usize,
    ) -> Result<Option<BlockAccessList>, ChainError> {
        self.add_block_pipeline_bounded_with_body_check(
            block,
            bal,
            commit_depth,
            BodyCheck::DerivedFromBody,
        )
    }

    fn add_block_pipeline_bounded_with_body_check(
        &self,
        block: Block,
        bal: Option<Arc<BlockAccessList>>,
        commit_depth: usize,
        body_check: BodyCheck,
    ) -> Result<Option<BlockAccessList>, ChainError> {
        let fallback_block = bal.as_ref().map(|_| block.clone());
        let (produced_bal, _, result, deferred_logs) = match self.add_block_pipeline_inner(
            block,
            bal,
            false,
            Some(commit_depth),
            None,
            body_check,
            PayloadTelemetry::default(),
        ) {
            Ok(outcome) => outcome,
            Err(ChainError::EvmError(EvmError::Custom(_))) if fallback_block.is_some() => {
                let (produced_bal, _, result, deferred_logs) = self.add_block_pipeline_inner(
                    fallback_block.expect("fallback block was checked above"),
                    None,
                    false,
                    Some(commit_depth),
                    None,
                    body_check,
                    PayloadTelemetry::default(),
                )?;
                if let Some(logs) = deferred_logs {
                    logs.emit();
                }
                result?;
                return Ok(produced_bal);
            }
            Err(error) => return Err(error),
        };
        if let Some(logs) = deferred_logs {
            logs.emit();
        }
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
        let (produced_bal, _, result, deferred_logs) = self.add_block_pipeline_inner(
            block,
            bal,
            false,
            None,
            None,
            BodyCheck::Verify,
            PayloadTelemetry::default(),
        )?;
        if let Some(logs) = deferred_logs {
            logs.emit();
        }
        result?;
        Ok(produced_bal)
    }

    /// Whether any block/payload telemetry consumer (Prometheus metrics or performance logs)
    /// is enabled for this blockchain instance. Callers use this to skip extra clocks,
    /// thread-local reads, and persist snapshots when neither consumer is active.
    #[inline]
    pub fn telemetry_active(&self) -> bool {
        BLOCK_METRICS_ENABLED || self.options.perf_logs_enabled
    }

    /// Attempts a coherent bounded-retry lock-free snapshot of the storage persist worker's
    /// live counters. Returns `None` if a completion update remained in progress across all
    /// retry attempts.
    #[inline]
    pub fn try_persist_stats_snapshot(&self) -> Option<ethrex_storage::PersistStatsSnapshot> {
        self.storage.persist_stats().try_snapshot()
    }

    /// Pipeline entry for `engine_newPayload`: the caller has already looked the
    /// parent up, so it is passed in instead of read again. Returns the witness only
    /// when one was requested.
    ///
    /// The block must have been assembled from the payload with
    /// `ExecutionPayload::into_block`, which computes the header's transactions
    /// root, withdrawals root and empty ommers from the payload's own body, after
    /// which the engine handler checks the payload's block hash against that
    /// header. Checking the body against the header again would rebuild both
    /// tries on the executor thread, before execution can start, only to compare
    /// their roots with themselves, so this entry point skips that one check.
    /// Everything else (pre-execution header rules, execution, receipts,
    /// requests, state root) runs exactly as for any other block. A block whose
    /// header came from anywhere else must go through one of the other entry
    /// points.
    pub fn add_block_pipeline_from_payload(
        &self,
        block: Block,
        bal: Option<Arc<BlockAccessList>>,
        parent_header: Option<BlockHeader>,
        collect_witness: bool,
    ) -> Result<Option<ExecutionWitness>, ChainError> {
        let persist_start = self
            .telemetry_active()
            .then(|| self.try_persist_stats_snapshot())
            .flatten();
        let (result, deferred_logs) = self.add_block_pipeline_from_payload_with_telemetry(
            block,
            bal,
            parent_header,
            collect_witness,
            PayloadTelemetry {
                is_payload: true,
                persist_start,
                ..Default::default()
            },
        );
        if let Some(logs) = deferred_logs {
            logs.emit();
        }
        result
    }

    /// Same as [`Self::add_block_pipeline_from_payload`], carrying ingress/queue-wait timings
    /// from the Engine API for zero-allocation per-block correlation telemetry, and returning
    /// any deferred performance/correlation logs so the executor can emit them *after*
    /// notifying the Auth-RPC caller.
    pub fn add_block_pipeline_from_payload_with_telemetry(
        &self,
        block: Block,
        bal: Option<Arc<BlockAccessList>>,
        parent_header: Option<BlockHeader>,
        collect_witness: bool,
        mut telemetry: PayloadTelemetry,
    ) -> (
        Result<Option<ExecutionWitness>, ChainError>,
        Option<DeferredBlockLogs>,
    ) {
        let _fg_guard = self.enter_foreground_activity();
        telemetry.is_payload = true;
        let (_, witness, result, deferred_logs) = match self.add_block_pipeline_inner(
            block,
            bal,
            collect_witness,
            None,
            parent_header,
            BodyCheck::DerivedFromBody,
            telemetry,
        ) {
            Ok(outcome) => outcome,
            Err(err) => return (Err(err), None),
        };
        if let Err(err) = result {
            return (Err(err), deferred_logs);
        }
        if !collect_witness {
            return (Ok(None), deferred_logs);
        }
        let witness_res = witness.map(Some).ok_or_else(|| {
            ChainError::Custom("Block executed with witness collection but produced none".into())
        });
        (witness_res, deferred_logs)
    }

    /// Same as [`add_block_pipeline`] but returns the execution witness produced
    /// while importing the block.
    pub fn add_block_pipeline_with_witness(
        &self,
        block: Block,
        bal: Option<Arc<BlockAccessList>>,
    ) -> Result<ExecutionWitness, ChainError> {
        let (_, witness, result, deferred_logs) = self.add_block_pipeline_inner(
            block,
            bal,
            true,
            None,
            None,
            BodyCheck::Verify,
            PayloadTelemetry::default(),
        )?;
        if let Some(logs) = deferred_logs {
            logs.emit();
        }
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
        block: Block,
        bal: Option<Arc<BlockAccessList>>,
        force_witness: bool,
        commit_depth: Option<usize>,
        parent_header: Option<BlockHeader>,
        body_check: BodyCheck,
        payload_telemetry: PayloadTelemetry,
    ) -> Result<AddBlockPipelineInnerResult, ChainError> {
        // Capture setup clock, thread-local trie-wait baseline, and persist backlog before
        // touching parent state or executing — only when Prometheus metrics or performance
        // logs are enabled so disabled builds incur zero extra clock/atomic/TLS reads.
        let telemetry_active = self.telemetry_active();
        let setup_start =
            telemetry_active.then(|| payload_telemetry.dequeued_at.unwrap_or_else(Instant::now));
        let import_trie_wait_before_us = self
            .options
            .perf_logs_enabled
            .then(ethrex_storage::thread_trie_root_wait_us);
        // For `engine_newPayload`, preserve the dequeue-time sample as-is (omitting backlog
        // rather than re-sampling later if the bounded seqlock retry returned `None`).
        let persist_start = if telemetry_active {
            if payload_telemetry.is_payload {
                payload_telemetry.persist_start
            } else {
                self.storage.persist_stats().try_snapshot()
            }
        } else {
            None
        };

        // Validate if it can be the new head and find the parent. The engine path has
        // already read the parent while deciding whether the block is executable, so
        // it hands it over rather than having it read again here; anything it passes
        // is verified against the block's own parent hash before being trusted.
        let parent_header = match parent_header {
            Some(header) if header.hash() == block.header.parent_hash => header,
            _ => match find_parent_header(&block.header, &self.storage) {
                Ok(header) => header,
                Err(_) => {
                    // If the parent is not present, we store it as pending.
                    self.storage.add_pending_block(block)?;
                    return Err(ChainError::ParentNotFound);
                }
            },
        };

        // Decided before execution because `parent_header` is moved below; the banner
        // itself is only logged once the block is stored.
        let parent_state_root = parent_header.state_root;
        let parent_gas_used = parent_header.gas_used;
        let parent_hash = parent_header.hash();
        let is_first_amsterdam_block = matches!(self.options.r#type, BlockchainType::L1)
            && !glamsterdam::shown()
            && glamsterdam::is_first_amsterdam_block(
                &self.storage.get_chain_config(),
                parent_header.timestamp,
                block.header.timestamp,
            );

        let should_store_witness = self.options.precompute_witnesses && self.is_synced();
        let collect_witness = should_store_witness || force_witness;
        // A witness only stored for later requests is built on the witness thread once the
        // block is imported; one the caller gets back is built here.
        let background_witness =
            should_store_witness && !force_witness && self.witness_worker.is_some();
        // Execution logs its reads here, above the block's caches (see `execute_block_pipeline`).
        let witness_log = collect_witness.then(WitnessReadLog::default);

        // Pin an extendable parent state snapshot ONCE before execution and share it across
        // execution (`StoreVmDatabase::from_state_view`), merkleization (`TrieReadContext`), and
        // witness generation. If the parent state is absent, orphaned, or an unextendable
        // empty-root fork over non-empty disk, return `ChainError::ParentStateNotFound`; once
        // pinned, every pipeline stage reads the exact same consistent snapshot regardless of
        // subsequent flushes.
        let parent_state_view = Arc::new(
            self.storage
                .extendable_state_view(parent_state_root)?
                .ok_or(ChainError::ParentStateNotFound)?,
        );
        let parent_trie_ctx = parent_state_view.trie_read_context();
        let witness_trie_ctx = collect_witness.then(|| parent_trie_ctx.clone());

        let vm_db = StoreVmDatabase::from_state_view(
            self.storage.clone(),
            parent_header.clone(),
            parent_state_view,
        );
        let vm = self.new_evm_pooled(vm_db)?;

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
            vm_exec_bounds,
            warmer_timing,
            merkle_trie_wait_us,
            flat_state_changes,
        ) = {
            self.execute_block_pipeline(
                &block,
                &parent_header,
                parent_trie_ctx,
                vm,
                bal,
                witness_log.clone(),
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

        // Validate the computed state root and re-check parent extendability BEFORE generating or
        // persisting any witness/BAL artifacts so neither an invalid block nor a block whose parent
        // detached mid-flight can ever publish cached artifacts into storage.
        validate_state_root(&block.header, account_updates_list.state_trie_hash)?;
        if !self.storage.can_extend_state_root(parent_state_root)? {
            return Err(ChainError::ParentStateNotFound);
        }

        let mut witness = None;
        let mut generated_witness_to_store = None;
        let mut background_witness_job = None;
        if let Some(log) = witness_log
            && let Some(account_updates) = accumulated_updates
            && let Some(trie_ctx) = witness_trie_ctx
        {
            let reads = log
                .take()
                .map_err(|e| ChainError::WitnessGeneration(e.to_string()))?;
            let inputs = witness::WitnessInputs::new(&block, account_updates, reads);
            if background_witness {
                background_witness_job = Some((trie_ctx, inputs));
            } else {
                let generated_witness =
                    witness::collect_witness_parts(&self.storage, &trie_ctx, inputs)?
                        .into_execution_witness(self.storage.get_chain_config())?;
                // Release the pinned parent snapshot before checking extendability or
                // persisting the witness/block.
                drop(trie_ctx);
                // Re-check parent extendability after witness generation before persisting any
                // artifact or staging the block.
                if !self.storage.can_extend_state_root(parent_state_root)? {
                    return Err(ChainError::ParentStateNotFound);
                }
                match (should_store_witness, force_witness) {
                    (true, true) => {
                        witness = Some(generated_witness.clone());
                        generated_witness_to_store = Some(generated_witness);
                    }
                    (true, false) => {
                        generated_witness_to_store = Some(generated_witness);
                    }
                    (false, true) => {
                        witness = Some(generated_witness);
                    }
                    (false, false) => {}
                }
            }
        };

        // Store any validated witness BEFORE staging the block (matching baseline error timing so
        // a witness serialization/DB failure fails before staging block data or queuing trie
        // updates).
        if let Some(w) = generated_witness_to_store {
            self.storage.store_witness(block_hash, block_number, w)?;
        }

        // Pre-compute and persist the validated BAL before `block` is moved into storage.
        let effective_bal = self
            .storage
            .get_chain_config()
            .is_amsterdam_activated(block.header.timestamp)
            .then(|| produced_bal.as_ref().or(input_bal.as_deref()))
            .flatten();
        let encoded_bal = effective_bal.map(RLPEncode::encode_to_vec);
        let _bal_size_bytes = encoded_bal.as_ref().map_or(0, Vec::len);
        if let Some(encoded) = encoded_bal
            && let Err(err) = self
                .storage
                .store_block_access_list_encoded(block_hash, encoded)
        {
            warn!("Failed to store block access list for block {block_hash}: {err}");
        }

        let result = self.store_block_with_depth_and_parent_root(
            block,
            account_updates_list,
            res,
            commit_depth,
            Some(parent_state_root),
        );
        // Only a block whose state root checked out moves the flat state cache.
        if result.is_ok()
            && let Some(changes) = flat_state_changes
        {
            self.flat_state.enqueue_internal(changes);
        }
        // Hand the witness to its thread only for a stored block, registering its build first:
        // a request for it from the moment the payload is answered waits for that build.
        if result.is_ok()
            && let Some((trie_ctx, inputs)) = background_witness_job
            && let Some(worker) = &self.witness_worker
            && let Some(publisher) = self.storage.witness_cache().begin(block_hash)
        {
            worker.submit(witness::WitnessJob {
                publisher,
                block_number,
                trie_ctx,
                inputs,
                queued_at: Instant::now(),
            });
        }

        let perf_logs = if let Some(setup_start) = setup_start {
            let stored = Instant::now();
            let (exec_start_instant, vm_exec_end_instant) =
                vm_exec_bounds.unwrap_or((instants[2], instants[4]));
            let instants = [
                instants[0],
                instants[1],
                instants[2],
                exec_start_instant,
                vm_exec_end_instant,
                instants[3],
                instants[4],
                instants[5],
                stored,
            ];
            let timings =
                PipelineTimings::from_instants(gas_used, setup_start, warmer_timing, instants);
            let source = if payload_telemetry.is_payload {
                ethrex_metrics::ImportSource::NewPayload
            } else {
                ethrex_metrics::ImportSource::Pipeline
            };

            // Observe completed-import gauges and histograms only when storage succeeded so
            // `block_phase_ms` and `block_total_by_gas_tier_ms` count the exact same
            // population (and retries never double-count). `persist_backlog_at_block_start`
            // is omitted when the bounded seqlock snapshot returned `None`.
            if result.is_ok() {
                metrics!(
                    METRICS_BLOCKS.set_block_number(block_number);
                    METRICS_BLOCKS.set_latest_gas_used(gas_used as f64);
                    METRICS_BLOCKS.set_latest_block_gas_limit(gas_limit as f64);
                    METRICS_BLOCKS.set_latest_gigagas(timings.throughput);
                    METRICS_BLOCKS.set_transaction_count(transactions_count as i64);
                    METRICS_BLOCKS.set_validate_ms(timings.validate_ms);
                    METRICS_BLOCKS.set_execution_ms(timings.exec_ms);
                    METRICS_BLOCKS.set_merkle_concurrent_ms(timings.merkle_concurrent_ms);
                    METRICS_BLOCKS.set_merkle_drain_ms(timings.merkle_drain_ms);
                    METRICS_BLOCKS.set_merkle_ms(timings.merkle_total_ms);
                    METRICS_BLOCKS.observe_block_phases(
                        source,
                        timings.setup_ms,
                        timings.validate_ms,
                        timings.exec_ms,
                        timings.merkle_drain_ms,
                        timings.store_ms,
                        timings.total_ms,
                    );
                    METRICS_BLOCKS.observe_block_total_by_gas_tier_ms(
                        source,
                        gas_used,
                        timings.total_ms,
                    );
                    if let Some(snap) = persist_start {
                        METRICS_BLOCKS.observe_persist_backlog_at_block_start(
                            source,
                            snap.backlog,
                        );
                    }
                    METRICS_BLOCKS.set_merkle_overlap_pct(timings.overlap_pct);
                    METRICS_BLOCKS.set_store_ms(timings.store_ms);
                    METRICS_BLOCKS.set_warmer_ms(timings.warmer_ms);
                    METRICS_BLOCKS.set_warmer_early_ms(timings.warmer_early_ms);
                );
            }

            if self.options.perf_logs_enabled {
                let correlation = if result.is_ok() {
                    let import_trie_wait_us = ethrex_storage::thread_trie_root_wait_us()
                        .saturating_sub(import_trie_wait_before_us.unwrap_or(0))
                        .saturating_add(merkle_trie_wait_us);
                    let trie_root_wait_ms = (import_trie_wait_us as f64 / 1000.0)
                        + (payload_telemetry.pre_enqueue_trie_wait.as_secs_f64() * 1000.0);
                    let queue_wait_ms = payload_telemetry
                        .queue_wait
                        .map(|d| d.as_secs_f64() * 1000.0);
                    let persist_backlog = persist_start.map(|s| s.backlog);
                    correlation_sample_reason(
                        block_number,
                        gas_used,
                        timings.total_ms,
                        queue_wait_ms,
                        persist_backlog,
                        trie_root_wait_ms,
                    )
                    .map(|sample_reason| {
                        let pre_enqueue_ms = payload_telemetry
                            .pre_enqueue
                            .map(|d| d.as_secs_f64() * 1000.0);
                        let persist_last_ms = persist_start
                            .filter(|s| s.completed_blocks > 0)
                            .map(|s| s.last_block_persist.as_secs_f64() * 1000.0);
                        let persist_queue_wait_ms = persist_start
                            .filter(|s| s.completed_blocks > 0)
                            .map(|s| s.last_block_queue_wait.as_secs_f64() * 1000.0);
                        let restart_age_s = ethrex_metrics::restart_age_secs_at(
                            payload_telemetry.ingress_at.unwrap_or(setup_start),
                        );
                        BlockCorrelationRecord {
                            sample_reason,
                            source,
                            block_number,
                            block_hash,
                            parent_hash,
                            gas_used,
                            parent_gas_used,
                            restart_age_s,
                            pre_enqueue_ms,
                            queue_wait_ms,
                            persist_backlog,
                            persist_last_ms,
                            persist_queue_wait_ms,
                            trie_root_wait_ms,
                            setup_ms: timings.setup_ms,
                            validate_ms: timings.validate_ms,
                            exec_ms: timings.exec_ms,
                            merkle_concurrent_ms: timings.merkle_concurrent_ms,
                            merkle_drain_ms: timings.merkle_drain_ms,
                            store_ms: timings.store_ms,
                            total_ms: timings.total_ms,
                        }
                    })
                } else {
                    None
                };
                Some(DeferredPerfLogs {
                    gas_used,
                    gas_limit,
                    block_number,
                    block_hash,
                    transactions_count,
                    merkle_queue_length,
                    timings,
                    correlation,
                })
            } else {
                None
            }
        } else {
            None
        };

        let first_amsterdam_block =
            (is_first_amsterdam_block && result.is_ok()).then_some((block_number, block_hash));
        let deferred_logs =
            (perf_logs.is_some() || first_amsterdam_block.is_some()).then_some(DeferredBlockLogs {
                perf_logs,
                first_amsterdam_block,
            });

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

        Ok((produced_bal, witness, result, deferred_logs))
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
        let interval = stored.duration_since(since).as_secs_f64() * 1000.0;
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
                (end.duration_since(init).as_secs_f64() * 1000.0 / total * 100.0).round()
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
        timings: PipelineTimings,
    ) {
        if timings.total_ms == 0.0 {
            return;
        }

        let as_mgas = gas_used as f64 / 1e6;
        let PipelineTimings {
            setup_ms,
            validate_ms,
            exec_ms,
            merkle_concurrent_ms,
            merkle_drain_ms,
            overlap_pct,
            store_ms,
            warmer_ms,
            warmer_early_ms,
            merkle_start_delay_ms,
            total_ms,
            throughput,
            ..
        } = timings;

        // Determine bottleneck (effective time for each phase)
        // For merkle, only count the drain time (concurrent time overlaps with exec)
        let phases = [
            ("setup", setup_ms),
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
        let gas_pct = if gas_limit > 0 {
            (gas_used as f64 / gas_limit as f64 * 100.0).round() as u64
        } else {
            0
        };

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

        info!(
            "[METRIC] BLOCK {} {:#x} | {:.3} Ggas/s | {:.2} ms | {} txs | {:.0} Mgas ({}%)",
            block_number, block_hash, throughput, total_ms, transactions_count, as_mgas, gas_pct
        );
        info!(
            "  |- setup:    {:>7.2} ms  ({:>2}%){}",
            setup_ms,
            pct(setup_ms),
            bottleneck_marker("setup")
        );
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
        self.add_blocks_in_batch_inner(blocks, bals, cancellation_token, BodyCheck::Verify)
            .await
    }

    /// Same as [`add_blocks_in_batch`] for callers that already ran `validate_block_body`
    /// on every block in `blocks`.
    pub async fn add_blocks_in_batch_verified(
        &self,
        blocks: Vec<Block>,
        bals: &[Option<BlockAccessList>],
        cancellation_token: CancellationToken,
    ) -> Result<(), (ChainError, Option<BatchBlockProcessingFailure>)> {
        self.add_blocks_in_batch_inner(blocks, bals, cancellation_token, BodyCheck::DerivedFromBody)
            .await
    }

    async fn add_blocks_in_batch_inner(
        &self,
        blocks: Vec<Block>,
        bals: &[Option<BlockAccessList>],
        cancellation_token: CancellationToken,
        body_check: BodyCheck,
    ) -> Result<(), (ChainError, Option<BatchBlockProcessingFailure>)> {
        debug_assert!(
            bals.is_empty() || bals.len() == blocks.len(),
            "bals must be empty or aligned with blocks (bals={}, blocks={})",
            bals.len(),
            blocks.len(),
        );

        let mut last_valid_hash = blocks
            .first()
            .map(|block| block.header.parent_hash)
            .unwrap_or_default();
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

            let block_hash = block.hash();
            let block_number = block.header.number;
            let block_gas_limit = block.header.gas_limit;
            let block_gas_used = block.header.gas_used;
            let block_tx_count = block.body.transactions.len();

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
                        block.header.block_access_list_hash,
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
            if let Err(err) = self.add_block_pipeline_bounded_with_body_check(
                block,
                bal,
                DB_COMMIT_THRESHOLD,
                body_check,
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

        let transaction = Transaction::EIP4844Transaction(transaction);
        let hash = transaction.hash(&NativeCrypto);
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
        let wrapper_len = transaction.encode_canonical_len() + blobs_bundle.length();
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
        let blobs_bundle = if let Transaction::EIP4844Transaction(transaction) = &transaction {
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

        let sender = transaction.sender(&NativeCrypto)?;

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
            .validate_transaction(&transaction, sender)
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

        let mempool_tx = MempoolTransaction::new(transaction, sender);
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

    /// Synchronous counterpart of [`Self::add_transaction_to_pool`] for callers already
    /// running off the async executor (such as bounded P2P admission blocking workers).
    ///
    /// Always marks the transaction for P2P broadcast (`broadcast = true`); local-RPC
    /// submissions that must honor `BlockchainOptions::private_mempool` MUST continue to
    /// use [`Self::add_local_transaction_to_pool`].
    pub fn add_transaction_to_pool_sync(
        &self,
        transaction: Transaction,
    ) -> Result<H256, MempoolError> {
        self.add_transaction_to_pool_inner_sync(transaction, true)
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

    fn prepare_regular_tx_admission(
        &self,
        transaction: &Transaction,
        broadcast: bool,
    ) -> Result<Option<(H256, Address)>, MempoolError> {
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
        let hash = transaction.hash(&NativeCrypto);
        if self.mempool.contains_tx(hash)? {
            if !broadcast {
                warn!(%hash, "tx already public; --mempool.private cannot retroactively un-broadcast");
            }
            return Ok(None);
        }
        let sender = transaction.sender(&NativeCrypto)?;
        Ok(Some((hash, sender)))
    }

    fn insert_validated_regular_tx(
        &self,
        hash: H256,
        sender: Address,
        transaction: Transaction,
        broadcast: bool,
        frame_reservation: Option<FramePaymasterReservation>,
        sender_admission: Option<SenderAdmission>,
    ) -> Result<H256, MempoolError> {
        let mempool_tx = MempoolTransaction::new(transaction, sender);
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

    async fn add_transaction_to_pool_inner(
        &self,
        transaction: Transaction,
        broadcast: bool,
    ) -> Result<H256, MempoolError> {
        let Some((hash, sender)) = self.prepare_regular_tx_admission(&transaction, broadcast)?
        else {
            return Ok(transaction.hash(&NativeCrypto));
        };
        // Validate transaction. The returned `sender_admission` carries the
        // per-sender gate inputs, re-checked atomically inside `add_transaction`,
        // which also removes whatever occupies the sender's nonce slot (any tx
        // type) under the same lock, so replacement detection, the gates, the
        // removal, and the insert are one atomic scope (#6938). For a frame tx
        // the removal happens only after the locked paymaster re-check, so a
        // rejected fee-bump leaves the original pending tx intact.
        let (frame_reservation, sender_admission) =
            self.validate_transaction(&transaction, sender).await?;

        self.insert_validated_regular_tx(
            hash,
            sender,
            transaction,
            broadcast,
            frame_reservation,
            sender_admission,
        )
    }

    fn add_transaction_to_pool_inner_sync(
        &self,
        transaction: Transaction,
        broadcast: bool,
    ) -> Result<H256, MempoolError> {
        let Some((hash, sender)) = self.prepare_regular_tx_admission(&transaction, broadcast)?
        else {
            return Ok(transaction.hash(&NativeCrypto));
        };
        let (frame_reservation, sender_admission) =
            self.validate_transaction_sync(&transaction, sender)?;

        self.insert_validated_regular_tx(
            hash,
            sender,
            transaction,
            broadcast,
            frame_reservation,
            sender_admission,
        )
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

    /// Advances the FCU mempool-maintenance generation immediately upon a canonical head
    /// transition (holding `eviction_lock` so any in-flight sweep from an older head cannot
    /// evict transactions after a reorg) and drops any stale queued maintenance work.
    pub fn invalidate_fcu_pool_maintenance(&self) -> u64 {
        let (generation, _) = self.invalidate_fcu_pool_maintenance_returning_pending();
        generation
    }

    pub(crate) fn invalidate_fcu_pool_maintenance_returning_pending(
        &self,
    ) -> (u64, Option<FcuMaintenanceWork>) {
        let _evict = self
            .fcu_maintenance
            .eviction_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut state = self
            .fcu_maintenance
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.generation = state.generation.wrapping_add(1);
        let prev_pending = state.pending.take().map(|(_, work)| work);
        (state.generation, prev_pending)
    }

    pub(crate) fn restore_fcu_pool_maintenance_if_unchanged(
        &self,
        expected_generation: u64,
        work: FcuMaintenanceWork,
    ) {
        let mut state = self
            .fcu_maintenance
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if state.generation == expected_generation && state.pending.is_none() && state.running {
            state.pending = Some((expected_generation, work));
        }
    }

    /// Schedules best-effort post-FCU mempool housekeeping (`remove_stale_txs` and EIP-8141
    /// frame-tx revalidation) on a single coalesced background blocking worker for the head
    /// transition identified by `generation` (obtained from [`Self::invalidate_fcu_pool_maintenance`]).
    ///
    /// Ignores stale generations so an older enqueue can never overwrite a newer head, and
    /// guarantees at most one worker is ever running concurrently.
    pub fn enqueue_fcu_pool_maintenance(self: &Arc<Self>, generation: u64, block: Block) {
        self.enqueue_fcu_pool_maintenance_work(
            generation,
            FcuMaintenanceWork::Block(Box::new(block)),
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
            let blockchain = Arc::clone(self);
            tokio::task::spawn_blocking(move || blockchain.run_fcu_pool_maintenance_loop());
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
            let block = match work {
                FcuMaintenanceWork::Block(block) => *block,
                FcuMaintenanceWork::DeferredHash(head_hash) => {
                    match self.remove_head_transactions_for_generation(head_hash, generation) {
                        Ok(Some(block)) => block,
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

            if let Err(err) = self.remove_stale_txs_for_generation(&block.header, Some(generation))
            {
                warn!("Failed to prune stale txs from mempool after fork choice: {err}");
            }
            if self.current_fcu_generation() != generation {
                continue;
            }
            if let Err(err) = self.revalidate_frame_txs_for_generation(&block, Some(generation)) {
                warn!(
                    "Failed to revalidate pending frame txs from mempool after fork choice: {err}"
                );
            }
        }
    }

    /// Reads head block `head_hash` and removes its transactions from the pool, as
    /// [`Self::remove_block_transactions_from_pool`] does, unless the head changed since
    /// `generation`. Returns the block, or `None` when it is not stored (expected in a
    /// reconstructed network) or the head changed.
    fn remove_head_transactions_for_generation(
        &self,
        head_hash: BlockHash,
        generation: u64,
    ) -> Result<Option<Block>, StoreError> {
        if self.current_fcu_generation() != generation {
            return Ok(None);
        }
        let Some(block) = self.storage.get_block_by_hash_sync(head_hash)? else {
            warn!(
                "Couldn't get block by hash to remove transactions from the mempool. This is expected in a reconstruted network"
            );
            return Ok(None);
        };
        // Hashed before taking the eviction lock, which an FCU waits on.
        let hashes: Vec<H256> = block
            .body
            .transactions
            .iter()
            .map(|tx| tx.hash(&NativeCrypto))
            .collect();
        let _evict = self
            .fcu_maintenance
            .eviction_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if self.current_fcu_generation() != generation {
            return Ok(None);
        }
        self.mempool.remove_included_transactions(hashes)?;
        Ok(Some(block))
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
            let _evict = self
                .fcu_maintenance
                .eviction_lock
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if self.current_fcu_generation() != expected_gen {
                return Ok(());
            }
            return self.mempool.remove_txs_below_nonce(&stale);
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
        self.revalidate_frame_txs_for_generation(block, None)
    }

    fn revalidate_frame_txs_for_generation(
        &self,
        block: &Block,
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
        let vm_db = match StoreVmDatabase::new(self.storage.clone(), block.header.clone()) {
            Ok(vm_db) => Some(vm_db),
            Err(err) => {
                warn!("Failed to build head-state VM for frame-tx revalidation: {err}");
                None
            }
        };

        let remove_if_current = |hash: &H256| -> Result<bool, StoreError> {
            if let Some(expected_gen) = expected_generation {
                let _evict = self
                    .fcu_maintenance
                    .eviction_lock
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if self.current_fcu_generation() != expected_gen {
                    return Ok(false);
                }
                self.mempool.remove_transaction(hash)?;
                Ok(true)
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
                .is_some_and(|deadline| deadline < block.header.timestamp)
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
                    match vm.simulate_frame_validation_prefix(&tx, &block.header, &prefix, None) {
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
        let Some(ctx) = self.validate_transaction_stateless(tx, sender)? else {
            return Ok((None, None));
        };
        let maybe_sender_acc_info = self.storage.get_account_info(ctx.header_no, sender).await?;
        let (pending_paymaster, sender_admission) =
            self.validate_transaction_with_sender(tx, sender, &ctx, maybe_sender_acc_info)?;
        let frame_reservation = match pending_paymaster {
            Some(pm) => {
                let is_canonical = if FRAME_CANONICAL_PAYMASTER_CODE_HASH == H256::zero() {
                    pm.code_is_canonical
                } else {
                    let paymaster_code = self
                        .storage
                        .get_code_by_account_address(ctx.header_no, pm.paymaster)
                        .await?
                        .map(|code| code.code_bytes())
                        .unwrap_or_default();
                    pm.code_is_canonical || is_canonical_paymaster(&paymaster_code)
                };
                let paymaster_balance = self
                    .storage
                    .get_account_info(ctx.header_no, pm.paymaster)
                    .await?
                    .map(|info| info.balance)
                    .unwrap_or_else(U256::zero);
                Some(self.finalize_frame_paymaster_reservation(
                    pm,
                    is_canonical,
                    paymaster_balance,
                )?)
            }
            None => None,
        };
        Ok((frame_reservation, sender_admission))
    }

    /// Synchronous counterpart of [`Self::validate_transaction`] for callers already running
    /// off the async executor. Shares the exact stateless, account, EIP-3607, replacement,
    /// cumulative-balance, gap, and frame-simulation logic while reading head state via sync
    /// store readers.
    pub fn validate_transaction_sync(
        &self,
        tx: &Transaction,
        sender: Address,
    ) -> Result<(Option<FramePaymasterReservation>, Option<SenderAdmission>), MempoolError> {
        let Some(ctx) = self.validate_transaction_stateless(tx, sender)? else {
            return Ok((None, None));
        };
        let maybe_sender_acc_info = self.storage.get_account_info_sync(ctx.header_no, sender)?;
        let (pending_paymaster, sender_admission) =
            self.validate_transaction_with_sender(tx, sender, &ctx, maybe_sender_acc_info)?;
        let frame_reservation = match pending_paymaster {
            Some(pm) => {
                let is_canonical = if FRAME_CANONICAL_PAYMASTER_CODE_HASH == H256::zero() {
                    pm.code_is_canonical
                } else {
                    let paymaster_code = self
                        .storage
                        .get_code_by_account_address_sync(ctx.header_no, pm.paymaster)?
                        .map(|code| code.code_bytes())
                        .unwrap_or_default();
                    pm.code_is_canonical || is_canonical_paymaster(&paymaster_code)
                };
                let paymaster_balance = self
                    .storage
                    .get_account_info_sync(ctx.header_no, pm.paymaster)?
                    .map(|info| info.balance)
                    .unwrap_or_else(U256::zero);
                Some(self.finalize_frame_paymaster_reservation(
                    pm,
                    is_canonical,
                    paymaster_balance,
                )?)
            }
            None => None,
        };
        Ok((frame_reservation, sender_admission))
    }

    fn validate_transaction_stateless(
        &self,
        tx: &Transaction,
        sender: Address,
    ) -> Result<Option<ValidatedTxHeadContext>, MempoolError> {
        // On an L1 node, reject L2-only transaction types (FeeToken 0x7d,
        // PrivilegedL2 0x7e). They are valid only on L2; admitting them to an L1
        // pool diverges from other L1 clients. The block-import path rejects them
        // via the same `is_l2_only()` guard (#6752); this is the mempool-ingress
        // side. Gated on L1 so the shared admission path still serves L2.
        if matches!(self.options.r#type, BlockchainType::L1) && tx.tx_type().is_l2_only() {
            return Err(MempoolError::L2OnlyTransactionType);
        }

        if matches!(tx, &Transaction::PrivilegedL2Transaction(_)) {
            return Ok(None);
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
                tx.hash(&NativeCrypto),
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

        Ok(Some(ValidatedTxHeadContext {
            header_no,
            header,
            chain_id: config.chain_id,
            is_frame_tx,
            tx_cost,
        }))
    }

    fn validate_transaction_with_sender(
        &self,
        tx: &Transaction,
        sender: Address,
        ctx: &ValidatedTxHeadContext,
        maybe_sender_acc_info: Option<ethrex_common::types::AccountInfo>,
    ) -> Result<(Option<PendingFramePaymasterCheck>, Option<SenderAdmission>), MempoolError> {
        let nonce = tx.nonce();
        let is_frame_tx = ctx.is_frame_tx;
        let tx_cost = ctx.tx_cost;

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
        let tx_to_replace_hash = self.mempool.find_tx_to_replace(
            sender,
            nonce,
            tx,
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
            .is_some_and(|chain_id| chain_id != ctx.chain_id)
        {
            return Err(MempoolError::InvalidChainId(ctx.chain_id));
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

        let mut pending_paymaster: Option<PendingFramePaymasterCheck> = None;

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
            let vm_db = StoreVmDatabase::new(self.storage.clone(), ctx.header.clone())
                .map_err(|err| MempoolError::FrameTxValidationFailed(err.to_string()))?;
            let mut vm = self
                .new_evm(vm_db)
                .map_err(|err| MempoolError::FrameTxValidationFailed(err.to_string()))?;
            // OQ1: no canonical paymaster bytecode is resolvable, so no canonical
            // code hash is passed (the canonical-pay-frame exemption never fires).
            let outcome = vm
                .simulate_frame_validation_prefix(tx, &ctx.header, &prefix, None)
                .map_err(|err| MempoolError::FrameTxValidationFailed(err.to_string()))?;
            if !outcome.passed {
                return Err(MempoolError::FrameTxValidationFailed(
                    outcome
                        .violation
                        .unwrap_or_else(|| "validation prefix did not pass".to_string()),
                ));
            }

            if let Some((paymaster, code_is_canonical)) = outcome.accessed_paymaster {
                pending_paymaster = Some(PendingFramePaymasterCheck {
                    paymaster,
                    code_is_canonical,
                    max_cost: outcome.reservation_ceiling,
                    is_fee_bump_replacement: tx_to_replace_hash.is_some(),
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

        Ok((pending_paymaster, sender_admission))
    }

    fn finalize_frame_paymaster_reservation(
        &self,
        pm: PendingFramePaymasterCheck,
        is_canonical: bool,
        paymaster_balance: U256,
    ) -> Result<FramePaymasterReservation, MempoolError> {
        let reserved = self.mempool.reserved_pending_cost(pm.paymaster)?;

        // Fee-bump exemption: a same-nonce replacement removes the old tx
        // (releasing its reservation and noncanonical slot) before the new
        // one is inserted. This UNLOCKED pre-filter still counts the old
        // tx's reservation, so it would falsely reject the bump on both
        // availability and the per-paymaster limit. Skip the whole
        // pre-filter for replacements; the locked re-check in
        // `add_transaction` runs AFTER the old tx is removed and is the
        // authoritative guard. The pre-filter only avoids running the EVM
        // simulation's downstream work for clearly-rejectable fresh txs.
        if !pm.is_fee_bump_replacement {
            if is_canonical {
                // Canonical paymaster: balance minus reservations minus the
                // pending withdrawal amount (OQ3: ethrex has no paymaster
                // withdrawal queue, so the withdrawal amount is treated as
                // 0) must cover the max cost.
                let withdrawal_amount = U256::zero();
                let available = paymaster_balance
                    .saturating_sub(reserved)
                    .saturating_sub(withdrawal_amount);
                if available < pm.max_cost {
                    return Err(MempoolError::FrameTxPaymasterUnderfunded);
                }
            } else {
                // Non-canonical paymaster: balance minus reservations must
                // cover the max cost, AND at most
                // FRAME_TX_MAX_PENDING_NONCANONICAL_PAYMASTER pending txs
                // may be sponsored by this paymaster.
                let available = paymaster_balance.saturating_sub(reserved);
                if available < pm.max_cost {
                    return Err(MempoolError::FrameTxPaymasterUnderfunded);
                }
                if self.mempool.noncanonical_paymaster_pending(pm.paymaster)?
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
        Ok(FramePaymasterReservation {
            paymaster: pm.paymaster,
            reserved_cost: pm.max_cost,
            is_canonical,
            paymaster_balance,
        })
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
        self.snap_syncing.store(needs, Ordering::SeqCst);
        if needs {
            self.foreground.cancel_active_slice();
        }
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

    fn new_evm_pooled<D: VmDatabase + 'static>(&self, vm_db: D) -> Result<Evm, EvmError> {
        new_evm_pooled(&self.options.r#type, vm_db)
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

/// Returns `true` iff `CachingDatabase::cached_account_state(block_cache, addr)` is certified
/// to match `parent_state_root` even across concurrent FCU trie-layer disk commits:
/// - `StateRootProvenance::Pinned(root)`: valid iff `root == parent_state_root` (immune to
///   routine disk commits while strictly rejecting mismatched/reorged roots or mismatched
///   attached flat-state views).
/// - `StateRootProvenance::Live(root)`: valid iff `root == parent_state_root` and no trie-layer
///   disk commit overlapped (`trie_ctx.live_reads_consistent_since(cache_commit_gen)`).
/// - `StateRootProvenance::Unverified`: always `false` (unknown, synthetic, overlaid, or
///   uncertified flat-state sources never supply parent hints).
fn parent_state_cache_consistent(
    block_cache: &CachingDatabase,
    trie_ctx: &TrieReadContext,
    parent_state_root: H256,
    cache_commit_gen: u64,
) -> bool {
    match ethrex_vm::backends::LevmDatabase::state_root_provenance(block_cache) {
        StateRootProvenance::Pinned(root) => root == parent_state_root,
        StateRootProvenance::Live(root) => {
            root == parent_state_root && trie_ctx.live_reads_consistent_since(cache_commit_gen)
        }
        StateRootProvenance::Unverified => false,
    }
}

/// Per-account sharded storage trie owned by a nibble shard worker, paired with exact counts
/// of applied dirty slots and shard-local removal tombstones (in a `BTreeSet` so ingestion never
/// reallocates/rehashes) so drain commit can pack small tries into SIMD batches while committing
/// hot tries incrementally in bounded node/tombstone chunks without monopolizing a worker.
struct ShardStorageTrie {
    trie: Trie,
    dirty_slots: usize,
    tombstones: std::collections::BTreeSet<H256>,
}

impl ShardStorageTrie {
    fn new(trie: Trie) -> Self {
        Self {
            trie,
            dirty_slots: 0,
            tombstones: std::collections::BTreeSet::new(),
        }
    }
}

/// Incremental bounded commit state for a single sharded storage trie, pooling dirty nodes across
/// up to `COLLECT_STORAGE_BATCH_SIZE` tries via `NodeRef::commit_many_sequential_budgeted`
/// (strictly `<= STREAM_COMMIT_NODE_QUANTUM` dirty nodes per claim) and draining shard-local
/// tombstones in `<= STREAM_COMMIT_NODE_QUANTUM` chunks without relocating prior output.
struct PendingStorageCommit {
    prefix: H256,
    root: Box<BranchNode>,
    node_chunks: std::collections::LinkedList<Vec<TrieNode>>,
    tombstones: std::collections::btree_set::IntoIter<H256>,
}

impl PendingStorageCommit {
    fn start(
        prefix: H256,
        mut entry: ShardStorageTrie,
        failed_payload: &mut Option<Box<dyn Send>>,
    ) -> Result<Self, StoreError> {
        let root_node = match entry.trie.root_node() {
            Ok(node) => node,
            Err(err) => {
                park_failed_payload(entry, failed_payload);
                return Err(err.into());
            }
        };
        entry.trie.root = NodeRef::default();
        let root = branchify(
            root_node
                .map(Arc::unwrap_or_clone)
                .unwrap_or_else(|| Node::Branch(Box::default())),
        );
        // `entry.trie.root` is now empty and `insert_untracked`/`remove_untracked` left its
        // internal sets empty, so dropping `entry.trie` releases `TrieDB` inline in O(1).
        drop(entry.trie);
        Ok(Self {
            prefix,
            root,
            node_chunks: std::collections::LinkedList::new(),
            tombstones: entry.tombstones.into_iter(),
        })
    }
}

/// Incremental bounded commit state for an unsharded local storage account whose `< 32` slots
/// have already been applied to `trie`, allowing `NodeRef::commit_many_sequential_budgeted` to
/// pool dirty nodes across up to `COLLECT_STORAGE_BATCH_SIZE` local tries while strictly capping
/// dirty nodes committed per claim to `<= STREAM_COMMIT_NODE_QUANTUM` (even for depth-64 tries).
struct PendingLocalCommit {
    prefix: H256,
    trie: Trie,
    node_chunks: std::collections::LinkedList<Vec<TrieNode>>,
}

/// Incremental bounded commit state for a shard's final state subtrie (`CollectState`),
/// committing at most `STREAM_COMMIT_NODE_QUANTUM` dirty state-trie nodes per claim and then
/// draining `state_tombstones` in `STREAM_COMMIT_NODE_QUANTUM`-sized chunks into `node_chunks`.
struct PendingStateCommit {
    root: Box<BranchNode>,
    node_chunks: std::collections::LinkedList<Vec<TrieNode>>,
    committed_trie_nodes: usize,
    trie_committed: bool,
    tombstones: std::collections::btree_set::IntoIter<H256>,
}

impl PendingStateCommit {
    fn start(
        mut state_trie: Trie,
        tombstones: std::collections::BTreeSet<H256>,
        failed_payload: &mut Option<Box<dyn Send>>,
    ) -> Result<Self, StoreError> {
        let root_node = match state_trie.root_node() {
            Ok(node) => node,
            Err(err) => {
                park_failed_payload((state_trie, tombstones), failed_payload);
                return Err(err.into());
            }
        };
        state_trie.root = NodeRef::default();
        let root = branchify(
            root_node
                .map(Arc::unwrap_or_clone)
                .unwrap_or_else(|| Node::Branch(Box::default())),
        );
        drop(state_trie);
        Ok(Self {
            root,
            node_chunks: std::collections::LinkedList::new(),
            committed_trie_nodes: 0,
            trie_committed: false,
            tombstones: tombstones.into_iter(),
        })
    }

    fn advance(&mut self, index: u8) -> bool {
        if !self.trie_committed {
            let mut chunk = Vec::new();
            self.trie_committed = self.root.choices[index as usize].commit_sequential_budgeted(
                Nibbles::from_hex(vec![index]),
                &mut chunk,
                STREAM_COMMIT_NODE_QUANTUM,
                &NativeCrypto,
            );
            if !chunk.is_empty() {
                self.committed_trie_nodes = self.committed_trie_nodes.saturating_add(chunk.len());
                self.node_chunks.push_back(chunk);
            }
            return self.trie_committed && self.tombstones.len() == 0;
        }
        let mut chunk = Vec::new();
        for key in self.tombstones.by_ref().take(STREAM_COMMIT_NODE_QUANTUM) {
            chunk.push((Nibbles::from_bytes(key.as_bytes()), Vec::new()));
        }
        if !chunk.is_empty() {
            self.node_chunks.push_back(chunk);
        }
        self.tombstones.len() == 0
    }
}

/// Open or get an existing storage trie for the given account prefix using the worker's
/// shared [`TrieReadContext`].
fn get_or_open_storage_trie<'a>(
    storage_tries: &'a mut std::collections::BTreeMap<H256, ShardStorageTrie>,
    trie_ctx: &TrieReadContext,
    handoff: Option<&Arc<ethrex_storage::PrewarmedTrieHandoff>>,
    prefix: H256,
    storage_root: H256,
) -> Result<&'a mut ShardStorageTrie, StoreError> {
    match storage_tries.entry(prefix) {
        std::collections::btree_map::Entry::Occupied(e) => Ok(e.into_mut()),
        std::collections::btree_map::Entry::Vacant(e) => {
            let trie = match handoff {
                Some(h) => {
                    trie_ctx.open_storage_trie_with_handoff(prefix, storage_root, h, true)?
                }
                None => trie_ctx.open_storage_trie(prefix, storage_root)?,
            };
            Ok(e.insert(ShardStorageTrie::new(trie)))
        }
    }
}

/// Prefetch storage trie paths for `keys` into `trie` without mutating any trie nodes or
/// collapsing branches, overlapping `STORAGE_TRIE_NODES` RocksDB reads + RLP decoding with
/// execution while guaranteeing 100% canonical node diffs at finalization.
fn prefetch_storage_keys(trie: &mut Trie, keys: &[H256]) -> Result<(), StoreError> {
    if keys.is_empty() || !trie.root.is_valid() {
        return Ok(());
    }
    let mut sorted_keys = keys.to_vec();
    sorted_keys.sort_unstable();
    sorted_keys.dedup();
    let paths: Vec<Nibbles> = sorted_keys
        .iter()
        .map(|k| Nibbles::from_bytes(k.as_bytes()))
        .collect();
    trie.prefetch_sorted(&paths)?;
    Ok(())
}

/// Apply deduplicated (last-write-wins) final storage slot updates to `trie`.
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
    if slots.len() >= prefetch_threshold && trie.root.is_valid() {
        let paths: Vec<Nibbles> = slots
            .iter()
            .map(|(k, _)| Nibbles::from_bytes(k.as_bytes()))
            .collect();
        trie.prefetch_sorted(&paths)?;
    }
    // Apply deduplicated final slot values in ascending hashed-key order, recording flat-KV
    // tombstones unconditionally on zero writes (matching baseline `HEAD` `apply_storage_slots`
    // and `streaming_worker_promotes_after_observed_idle_flush_and_preserves_tombstones`).
    for &(hashed_key, value) in &slots {
        if value.is_zero() {
            trie.record_pending_removal(hashed_key.as_bytes());
            trie.remove(hashed_key.as_bytes())?;
        } else {
            trie.insert(hashed_key.as_bytes().to_vec(), value.encode_to_vec())?;
        }
    }
    Ok(())
}

/// Per-account buffered sharded storage state owned by a single nibble shard worker.
///
/// Mid-block overlap (`ExecWarming`, `ExecPostWarm`, and `STREAM_STORAGE_FLUSH_BATCH` threshold)
/// prefetches `unprefetched_keys` in chunks of at most `STREAM_STORAGE_FLUSH_BATCH` into
/// `storage_tries[prefix]` via `Trie::prefetch_sorted` (zero trie mutation or branch collapse),
/// while `final_slots` (`BTreeMap`) maintains last-write-wins ordered final slot values with
/// strictly O(log N) worst-case per-slot updates (zero full-table reallocation/rehashing on hot
/// accounts, zero sparse hash gaps on drain, and ascending hashed-key locality during application).
struct ShardedStorageBuffer {
    storage_root: H256,
    final_slots: std::collections::BTreeMap<H256, U256>,
    unprefetched_keys: Vec<H256>,
}

/// Prefetch a bounded chunk from the tail so a large backlog never has to be moved.
fn prefetch_sharded_keys(
    trie: &mut Trie,
    keys: &mut Vec<H256>,
    max_keys: usize,
) -> Result<usize, StoreError> {
    let count = keys.len().min(max_keys).min(STREAM_STORAGE_FLUSH_BATCH);
    let remaining = keys.len() - count;
    prefetch_storage_keys(trie, &keys[remaining..])?;
    keys.truncate(remaining);
    Ok(count)
}

/// Prefetch one chunk of unprefetched keys in `buf` into `storage_tries[prefix]`.
fn prefetch_sharded_buffer(
    storage_tries: &mut std::collections::BTreeMap<H256, ShardStorageTrie>,
    trie_ctx: &TrieReadContext,
    handoff: Option<&Arc<ethrex_storage::PrewarmedTrieHandoff>>,
    prefix: H256,
    buf: &mut ShardedStorageBuffer,
) -> Result<(), StoreError> {
    if buf.unprefetched_keys.is_empty() {
        return Ok(());
    }
    let entry =
        get_or_open_storage_trie(storage_tries, trie_ctx, handoff, prefix, buf.storage_root)?;
    prefetch_sharded_keys(
        &mut entry.trie,
        &mut buf.unprefetched_keys,
        STREAM_STORAGE_FLUSH_BATCH,
    )?;
    Ok(())
}

/// Lazy O(1)-setup chunked finalizer for a single sharded storage buffer during drain so even a
/// single hot account with hundreds of slots performs zero upfront O(N) partition/sort work,
/// scans zero sparse hash-table gaps, and yields every `STREAM_DRAIN_SLOT_QUANTUM` slots while
/// applying deduplicated final slot values in ascending hashed-key order.
struct PendingShardedFinalize {
    prefix: H256,
    unprefetched_keys: Vec<H256>,
    slots: std::collections::btree_map::IntoIter<H256, U256>,
}

/// Maximum per-shard spilled drop items retained when `DROP_SENDER` (`DROP_QUEUE_CAP = 64`) is
/// momentarily full, bounding worst-case retained memory under sustained wipe bursts while still
/// shielding workers from transient `DROP_SENDER` saturation.
const SHARD_DROP_SPILL_CAP: usize = 8;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DropRejectReason {
    QueueFullOrClosed,
    EstimatorsBusy,
    OverBudget,
}

#[derive(Clone, Copy, Debug)]
enum CachedDropSize {
    Unknown,
    Exact(usize),
    /// Largest budget at which a bounded walk already proved this trie exceeds `budget`;
    /// prevents repeated futile walks while the queue's available budget has not grown.
    RejectedOver(usize),
}

enum PendingDropFastBytes {
    Exact(usize),
    Overflow,
    NeedsWalk,
}

/// Bounded incremental worker-side drop item used ONLY when BOTH `DROP_SENDER` (`64` slots) AND
/// the shard's `deferred_garbage` spill (`SHARD_DROP_SPILL_CAP = 8`) are full. Drained at most
/// `STREAM_ROUTING_SLOT_QUANTUM` ops per claim (retrying `DROP_SENDER` first on every claim and
/// yielding immediately on shutdown) BEFORE popping further inbox messages, guaranteeing BOTH
/// bounded retained memory AND bounded per-claim worker work under sustained wipe bursts.
enum PendingWorkerDrop {
    Buffer(ShardedStorageBuffer),
    TrieNodes {
        root: NodeRef,
        stack: Vec<NodeRef>,
        tombstones: std::collections::BTreeSet<H256>,
        size_cache: CachedDropSize,
    },
    PrefixSet(
        std::collections::BTreeMap<H256, u64>,
        std::collections::BTreeMap<u64, H256>,
    ),
}

impl PendingWorkerDrop {
    fn from_trie(mut trie: Trie) -> Self {
        let root = std::mem::take(&mut trie.root);
        // `trie` (including its backing `TrieDB` / `TrieReadContext` handle) drops inline here.
        Self::TrieNodes {
            root,
            stack: Vec::new(),
            tombstones: std::collections::BTreeSet::new(),
            size_cache: CachedDropSize::Unknown,
        }
    }

    fn from_storage_trie(mut st: ShardStorageTrie) -> Self {
        let root = std::mem::take(&mut st.trie.root);
        Self::TrieNodes {
            root,
            stack: Vec::new(),
            tombstones: st.tombstones,
            size_cache: CachedDropSize::Unknown,
        }
    }

    fn from_node_ref(root: NodeRef) -> Self {
        Self::TrieNodes {
            root,
            stack: Vec::new(),
            tombstones: std::collections::BTreeSet::new(),
            size_cache: CachedDropSize::Unknown,
        }
    }

    #[inline]
    fn is_empty(&self) -> bool {
        match self {
            Self::Buffer(buf) => buf.final_slots.is_empty(),
            Self::TrieNodes {
                root,
                stack,
                tombstones,
                ..
            } => !root.is_valid() && stack.is_empty() && tombstones.is_empty(),
            Self::PrefixSet(keys, seqs) => keys.is_empty() && seqs.is_empty(),
        }
    }

    /// Returns `true` when dropping `self` inline is strictly O(1) (at most a single in-memory
    /// trie node with zero in-memory children, and zero tombstones/entries), so offloading to
    /// `DROP_QUEUE` would only add mutex, boxing, and wakeup overhead.
    #[inline]
    fn is_trivial_inline_drop(&self) -> bool {
        match self {
            Self::Buffer(buf) => buf.final_slots.is_empty(),
            Self::TrieNodes {
                root,
                stack,
                tombstones,
                ..
            } => {
                stack.is_empty()
                    && tombstones.is_empty()
                    && match root {
                        NodeRef::Hash(_) => true,
                        NodeRef::Node(node, _) => match node.as_ref() {
                            Node::Leaf(_) => true,
                            Node::Extension(ext) => !matches!(ext.child, NodeRef::Node(_, _)),
                            Node::Branch(branch) => branch
                                .choices
                                .iter()
                                .all(|c| !matches!(c, NodeRef::Node(_, _))),
                        },
                    }
            }
            Self::PrefixSet(keys, seqs) => keys.is_empty() && seqs.is_empty(),
        }
    }

    /// Performs at most `max_ops` incremental deallocation steps; returns `true` when empty.
    fn advance(&mut self, max_ops: usize) -> bool {
        let mut ops = 0usize;
        match self {
            Self::Buffer(buf) => {
                while ops < max_ops && buf.final_slots.pop_first().is_some() {
                    ops += 1;
                }
            }
            Self::TrieNodes {
                root,
                stack,
                tombstones,
                size_cache,
            } => {
                *size_cache = CachedDropSize::Unknown;
                if ops < max_ops && root.is_valid() {
                    stack.push(std::mem::take(root));
                }
                while ops < max_ops {
                    let Some(node_ref) = stack.pop() else {
                        break;
                    };
                    ops += 1;
                    if let NodeRef::Node(arc, _) = node_ref
                        && let Ok(node) = Arc::try_unwrap(arc)
                    {
                        match node {
                            Node::Branch(mut b) => {
                                for choice in &mut b.choices {
                                    let child = std::mem::take(choice);
                                    if matches!(child, NodeRef::Node(_, _)) {
                                        stack.push(child);
                                    }
                                }
                            }
                            Node::Extension(mut e) => {
                                let child = std::mem::take(&mut e.child);
                                if matches!(child, NodeRef::Node(_, _)) {
                                    stack.push(child);
                                }
                            }
                            Node::Leaf(_) => {}
                        }
                    }
                }
                while ops < max_ops && tombstones.pop_first().is_some() {
                    ops += 1;
                }
            }
            Self::PrefixSet(keys, seqs) => {
                while ops < max_ops && keys.pop_first().is_some() {
                    ops += 1;
                }
                while ops < max_ops && seqs.pop_first().is_some() {
                    ops += 1;
                }
            }
        }
        self.is_empty()
    }

    #[inline]
    fn fast_estimated_bytes(&self) -> PendingDropFastBytes {
        match self {
            Self::Buffer(buf) => {
                let Some(btree_bytes) = buf.final_slots.len().checked_mul(80) else {
                    return PendingDropFastBytes::Overflow;
                };
                let Some(vec_bytes) = buf
                    .unprefetched_keys
                    .capacity()
                    .checked_mul(core::mem::size_of::<H256>())
                else {
                    return PendingDropFastBytes::Overflow;
                };
                match btree_bytes.checked_add(vec_bytes) {
                    Some(total) => PendingDropFastBytes::Exact(total),
                    None => PendingDropFastBytes::Overflow,
                }
            }
            Self::PrefixSet(keys, seqs) => {
                let Some(k) = keys.len().checked_mul(56) else {
                    return PendingDropFastBytes::Overflow;
                };
                let Some(s) = seqs.len().checked_mul(56) else {
                    return PendingDropFastBytes::Overflow;
                };
                match k.checked_add(s) {
                    Some(total) => PendingDropFastBytes::Exact(total),
                    None => PendingDropFastBytes::Overflow,
                }
            }
            Self::TrieNodes {
                root,
                stack,
                tombstones,
                size_cache,
            } => {
                if let CachedDropSize::Exact(cached) = *size_cache {
                    return PendingDropFastBytes::Exact(cached);
                }
                if stack.is_empty() {
                    let is_single_node = match root {
                        NodeRef::Hash(_) => true,
                        NodeRef::Node(node, _) => match node.as_ref() {
                            Node::Leaf(_) => true,
                            Node::Extension(ext) => !matches!(ext.child, NodeRef::Node(_, _)),
                            Node::Branch(branch) => branch
                                .choices
                                .iter()
                                .all(|c| !matches!(c, NodeRef::Node(_, _))),
                        },
                    };
                    if is_single_node {
                        let Some(stack_bytes) = stack
                            .capacity()
                            .checked_mul(core::mem::size_of::<NodeRef>())
                        else {
                            return PendingDropFastBytes::Overflow;
                        };
                        let Some(root_bytes) = root.root_self_in_memory_bytes() else {
                            return PendingDropFastBytes::Overflow;
                        };
                        let Some(tomb_bytes) = tombstones.len().checked_mul(48) else {
                            return PendingDropFastBytes::Overflow;
                        };
                        return match stack_bytes
                            .checked_add(root_bytes)
                            .and_then(|n| n.checked_add(tomb_bytes))
                        {
                            Some(total) => PendingDropFastBytes::Exact(total),
                            None => PendingDropFastBytes::Overflow,
                        };
                    }
                }
                PendingDropFastBytes::NeedsWalk
            }
        }
    }

    fn estimated_bytes_bounded(&self, budget: usize) -> Option<usize> {
        match self.fast_estimated_bytes() {
            PendingDropFastBytes::Exact(total) => (total <= budget).then_some(total),
            PendingDropFastBytes::Overflow => None,
            PendingDropFastBytes::NeedsWalk => {
                let Self::TrieNodes {
                    root,
                    stack,
                    tombstones,
                    ..
                } = self
                else {
                    unreachable!("only TrieNodes can require a walk");
                };
                let mut used = stack
                    .capacity()
                    .checked_mul(core::mem::size_of::<NodeRef>())?
                    .checked_add(tombstones.len().checked_mul(48)?)?;
                let root_min = root.root_self_in_memory_bytes()?;
                if used.checked_add(root_min).is_none_or(|n| n > budget) {
                    return None;
                }
                if root.is_valid() {
                    let b = root.estimated_in_memory_bytes_bounded(budget - used)?;
                    used = used.checked_add(b)?;
                }
                for node in stack {
                    let b = node.estimated_in_memory_bytes_bounded(budget - used)?;
                    used = used.checked_add(b)?;
                }
                (used <= budget).then_some(used)
            }
        }
    }

    #[inline]
    fn rejected_over_budget(&self) -> Option<usize> {
        match self {
            Self::TrieNodes {
                size_cache: CachedDropSize::RejectedOver(prev),
                ..
            } => Some(*prev),
            Self::TrieNodes { .. } | Self::Buffer(_) | Self::PrefixSet(_, _) => None,
        }
    }

    fn estimate_and_cache_bytes_bounded(&mut self, budget: usize) -> Option<usize> {
        match self.estimated_bytes_bounded(budget) {
            Some(bytes) => {
                if let Self::TrieNodes { size_cache, .. } = self {
                    *size_cache = CachedDropSize::Exact(bytes);
                }
                Some(bytes)
            }
            None => {
                if let Self::TrieNodes { size_cache, .. } = self {
                    let prev = match *size_cache {
                        CachedDropSize::RejectedOver(p) => p,
                        CachedDropSize::Unknown | CachedDropSize::Exact(_) => 0,
                    };
                    *size_cache = CachedDropSize::RejectedOver(prev.max(budget));
                }
                None
            }
        }
    }
}

/// Pure-memory per-shard bookkeeping extracted at coordinator teardown so `TrieReadContext` /
/// DB handles always drop synchronously on the coordinator while B-trees and any spilled worker
/// garbage drop off-thread on `DROP_QUEUE`.
struct DeferredMerkleShard {
    accounts: std::collections::BTreeMap<H256, AccountState>,
    expected_shards: std::collections::BTreeMap<H256, u16>,
    received_shards: std::collections::BTreeMap<H256, u16>,
    recorded_prior_roots: std::collections::BTreeSet<H256>,
    deferred_garbage: std::collections::LinkedList<PendingWorkerDrop>,
    pending_worker_drops: VecDeque<PendingWorkerDrop>,
}

impl DeferredMerkleShard {
    fn is_empty(&self) -> bool {
        self.accounts.is_empty()
            && self.expected_shards.is_empty()
            && self.received_shards.is_empty()
            && self.recorded_prior_roots.is_empty()
            && self.deferred_garbage.is_empty()
            && self.pending_worker_drops.is_empty()
    }

    fn estimated_bytes_bounded(&self, budget: usize) -> Option<usize> {
        let mut used = self
            .accounts
            .len()
            .checked_mul(core::mem::size_of::<(H256, AccountState)>() + 16)?
            .checked_add(self.expected_shards.len().checked_mul(48)?)?
            .checked_add(self.received_shards.len().checked_mul(48)?)?
            .checked_add(self.recorded_prior_roots.len().checked_mul(48)?)?;
        if used > budget {
            return None;
        }
        for item in &self.deferred_garbage {
            let b = item.estimated_bytes_bounded(budget - used)?;
            used = used.checked_add(b)?;
        }
        for item in &self.pending_worker_drops {
            let b = item.estimated_bytes_bounded(budget - used)?;
            used = used.checked_add(b)?;
        }
        (used <= budget).then_some(used)
    }
}

/// Opportunistically flushes any prior spill in `deferred_garbage` back into `DROP_QUEUE`.
/// Returns `Some(reason)` if draining stopped early on rejection, or `None` if all spilled items
/// were accepted.
#[inline]
fn flush_deferred_garbage(
    deferred_garbage: &mut std::collections::LinkedList<PendingWorkerDrop>,
) -> Option<DropRejectReason> {
    let Some(queue) = drop_queue() else {
        return Some(DropRejectReason::QueueFullOrClosed);
    };
    while let Some(front) = deferred_garbage.pop_front() {
        if let Err((item, reason)) = queue.try_defer_merkle_garbage(front) {
            deferred_garbage.push_front(item);
            return Some(reason);
        }
    }
    None
}

/// Non-blocking worker drop helper for potentially-large pure-memory structures
/// (`ShardedStorageBuffer`, `Trie`, `ShardStorageTrie`, `FifoPrefixSet`): hands off in O(1) to
/// `DROP_QUEUE` in the common path, spills into `deferred_garbage` (up to `SHARD_DROP_SPILL_CAP`)
/// on transient backpressure, and if BOTH are saturated queues into `pending_worker_drops` for
/// bounded `<= 64`-op incremental drain before popping further inbox messages (zero synchronous
/// O(N) drops on workers, zero DB handles on `DROP_QUEUE`, and bounded retained memory).
#[inline]
fn defer_large_drop_or_increment(
    item: PendingWorkerDrop,
    deferred_garbage: &mut std::collections::LinkedList<PendingWorkerDrop>,
    pending_worker_drops: &mut VecDeque<PendingWorkerDrop>,
) {
    if item.is_empty() {
        return;
    }
    if item.is_trivial_inline_drop() {
        if !deferred_garbage.is_empty()
            && drop_queue().is_some_and(|queue| queue.available_budget_for_light().is_some())
        {
            flush_deferred_garbage(deferred_garbage);
        }
        return;
    }
    let flush_stop = if deferred_garbage.is_empty() {
        None
    } else {
        flush_deferred_garbage(deferred_garbage)
    };
    if deferred_garbage.len() < SHARD_DROP_SPILL_CAP {
        if flush_stop == Some(DropRejectReason::QueueFullOrClosed) {
            deferred_garbage.push_back(item);
        } else if let Some(queue) = drop_queue() {
            if let Err((rejected, _)) = queue.try_defer_merkle_garbage(item) {
                deferred_garbage.push_back(rejected);
            }
        } else {
            deferred_garbage.push_back(item);
        }
    } else {
        pending_worker_drops.push_back(item);
    }
}

/// Dedicated terminal-error parking helper: unconditionally retains an owned failing trie/buffer
/// on the shard so a worker NEVER drops it synchronously before publishing shutdown, even if both
/// `DROP_SENDER` and `deferred_garbage` are full. Reclaimed on the coordinator in
/// `reclaim_spilled_garbage()` and `ShardState::drop`.
#[inline]
fn park_failed_payload<T: Send + 'static>(val: T, slot: &mut Option<Box<dyn Send>>) {
    let boxed: Box<dyn Send> = Box::new(val);
    *slot = match slot.take() {
        Some(prev) => Some(Box::new((prev, boxed))),
        None => Some(boxed),
    };
}

impl PendingShardedFinalize {
    fn from_buffer(
        storage_tries: &mut std::collections::BTreeMap<H256, ShardStorageTrie>,
        trie_ctx: &TrieReadContext,
        handoff: Option<&Arc<ethrex_storage::PrewarmedTrieHandoff>>,
        prefix: H256,
        buf: ShardedStorageBuffer,
        failed_payload: &mut Option<Box<dyn Send>>,
    ) -> Result<Self, StoreError> {
        if let Err(err) =
            get_or_open_storage_trie(storage_tries, trie_ctx, handoff, prefix, buf.storage_root)
        {
            park_failed_payload(buf, failed_payload);
            return Err(err);
        }
        let unprefetched_keys = if buf.unprefetched_keys.len() >= STREAM_STORAGE_PREFETCH_THRESHOLD
        {
            buf.unprefetched_keys
        } else {
            Vec::new()
        };
        Ok(Self {
            prefix,
            unprefetched_keys,
            slots: buf.final_slots.into_iter(),
        })
    }

    fn apply_chunk(
        &mut self,
        entry: &mut ShardStorageTrie,
        max_slots: usize,
    ) -> Result<usize, StoreError> {
        let mut applied = 0usize;
        for (hashed_key, value) in self.slots.by_ref().take(max_slots) {
            if value.is_zero() {
                entry.tombstones.insert(hashed_key);
                entry.trie.remove_untracked(hashed_key.as_bytes())?;
            } else {
                entry
                    .trie
                    .insert_untracked(hashed_key.as_bytes().to_vec(), value.encode_to_vec())?;
                entry.tombstones.remove(&hashed_key);
            }
            entry.dirty_slots += 1;
            applied += 1;
        }
        Ok(applied)
    }

    #[inline]
    fn is_done(&self) -> bool {
        self.unprefetched_keys.is_empty() && self.slots.len() == 0
    }
}

/// Per-account state for storage tries kept local on their owning account shard worker
/// (below [`STREAM_LOCAL_STORAGE_SHARD_THRESHOLD`] writes).
struct LocalStorageAccount {
    /// Parent storage root (or `EMPTY_TRIE_HASH` once wiped).
    storage_root: H256,
    /// Whether storage was wiped (`removed` or `removed_storage`) in this block.
    wiped: bool,
    /// All `(hashed_key, value)` writes received since start or last wipe (strictly fewer
    /// than `STREAM_LOCAL_STORAGE_SHARD_THRESHOLD` entries). Kept in arrival order so promotion
    /// replays cleanly to all 16 shards and finalization deduplicates last-write-wins.
    all_slots: Vec<(H256, U256)>,
    /// Index into `all_slots` of the first slot whose trie path has not yet been prefetched.
    prefetched_len: usize,
    /// Lazily opened local storage trie (prefetched hash-preservingly during execution overlap
    /// and mutated only once in [`finalize_local_storage_account`]).
    trie: Option<Trie>,
}

/// Prefetch any unprefetched slots of a local storage account into its `Trie` (opening it lazily)
/// without mutating or collapsing any trie branches during execution overlap.
fn flush_local_storage_account(
    trie_ctx: &TrieReadContext,
    handoff: Option<&Arc<ethrex_storage::PrewarmedTrieHandoff>>,
    prefix: H256,
    local: &mut LocalStorageAccount,
) -> Result<(), StoreError> {
    if local.prefetched_len >= local.all_slots.len() {
        return Ok(());
    }
    let trie = match local.trie.as_mut() {
        Some(t) => t,
        None => {
            // Non-destructive handoff lookup during pre-finalization local overlap: if this
            // account later crosses `STREAM_LOCAL_STORAGE_SHARD_THRESHOLD` and promotes to
            // sharded workers, the promoted shards still find their nodes in `handoff`.
            let opened = match handoff {
                Some(h) => {
                    trie_ctx.open_storage_trie_with_handoff(prefix, local.storage_root, h, false)?
                }
                None => trie_ctx.open_storage_trie(prefix, local.storage_root)?,
            };
            local.trie.insert(opened)
        }
    };
    if !local.wiped && local.storage_root != *EMPTY_TRIE_HASH {
        let keys: Vec<H256> = local.all_slots[local.prefetched_len..]
            .iter()
            .map(|(k, _)| *k)
            .collect();
        prefetch_storage_keys(trie, &keys)?;
    }
    local.prefetched_len = local.all_slots.len();
    Ok(())
}

/// Apply all deduplicated (last-write-wins) slots of a local storage account to its prefetched
/// `Trie` and return a [`PendingLocalCommit`] ready for node-budgeted SIMD commit.
fn finalize_local_storage_account(
    trie_ctx: &TrieReadContext,
    handoff: Option<&Arc<ethrex_storage::PrewarmedTrieHandoff>>,
    prefix: H256,
    local: LocalStorageAccount,
    failed_payload: &mut Option<Box<dyn Send>>,
) -> Result<PendingLocalCommit, StoreError> {
    let mut trie = match local.trie {
        Some(t) => t,
        None => {
            let opened = match handoff {
                Some(h) => {
                    // Use non-destructive shared reads so local-storage finalization never takes
                    // exclusive locks on `storage_shards` while sibling workers concurrently probe
                    // other contracts in the same shard buckets.
                    trie_ctx.open_storage_trie_with_handoff(prefix, local.storage_root, h, false)
                }
                None => trie_ctx.open_storage_trie(prefix, local.storage_root),
            };
            match opened {
                Ok(t) => t,
                Err(err) => {
                    park_failed_payload(local.all_slots, failed_payload);
                    return Err(err);
                }
            }
        }
    };
    if !local.all_slots.is_empty() {
        let prefetch_threshold = if local.prefetched_len < local.all_slots.len() {
            STREAM_LOCAL_STORAGE_PREFETCH_THRESHOLD
        } else {
            usize::MAX
        };
        if let Err(err) = apply_storage_slots(&mut trie, local.all_slots, prefetch_threshold) {
            park_failed_payload(trie, failed_payload);
            return Err(err);
        }
    }
    Ok(PendingLocalCommit {
        prefix,
        trie,
        node_chunks: std::collections::LinkedList::new(),
    })
}

/// Execution phase governing the streaming merkleizer's runnable worker budget and flush policy.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SchedulerPhase {
    /// Block execution is streaming and the speculative warmer is still running (`!warming_done`).
    ExecWarming,
    /// Block execution is streaming and the speculative warmer has finished (`warming_done`).
    ExecPostWarm,
    /// Block execution has finished streaming (`FinishRouting` issued): post-execution drain.
    Drain,
}

/// Host-sized runnable worker concurrency limits for the 16 logical merkle shards across the
/// three block-import phases. Keeps Core 0 execution and demand/warmer I/O uncontended on
/// low-core hosts (e.g. 6-thread SIGMA) while still overlapping `STORAGE_TRIE_NODES` reads during
/// warming, and bounds drain to `min(fast_cpus, pool_threads, 16)` so low-core hosts never
/// unleash 16 concurrent threads at drain.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct MerkleWorkerBudgets {
    exec_warming: usize,
    exec_post_warm: usize,
    drain: usize,
}

impl MerkleWorkerBudgets {
    fn for_host(fast_cpus: usize, pool_threads: usize) -> Self {
        let drain = fast_cpus.min(pool_threads).clamp(1, 16);
        let exec_post_warm = if fast_cpus <= 8 {
            (fast_cpus / 2).clamp(1, drain)
        } else {
            fast_cpus.saturating_sub(2).clamp(1, drain)
        };
        let exec_warming = if fast_cpus <= 6 {
            1.min(exec_post_warm)
        } else {
            (fast_cpus / 2).clamp(2, 10).min(exec_post_warm)
        };
        Self {
            exec_warming,
            exec_post_warm,
            drain,
        }
    }

    fn for_phase(&self, phase: SchedulerPhase) -> usize {
        match phase {
            SchedulerPhase::ExecWarming => self.exec_warming,
            SchedulerPhase::ExecPostWarm => self.exec_post_warm,
            SchedulerPhase::Drain => self.drain,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct StepOutcome {
    still_urgent: bool,
    still_flush: bool,
    deferred_flush: bool,
    completed: bool,
}

impl StepOutcome {
    const fn idle() -> Self {
        Self {
            still_urgent: false,
            still_flush: false,
            deferred_flush: false,
            completed: false,
        }
    }

    const fn completed() -> Self {
        Self {
            still_urgent: false,
            still_flush: false,
            deferred_flush: false,
            completed: true,
        }
    }
}

/// Monotone `false -> true` warming-completion signal attached directly to [`MerkleScheduler`],
/// waking workers immediately when Wave-1 warming finishes or the warmer thread exits (zero
/// polling timeouts).
struct WarmingSignal {
    done: AtomicBool,
    scheduler: std::sync::Mutex<Option<std::sync::Weak<MerkleScheduler>>>,
}

impl WarmingSignal {
    fn new(initially_done: bool) -> Self {
        Self {
            done: AtomicBool::new(initially_done),
            scheduler: std::sync::Mutex::new(None),
        }
    }

    fn attach(&self, scheduler: &Arc<MerkleScheduler>) {
        let mut guard = self
            .scheduler
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if self.done.load(Ordering::Acquire) {
            drop(guard);
            scheduler.notify_warming_done();
            return;
        }
        *guard = Some(Arc::downgrade(scheduler));
    }
}

impl Wave1DoneSignal for WarmingSignal {
    fn signal(&self) {
        let sched = {
            let mut guard = self
                .scheduler
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            self.done.store(true, Ordering::Release);
            guard.take().and_then(|w| w.upgrade())
        };
        if let Some(scheduler) = sched {
            scheduler.notify_warming_done();
        }
    }

    #[inline]
    fn is_done(&self) -> bool {
        self.done.load(Ordering::Acquire)
    }
}

#[inline]
fn pick_shard(candidates: u16, preferred: u8, rr_cursor: u8, use_affinity: bool) -> u8 {
    debug_assert_ne!(candidates, 0);
    // Only prefer a worker's home shard when all 16 shards can run simultaneously (`budget == 16`),
    // where starvation is impossible. Under any tighter budget (e.g. SIGMA's 1-worker warming or
    // 6-worker drain), strict round-robin prevents a busy shard from starving peers.
    if use_affinity && preferred < 16 && (candidates & (1u16 << preferred)) != 0 {
        return preferred;
    }
    let rotated = candidates.rotate_right(u32::from(rr_cursor & 15));
    ((u32::from(rr_cursor) + rotated.trailing_zeros()) & 15) as u8
}

struct SchedulerState {
    /// Bit `i` is set while shard `i` is checked out by a worker thread.
    running_mask: u16,
    /// Bit `i` is set while shard `i` has high-priority work (inbox messages, pending drain
    /// collection, `all_routing_finished` transition, or `CollectState`).
    urgent_mask: u16,
    /// Bit `i` is set while shard `i` has ready background overlap flush work.
    flush_mask: u16,
    /// Bit `i` is set during `ExecWarming` when shard `i` holds `< STREAM_STORAGE_PREFETCH_THRESHOLD`
    /// buffered sharded slots waiting for `ExecPostWarm` / `Drain` (zero busy-loop).
    deferred_flush_mask: u16,
    /// Bit `i` is set once shard `i` has finalized `CollectState` and stored its output.
    completed_mask: u16,
    rr_cursor: u8,
    flush_rr_cursor: u8,
    /// Consecutive urgent claims issued while at least one flush-only shard was waiting; capped at
    /// 3 so continuous urgent inbox bursts on a subset of shards can never starve background
    /// storage prefetch on idle peer shards.
    urgent_streak: u8,
    phase: SchedulerPhase,
    /// Number of worker threads currently blocked inside `worker_cv.wait(...)`.
    sleeping_workers: usize,
    /// Number of `worker_cv` wakeups issued that have not yet been observed by a waking worker.
    /// Inductive invariant: `pending_wakes <= sleeping_workers` and never exceeds the number of
    /// sleepers already woken or guaranteed to wake from in-flight notifications.
    pending_wakes: usize,
    /// Number of coordinator threads currently blocked inside `completion_cv.wait(...)`.
    completion_waiters: usize,
    error: Option<StoreError>,
    shutdown: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum WorkerWakePlan {
    None,
    One(usize),
    All,
}

/// Fixed chunk capacity per segment inside [`SegmentedInbox`] so pushing onto a growing
/// inbox never reallocates or copies the existing backlog while holding the shard mutex.
const INBOX_SEGMENT_CAP: usize = 64;

/// Segmented FIFO inbox backed by fixed-capacity (`INBOX_SEGMENT_CAP`) chunks in a `LinkedList`.
///
/// Guarantees strictly O(1) worst-case `push_back` and bounded `drain_into` with zero backlog
/// relocation under lock.
#[derive(Default)]
struct SegmentedInbox {
    segments: std::collections::LinkedList<VecDeque<WorkerRequest>>,
    len: usize,
}

impl SegmentedInbox {
    #[inline]
    fn is_empty(&self) -> bool {
        self.len == 0
    }

    #[inline]
    fn push_back(&mut self, req: WorkerRequest) {
        let needs_new_seg = self
            .segments
            .back()
            .is_none_or(|seg| seg.len() >= INBOX_SEGMENT_CAP);
        if needs_new_seg {
            self.segments
                .push_back(VecDeque::with_capacity(INBOX_SEGMENT_CAP));
        }
        self.segments
            .back_mut()
            .expect("segment just pushed")
            .push_back(req);
        self.len += 1;
    }

    /// Drains up to `limit` items into `dst`, returning `true` iff more items remain.
    fn drain_into(&mut self, dst: &mut VecDeque<WorkerRequest>, limit: usize) -> bool {
        let mut taken = 0usize;
        while taken < limit {
            let Some(front) = self.segments.front_mut() else {
                break;
            };
            let rem = limit - taken;
            if dst.is_empty() && front.len() <= rem {
                let seg = self.segments.pop_front().expect("front exists");
                taken += seg.len();
                self.len -= seg.len();
                *dst = seg;
            } else {
                let take_n = front.len().min(rem);
                for _ in 0..take_n {
                    if let Some(msg) = front.pop_front() {
                        dst.push_back(msg);
                    }
                }
                taken += take_n;
                self.len -= take_n;
                if front.is_empty() {
                    self.segments.pop_front();
                }
            }
        }
        self.len > 0
    }
}

/// Dependency-driven 16-shard scheduler multiplexing the 16 logical nibble shards onto a
/// host-sized persistent worker pool (`1..=16` `io_uring`-registered threads).
///
/// Lock hierarchy (strictly acyclic):
/// - `inboxes[i]` is NEVER locked while holding `state`, and `state` is NEVER locked while
///   holding `inboxes[i]`.
/// - `shards[i]` is only locked by the single worker that owns bit `i` in `state.running_mask`.
struct MerkleScheduler {
    budgets: MerkleWorkerBudgets,
    inboxes: [std::sync::Mutex<SegmentedInbox>; 16],
    shards: [std::sync::Mutex<ShardState>; 16],
    collected: [std::sync::Mutex<Option<CollectedStateMsg>>; 16],
    /// Counts shards that have not yet finished processing their own `FinishRouting`.
    /// When this decrements `1 -> 0`, every cross-shard `MerklizeStorage` / `DeleteStorage`
    /// message has already been pushed into its destination inbox.
    unrouted_shards: AtomicUsize,
    shutdown_flag: AtomicBool,
    state: std::sync::Mutex<SchedulerState>,
    /// Condition variable waited on exclusively by Merkle pool workers in `claim_next_shard`.
    worker_cv: std::sync::Condvar,
    /// Condition variable waited on exclusively by the coordinator in `wait_until_done`.
    /// Kept separate from `worker_cv` so worker `notify_one()` calls can never wake the
    /// coordinator instead of a worker.
    completion_cv: std::sync::Condvar,
    /// Per-block bitmask of shards whose initial `state_trie` lookup/write exceeded
    /// [`ACCOUNT_TRIE_COLD_SAMPLE_THRESHOLD`]. Once at least [`ACCOUNT_TRIE_COLD_MIN_SHARDS`]
    /// distinct shards report cold reads, shards batch-prefetch unseen `ProcessAccount` paths
    /// from their bounded inbox quantum via `state_trie.prefetch_sorted`.
    cold_account_trie_mask: std::sync::atomic::AtomicU32,
    #[cfg(test)]
    test_worker_notify_one_calls: AtomicUsize,
    #[cfg(test)]
    test_worker_notify_all_calls: AtomicUsize,
    #[cfg(test)]
    test_completion_notify_all_calls: AtomicUsize,
}

impl MerkleScheduler {
    #[cfg(test)]
    fn new(
        trie_ctx: TrieReadContext,
        budgets: MerkleWorkerBudgets,
        report_storage_roots: bool,
        initially_warming_done: bool,
    ) -> Self {
        Self::new_with_handoff(
            trie_ctx,
            None,
            budgets,
            report_storage_roots,
            initially_warming_done,
        )
    }

    fn new_with_handoff(
        trie_ctx: TrieReadContext,
        handoff: Option<Arc<ethrex_storage::PrewarmedTrieHandoff>>,
        budgets: MerkleWorkerBudgets,
        report_storage_roots: bool,
        initially_warming_done: bool,
    ) -> Self {
        let initial_phase = if initially_warming_done {
            SchedulerPhase::ExecPostWarm
        } else {
            SchedulerPhase::ExecWarming
        };
        Self {
            budgets,
            inboxes: std::array::from_fn(|_| std::sync::Mutex::new(SegmentedInbox::default())),
            shards: std::array::from_fn(|i| {
                std::sync::Mutex::new(ShardState::new_with_handoff(
                    i as u8,
                    trie_ctx.clone(),
                    handoff.clone(),
                    report_storage_roots,
                ))
            }),
            collected: std::array::from_fn(|_| std::sync::Mutex::new(None)),
            unrouted_shards: AtomicUsize::new(16),
            shutdown_flag: AtomicBool::new(false),
            state: std::sync::Mutex::new(SchedulerState {
                running_mask: 0,
                urgent_mask: 0,
                flush_mask: 0,
                deferred_flush_mask: 0,
                completed_mask: 0,
                rr_cursor: 0,
                flush_rr_cursor: 0,
                urgent_streak: 0,
                phase: initial_phase,
                sleeping_workers: 0,
                pending_wakes: 0,
                completion_waiters: 0,
                error: None,
                shutdown: false,
            }),
            worker_cv: std::sync::Condvar::new(),
            completion_cv: std::sync::Condvar::new(),
            cold_account_trie_mask: std::sync::atomic::AtomicU32::new(0),
            #[cfg(test)]
            test_worker_notify_one_calls: AtomicUsize::new(0),
            #[cfg(test)]
            test_worker_notify_all_calls: AtomicUsize::new(0),
            #[cfg(test)]
            test_completion_notify_all_calls: AtomicUsize::new(0),
        }
    }

    #[inline]
    fn is_shutdown(&self) -> bool {
        self.shutdown_flag.load(Ordering::Acquire)
    }

    #[inline]
    fn all_routing_finished(&self) -> bool {
        self.unrouted_shards.load(Ordering::Acquire) == 0
    }

    #[inline]
    fn note_cold_account_trie_shard(&self, shard: u8) {
        self.cold_account_trie_mask
            .fetch_or(1u32 << (shard & 15), Ordering::Relaxed);
    }

    #[inline]
    fn account_trie_is_cold(&self) -> bool {
        self.cold_account_trie_mask
            .load(Ordering::Relaxed)
            .count_ones()
            >= ACCOUNT_TRIE_COLD_MIN_SHARDS
    }

    fn push_request_unnotified(&self, shard: u8, req: WorkerRequest) {
        self.inboxes[shard as usize]
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push_back(req);
    }

    fn inbox_is_empty(&self, shard: u8) -> bool {
        self.inboxes[shard as usize]
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_empty()
    }

    fn drain_inbox_into(&self, shard: u8, dst: &mut VecDeque<WorkerRequest>, limit: usize) -> bool {
        self.inboxes[shard as usize]
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .drain_into(dst, limit)
    }

    /// Plans the minimal `worker_cv` notifications needed to saturate the current phase budget
    /// across runnable shards, accounting for active workers, parked sleepers, and wakeups
    /// already in flight (`st.pending_wakes`).
    ///
    /// Must be called while holding `self.state`. Execute the returned [`WorkerWakePlan`] via
    /// [`Self::execute_worker_wake_plan`] AFTER releasing `self.state`.
    #[inline]
    fn plan_worker_wakes(&self, st: &mut SchedulerState) -> WorkerWakePlan {
        debug_assert!(st.pending_wakes <= st.sleeping_workers);
        if st.shutdown || st.completed_mask == 0xFFFF {
            return WorkerWakePlan::None;
        }
        let unnotified_sleepers = st.sleeping_workers.saturating_sub(st.pending_wakes);
        if unnotified_sleepers == 0 {
            return WorkerWakePlan::None;
        }
        let active = st.running_mask.count_ones() as usize;
        let budget = self.budgets.for_phase(st.phase);
        let spare_budget = budget.saturating_sub(active);
        if spare_budget == 0 {
            return WorkerWakePlan::None;
        }
        let runnable = ((st.urgent_mask | st.flush_mask) & !st.running_mask & !st.completed_mask)
            .count_ones() as usize;
        let desired_additional = spare_budget.min(runnable);
        let to_wake = desired_additional
            .saturating_sub(st.pending_wakes)
            .min(unnotified_sleepers);
        if to_wake == 0 {
            return WorkerWakePlan::None;
        }
        st.pending_wakes += to_wake;
        debug_assert!(st.pending_wakes <= st.sleeping_workers);
        if to_wake > 1 && to_wake == unnotified_sleepers {
            WorkerWakePlan::All
        } else {
            WorkerWakePlan::One(to_wake)
        }
    }

    #[inline]
    fn execute_worker_wake_plan(&self, plan: WorkerWakePlan) {
        match plan {
            WorkerWakePlan::None => {}
            WorkerWakePlan::One(n) => {
                #[cfg(test)]
                self.test_worker_notify_one_calls
                    .fetch_add(n, Ordering::Relaxed);
                for _ in 0..n {
                    self.worker_cv.notify_one();
                }
            }
            WorkerWakePlan::All => {
                #[cfg(test)]
                self.test_worker_notify_all_calls
                    .fetch_add(1, Ordering::Relaxed);
                self.worker_cv.notify_all();
            }
        }
    }

    #[inline]
    fn notify_terminal(&self, wake_workers: bool, wake_completion: bool) {
        if wake_workers {
            #[cfg(test)]
            self.test_worker_notify_all_calls
                .fetch_add(1, Ordering::Relaxed);
            self.worker_cv.notify_all();
        }
        if wake_completion {
            #[cfg(test)]
            self.test_completion_notify_all_calls
                .fetch_add(1, Ordering::Relaxed);
            self.completion_cv.notify_all();
        }
    }

    fn notify_urgent_mask(&self, mask: u16) {
        if mask == 0 {
            return;
        }
        let wake_plan = {
            let mut st = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            st.urgent_mask |= mask & !st.completed_mask;
            self.plan_worker_wakes(&mut st)
        };
        self.execute_worker_wake_plan(wake_plan);
    }

    fn notify_warming_done(&self) {
        let wake_plan = {
            let mut st = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if st.phase == SchedulerPhase::ExecWarming {
                st.phase = SchedulerPhase::ExecPostWarm;
                st.flush_mask |= st.deferred_flush_mask;
                st.deferred_flush_mask = 0;
                self.plan_worker_wakes(&mut st)
            } else {
                WorkerWakePlan::None
            }
        };
        self.execute_worker_wake_plan(wake_plan);
    }

    fn enter_drain(&self) {
        let wake_plan = {
            let mut st = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            st.phase = SchedulerPhase::Drain;
            st.flush_mask |= st.deferred_flush_mask;
            st.deferred_flush_mask = 0;
            self.plan_worker_wakes(&mut st)
        };
        self.execute_worker_wake_plan(wake_plan);
    }

    fn finish_shard_routing(&self) {
        if self.unrouted_shards.fetch_sub(1, Ordering::AcqRel) == 1 {
            let wake_plan = {
                let mut st = self
                    .state
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                st.urgent_mask |= !st.completed_mask;
                self.plan_worker_wakes(&mut st)
            };
            self.execute_worker_wake_plan(wake_plan);
        }
    }

    fn store_collected(&self, shard: u8, msg: CollectedStateMsg) {
        *self.collected[shard as usize]
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(msg);
    }

    fn claim_next_shard(
        &self,
        preferred: u8,
        #[cfg(test)] test_counters: Option<&SubtrieTestCounters>,
    ) -> Option<(u8, SchedulerPhase)> {
        let st = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        self.claim_next_shard_locked(
            st,
            preferred,
            #[cfg(test)]
            test_counters,
        )
    }

    /// Releases `shard` with `outcome` and immediately claims the next runnable shard under a
    /// single `self.state` lock acquisition, eliminating the intermediate `active = budget - 1`
    /// window that would otherwise ping-pong wake a sleeping worker on every worker step.
    fn release_and_claim_next_shard(
        &self,
        shard: u8,
        outcome: StepOutcome,
        preferred: u8,
        #[cfg(test)] test_counters: Option<&SubtrieTestCounters>,
    ) -> Option<(u8, SchedulerPhase)> {
        let mut st = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if Self::apply_release_locked(&mut st, shard, outcome) {
            let wake_workers = !st.shutdown && st.sleeping_workers > 0;
            let wake_completion = !st.shutdown && st.completion_waiters > 0;
            drop(st);
            self.notify_terminal(wake_workers, wake_completion);
            return None;
        }
        self.claim_next_shard_locked(
            st,
            preferred,
            #[cfg(test)]
            test_counters,
        )
    }

    /// Applies a shard release to `st`, returning `true` iff this release transitioned
    /// `st.completed_mask` to `0xFFFF`.
    #[inline]
    fn apply_release_locked(st: &mut SchedulerState, shard: u8, outcome: StepOutcome) -> bool {
        let bit = 1u16 << shard;
        st.running_mask &= !bit;
        if outcome.completed {
            let was_all_completed = st.completed_mask == 0xFFFF;
            st.completed_mask |= bit;
            st.urgent_mask &= !bit;
            st.flush_mask &= !bit;
            st.deferred_flush_mask &= !bit;
            return !was_all_completed && st.completed_mask == 0xFFFF;
        }
        if outcome.still_urgent {
            st.urgent_mask |= bit;
        }
        if outcome.still_flush {
            st.flush_mask |= bit;
        }
        if outcome.deferred_flush {
            if st.phase == SchedulerPhase::ExecWarming {
                st.deferred_flush_mask |= bit;
            } else {
                st.flush_mask |= bit;
            }
        }
        false
    }

    fn claim_next_shard_locked(
        &self,
        mut st: std::sync::MutexGuard<'_, SchedulerState>,
        preferred: u8,
        #[cfg(test)] test_counters: Option<&SubtrieTestCounters>,
    ) -> Option<(u8, SchedulerPhase)> {
        loop {
            if st.shutdown || st.completed_mask == 0xFFFF {
                return None;
            }

            let active = st.running_mask.count_ones() as usize;
            let budget = self.budgets.for_phase(st.phase);
            let runnable_urgent = st.urgent_mask & !st.running_mask & !st.completed_mask;
            let runnable_flush = st.flush_mask & !st.running_mask & !st.completed_mask;

            if active < budget && (runnable_urgent != 0 || runnable_flush != 0) {
                let runnable_flush_only = runnable_flush & !runnable_urgent;
                let pick_flush =
                    runnable_urgent == 0 || (runnable_flush_only != 0 && st.urgent_streak >= 3);
                let shard = if pick_flush {
                    let candidates = if runnable_urgent == 0 {
                        runnable_flush
                    } else {
                        runnable_flush_only
                    };
                    st.urgent_streak = 0;
                    let s = pick_shard(candidates, preferred, st.flush_rr_cursor, budget == 16);
                    st.flush_rr_cursor = (s + 1) & 15;
                    s
                } else {
                    if runnable_flush_only != 0 {
                        st.urgent_streak = st.urgent_streak.saturating_add(1);
                    } else {
                        st.urgent_streak = 0;
                    }
                    let s = pick_shard(runnable_urgent, preferred, st.rr_cursor, budget == 16);
                    st.rr_cursor = (s + 1) & 15;
                    s
                };
                let bit = 1u16 << shard;
                st.running_mask |= bit;
                st.urgent_mask &= !bit;
                st.flush_mask &= !bit;
                st.deferred_flush_mask &= !bit;
                let phase = st.phase;
                #[cfg(test)]
                if let Some(counters) = test_counters {
                    let now_active = st.running_mask.count_ones() as usize;
                    counters
                        .max_concurrent_workers
                        .fetch_max(now_active, Ordering::AcqRel);
                    match phase {
                        SchedulerPhase::ExecWarming => {
                            counters
                                .max_warming_concurrent_workers
                                .fetch_max(now_active, Ordering::AcqRel);
                            counters.warming_steps.fetch_add(1, Ordering::Release);
                        }
                        SchedulerPhase::ExecPostWarm => {
                            counters
                                .max_post_warm_concurrent_workers
                                .fetch_max(now_active, Ordering::AcqRel);
                            counters.post_warm_steps.fetch_add(1, Ordering::Release);
                        }
                        SchedulerPhase::Drain => {}
                    }
                }
                // Top up any remaining runnable work allowed by the current phase budget (for
                // example after `release_and_claim_next_shard` re-queued a peer shard while
                // `active < budget`).
                let wake_plan = self.plan_worker_wakes(&mut st);
                drop(st);
                self.execute_worker_wake_plan(wake_plan);
                return Some((shard, phase));
            }

            // Purely event-driven wait (zero timed polling): woken directly by
            // `notify_urgent_mask`, `notify_warming_done`, `enter_drain`,
            // `release_and_claim_next_shard`, `finish_shard_routing`, `fail`, or `abort`.
            st.sleeping_workers += 1;
            st = self
                .worker_cv
                .wait(st)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            st.sleeping_workers -= 1;
            st.pending_wakes = st.pending_wakes.saturating_sub(1);
            debug_assert!(st.pending_wakes <= st.sleeping_workers);
        }
    }

    fn fail(&self, shard: Option<u8>, err: StoreError) {
        let (wake_workers, wake_completion) = {
            let mut st = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let was_terminal = st.shutdown || st.completed_mask == 0xFFFF;
            if let Some(shard) = shard {
                st.running_mask &= !(1u16 << shard);
            }
            if st.error.is_none() {
                st.error = Some(err);
            }
            st.shutdown = true;
            // Publish `shutdown_flag` AFTER storing `st.error` under `self.state` so any caller
            // observing `is_shutdown() == true` is guaranteed to see `Some(err)` in `take_error()`.
            self.shutdown_flag.store(true, Ordering::Release);
            (
                !was_terminal && st.sleeping_workers > 0,
                !was_terminal && st.completion_waiters > 0,
            )
        };
        self.notify_terminal(wake_workers, wake_completion);
    }

    fn abort(&self) {
        let (wake_workers, wake_completion) = {
            let mut st = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let was_terminal = st.shutdown || st.completed_mask == 0xFFFF;
            st.shutdown = true;
            self.shutdown_flag.store(true, Ordering::Release);
            (
                !was_terminal && st.sleeping_workers > 0,
                !was_terminal && st.completion_waiters > 0,
            )
        };
        self.notify_terminal(wake_workers, wake_completion);
    }

    fn wait_until_done(&self) {
        let mut st = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        while !st.shutdown && st.completed_mask != 0xFFFF {
            st.completion_waiters += 1;
            st = self
                .completion_cv
                .wait(st)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            st.completion_waiters -= 1;
        }
    }

    fn take_error(&self) -> Option<StoreError> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .error
            .take()
    }

    fn take_teardown_garbage(&self) -> Vec<DeferredMerkleShard> {
        let mut out = Vec::with_capacity(16);
        for shard_lock in &self.shards {
            let mut shard = shard_lock
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let extracted = DeferredMerkleShard {
                accounts: std::mem::take(&mut shard.accounts),
                expected_shards: std::mem::take(&mut shard.expected_shards),
                received_shards: std::mem::take(&mut shard.received_shards),
                recorded_prior_roots: std::mem::take(&mut shard.recorded_prior_roots),
                deferred_garbage: std::mem::take(&mut shard.deferred_garbage),
                pending_worker_drops: std::mem::take(&mut shard.pending_worker_drops),
            };
            if !extracted.is_empty() {
                out.push(extracted);
            }
        }
        out
    }

    fn take_collected(&self) -> Result<Vec<CollectedStateMsg>, StoreError> {
        let mut out = Vec::with_capacity(16);
        for (i, slot) in self.collected.iter().enumerate() {
            let msg = slot
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .take()
                .ok_or_else(|| {
                    StoreError::Custom(format!("merkle shard {i} did not produce collected state"))
                })?;
            out.push(msg);
        }
        Ok(out)
    }
}

#[cfg(test)]
#[derive(Default)]
struct SubtrieTestCounters {
    local_idle_flushes: AtomicUsize,
    sharded_idle_flushes: AtomicUsize,
    sharded_threshold_flushes: AtomicUsize,
    warming_local_flushes: AtomicUsize,
    warming_sharded_flushes: AtomicUsize,
    local_early_finalizations: AtomicUsize,
    cached_parent_hits: AtomicUsize,
    state_trie_fallbacks: AtomicUsize,
    max_concurrent_workers: AtomicUsize,
    max_warming_concurrent_workers: AtomicUsize,
    max_post_warm_concurrent_workers: AtomicUsize,
    warming_steps: AtomicUsize,
    post_warm_steps: AtomicUsize,
}

#[cfg(test)]
#[derive(Default)]
struct BalCacheTestCounters {
    stage_b_hits: AtomicUsize,
    stage_b_fallbacks: AtomicUsize,
    stage_b5_hits: AtomicUsize,
    stage_b5_fallbacks: AtomicUsize,
}

/// Strictly O(log N) worst-case insertion-ordered FIFO set backed by paired `BTreeMap`s:
/// - Zero full-table reallocation or rehashing spikes on growth or removal.
/// - Zero stale entries; empty B-tree nodes are reclaimed automatically on remove/pop.
/// - Strictly O(1) `clear()` via deferred drop.
#[derive(Default)]
struct FifoPrefixSet {
    key_to_seq: std::collections::BTreeMap<H256, u64>,
    seq_to_key: std::collections::BTreeMap<u64, H256>,
    next_seq: u64,
}

impl FifoPrefixSet {
    #[inline]
    fn is_empty(&self) -> bool {
        self.key_to_seq.is_empty()
    }

    #[cfg(test)]
    #[inline]
    fn len(&self) -> usize {
        self.key_to_seq.len()
    }

    #[inline]
    fn insert(&mut self, key: H256) -> bool {
        if self.key_to_seq.contains_key(&key) {
            return false;
        }
        let seq = self.next_seq;
        self.next_seq += 1;
        self.key_to_seq.insert(key, seq);
        self.seq_to_key.insert(seq, key);
        true
    }

    #[inline]
    fn remove(&mut self, key: &H256) -> bool {
        let Some(seq) = self.key_to_seq.remove(key) else {
            return false;
        };
        self.seq_to_key.remove(&seq);
        true
    }

    #[inline]
    fn pop_front(&mut self) -> Option<H256> {
        let (_, key) = self.seq_to_key.pop_first()?;
        self.key_to_seq.remove(&key);
        Some(key)
    }

    #[inline]
    fn clear(
        &mut self,
        deferred_garbage: &mut std::collections::LinkedList<PendingWorkerDrop>,
        pending_worker_drops: &mut VecDeque<PendingWorkerDrop>,
    ) {
        if !self.key_to_seq.is_empty() {
            let old_keys = std::mem::take(&mut self.key_to_seq);
            let old_seqs = std::mem::take(&mut self.seq_to_key);
            defer_large_drop_or_increment(
                PendingWorkerDrop::PrefixSet(old_keys, old_seqs),
                deferred_garbage,
                pending_worker_drops,
            );
        }
    }
}

/// Lazy source of unhashed `(slot_key, value)` entries for [`PendingSlotRouting`].
enum PendingSlotSource {
    /// Zero-copy owned map iterator: pulls `<= STREAM_ROUTING_SLOT_QUANTUM` entries per claim
    /// without traversing or copying the whole map upfront.
    Owned(std::collections::hash_map::IntoIter<H256, U256>),
    /// Fallback cursor for pre-collected slices.
    Vec(Vec<(H256, U256)>, usize),
}

impl PendingSlotSource {
    fn take_chunk(&mut self, max_slots: usize) -> Vec<(H256, U256)> {
        match self {
            Self::Owned(iter) => iter.by_ref().take(max_slots).collect(),
            Self::Vec(slots, next_idx) => {
                let start = *next_idx;
                let end = (start + max_slots).min(slots.len());
                *next_idx = end;
                slots[start..end].to_vec()
            }
        }
    }

    fn is_exhausted(&self) -> bool {
        match self {
            Self::Owned(iter) => iter.len() == 0,
            Self::Vec(slots, next_idx) => *next_idx >= slots.len(),
        }
    }

    #[cfg(test)]
    fn remaining(&self) -> usize {
        match self {
            Self::Owned(iter) => iter.len(),
            Self::Vec(slots, next_idx) => slots.len().saturating_sub(*next_idx),
        }
    }
}

/// In-progress chunked slot-routing state for a single large `ProcessAccount` update
/// (`> STREAM_ROUTING_SLOT_QUANTUM` slots). Resumed strictly before popping any further inbox
/// messages on the same shard so FIFO ordering is preserved while yielding cleanly between chunks.
struct PendingSlotRouting {
    prefix: H256,
    storage_root: H256,
    source: PendingSlotSource,
}

/// Per-nibble logical shard state machine owned exclusively by at most one worker thread at a
/// time (enforced by [`MerkleScheduler`]'s `running_mask`).
struct ShardState {
    index: u8,
    trie_ctx: TrieReadContext,
    handoff: Option<Arc<ethrex_storage::PrewarmedTrieHandoff>>,
    report_storage_roots: bool,
    state_trie: Option<Trie>,
    state_tombstones: std::collections::BTreeSet<H256>,
    storage_nodes: SegmentedList<(H256, StorageNodeChunks)>,
    storage_roots: SegmentedList<(H256, H256)>,
    prior_storage_roots: SegmentedList<(H256, H256)>,
    recorded_prior_roots: std::collections::BTreeSet<H256>,
    prior_code_hashes: std::collections::BTreeMap<H256, H256>,
    accounts: std::collections::BTreeMap<H256, AccountState>,
    expected_shards: std::collections::BTreeMap<H256, u16>,
    storage_state: std::collections::BTreeMap<H256, PreMerkelizedAccountState>,
    received_shards: std::collections::BTreeMap<H256, u16>,
    pending_storage_accounts: usize,
    storage_tries: std::collections::BTreeMap<H256, ShardStorageTrie>,
    storage_buffer: std::collections::BTreeMap<H256, ShardedStorageBuffer>,
    /// FIFO set of `storage_buffer` prefixes with
    /// `unprefetched_keys.len() >= STREAM_STORAGE_PREFETCH_THRESHOLD` (zero stale entries).
    ready_sharded: FifoPrefixSet,
    /// FIFO set of all `storage_buffer` prefixes with non-empty `unprefetched_keys`
    /// (zero stale entries; drained in `ExecPostWarm` idle flushes).
    any_sharded: FifoPrefixSet,
    local_accounts: std::collections::BTreeMap<H256, LocalStorageAccount>,
    /// FIFO set of local accounts with unprefetched slots (zero stale entries).
    dirty_local: FifoPrefixSet,
    /// Messages detached from `scheduler.inboxes[index]` waiting behind a bounded quantum or
    /// `pending_slot_routing` continuation, preserving strict per-shard FIFO order.
    inbox_carryover: VecDeque<WorkerRequest>,
    /// Number of leading entries in `inbox_carryover` whose unseen `ProcessAccount` paths
    /// were already included in a batched `state_trie.prefetch_sorted` call.
    inbox_prefetched_len: usize,
    /// Whether this shard has already sampled its initial `state_trie` lookup/write latency
    /// for per-block cold `ACCOUNT_TRIE` detection.
    sampled_account_trie_latency: bool,
    pending_slot_routing: Option<PendingSlotRouting>,
    drain_buffers: Option<std::collections::btree_map::IntoIter<H256, ShardedStorageBuffer>>,
    pending_sharded_finalize: Option<PendingShardedFinalize>,
    storage_to_collect:
        Option<std::iter::Peekable<std::collections::btree_map::IntoIter<H256, ShardStorageTrie>>>,
    pending_storage_batch: VecDeque<PendingStorageCommit>,
    local_to_collect: Option<
        std::iter::Peekable<std::collections::btree_map::IntoIter<H256, LocalStorageAccount>>,
    >,
    pending_local_batch: VecDeque<PendingLocalCommit>,
    pending_state_commit: Option<PendingStateCommit>,
    /// Bounded (`<= SHARD_DROP_SPILL_CAP`) per-shard spill list for `defer_large_drop_or_increment`
    /// when global `DROP_QUEUE` is transiently full; drained opportunistically back to `DROP_QUEUE`
    /// and offloaded on teardown.
    deferred_garbage: std::collections::LinkedList<PendingWorkerDrop>,
    /// Incremental worker-side drop queue used ONLY when both `DROP_SENDER` and `deferred_garbage`
    /// are simultaneously full. Drained `<= STREAM_ROUTING_SLOT_QUANTUM` ops per claim before
    /// popping further inbox messages, guaranteeing both bounded memory and bounded claim latency.
    pending_worker_drops: VecDeque<PendingWorkerDrop>,
    /// Dedicated terminal-error parking slot so failing tries/buffers are never dropped
    /// synchronously on a worker thread before publishing shutdown, even when both `DROP_SENDER`
    /// and `deferred_garbage` are full.
    failed_payload: Option<Box<dyn Send>>,
    /// Fair-interleaving toggle: when `own_routing_finished && has_local_to_collect()` and
    /// cross-shard `MerklizeStorage` traffic keeps arriving, alternates inbox quanta with local
    /// finalization batches so independent local tries can never be starved by inbox traffic.
    local_finalize_turn: bool,
    own_routing_finished: bool,
    sharded_collection_started: bool,
    collect_requested: bool,
    completed: bool,
}

impl ShardState {
    #[cfg(test)]
    fn new(index: u8, trie_ctx: TrieReadContext, report_storage_roots: bool) -> Self {
        Self::new_with_handoff(index, trie_ctx, None, report_storage_roots)
    }

    fn new_with_handoff(
        index: u8,
        trie_ctx: TrieReadContext,
        handoff: Option<Arc<ethrex_storage::PrewarmedTrieHandoff>>,
        report_storage_roots: bool,
    ) -> Self {
        Self {
            index,
            trie_ctx,
            handoff,
            report_storage_roots,
            state_trie: None,
            state_tombstones: Default::default(),
            storage_nodes: SegmentedList::default(),
            storage_roots: SegmentedList::default(),
            prior_storage_roots: SegmentedList::default(),
            recorded_prior_roots: Default::default(),
            prior_code_hashes: Default::default(),
            accounts: Default::default(),
            expected_shards: Default::default(),
            storage_state: Default::default(),
            received_shards: Default::default(),
            pending_storage_accounts: 0,
            storage_tries: Default::default(),
            storage_buffer: Default::default(),
            ready_sharded: FifoPrefixSet::default(),
            any_sharded: FifoPrefixSet::default(),
            local_accounts: Default::default(),
            dirty_local: FifoPrefixSet::default(),
            inbox_carryover: VecDeque::new(),
            inbox_prefetched_len: 0,
            sampled_account_trie_latency: false,
            pending_slot_routing: None,
            drain_buffers: None,
            pending_sharded_finalize: None,
            storage_to_collect: None,
            pending_storage_batch: VecDeque::new(),
            local_to_collect: None,
            pending_local_batch: VecDeque::new(),
            pending_state_commit: None,
            deferred_garbage: std::collections::LinkedList::new(),
            pending_worker_drops: VecDeque::new(),
            failed_payload: None,
            local_finalize_turn: false,
            own_routing_finished: false,
            sharded_collection_started: false,
            collect_requested: false,
            completed: false,
        }
    }

    #[inline]
    fn defer_worker_drop_buffer(&mut self, buf: ShardedStorageBuffer) {
        defer_large_drop_or_increment(
            PendingWorkerDrop::Buffer(buf),
            &mut self.deferred_garbage,
            &mut self.pending_worker_drops,
        );
    }

    #[inline]
    fn defer_worker_drop_trie(&mut self, trie: Trie) {
        defer_large_drop_or_increment(
            PendingWorkerDrop::from_trie(trie),
            &mut self.deferred_garbage,
            &mut self.pending_worker_drops,
        );
    }

    #[inline]
    fn defer_worker_drop_storage_trie(&mut self, st: ShardStorageTrie) {
        defer_large_drop_or_increment(
            PendingWorkerDrop::from_storage_trie(st),
            &mut self.deferred_garbage,
            &mut self.pending_worker_drops,
        );
    }

    #[inline]
    fn defer_worker_drop_node_ref(&mut self, root: NodeRef) {
        defer_large_drop_or_increment(
            PendingWorkerDrop::from_node_ref(root),
            &mut self.deferred_garbage,
            &mut self.pending_worker_drops,
        );
    }

    #[inline]
    fn park_failed_payload<T: Send + 'static>(&mut self, val: T) {
        park_failed_payload(val, &mut self.failed_payload);
    }

    fn advance_pending_worker_drops(&mut self, max_ops: usize) {
        flush_deferred_garbage(&mut self.deferred_garbage);
        let mut ops = 0usize;
        while ops < max_ops {
            let Some(mut front) = self.pending_worker_drops.pop_front() else {
                break;
            };
            if self.deferred_garbage.len() < SHARD_DROP_SPILL_CAP {
                if let Some(queue) = drop_queue() {
                    if let Err((rejected, _)) = queue.try_defer_merkle_garbage(front) {
                        self.deferred_garbage.push_back(rejected);
                    }
                } else {
                    self.deferred_garbage.push_back(front);
                }
                ops += 1;
                continue;
            }
            let budget = max_ops - ops;
            let done = front.advance(budget);
            if !done {
                self.pending_worker_drops.push_front(front);
                break;
            }
            ops = max_ops;
        }
    }

    #[inline]
    fn enqueue_dirty_local(&mut self, prefix: H256) {
        self.dirty_local.insert(prefix);
    }

    #[inline]
    fn remove_dirty_local(&mut self, prefix: &H256) {
        self.dirty_local.remove(prefix);
    }

    fn update_sharded_prefetch_pending(&mut self, prefix: H256, unprefetched_len: usize) {
        if unprefetched_len == 0 {
            self.remove_sharded_prefetch_pending(&prefix);
            return;
        }
        self.any_sharded.insert(prefix);
        if unprefetched_len >= STREAM_STORAGE_PREFETCH_THRESHOLD {
            self.ready_sharded.insert(prefix);
        } else {
            self.ready_sharded.remove(&prefix);
        }
    }

    #[inline]
    fn remove_sharded_prefetch_pending(&mut self, prefix: &H256) {
        self.ready_sharded.remove(prefix);
        self.any_sharded.remove(prefix);
    }

    fn push_sharded_slot(
        &mut self,
        prefix: H256,
        storage_root: H256,
        key: H256,
        value: U256,
        allow_inline_prefetch: bool,
        #[cfg(test)] test_counters: Option<&SubtrieTestCounters>,
    ) -> Result<bool, StoreError> {
        self.push_sharded_slots_batch(
            prefix,
            storage_root,
            &[(key, value)],
            allow_inline_prefetch,
            #[cfg(test)]
            test_counters,
        )
    }

    /// Buffer writes in arrival order, prefetching at most one chunk inline and queuing any
    /// remainder for background prefetch. Returns whether an inline prefetch ran.
    fn push_sharded_slots_batch(
        &mut self,
        prefix: H256,
        storage_root: H256,
        slots: &[(H256, U256)],
        allow_inline_prefetch: bool,
        #[cfg(test)] test_counters: Option<&SubtrieTestCounters>,
    ) -> Result<bool, StoreError> {
        if slots.is_empty() {
            return Ok(false);
        }
        let buf = self
            .storage_buffer
            .entry(prefix)
            .or_insert_with(|| ShardedStorageBuffer {
                storage_root,
                final_slots: std::collections::BTreeMap::new(),
                unprefetched_keys: Vec::with_capacity(slots.len()),
            });
        for &(key, value) in slots {
            if buf.final_slots.insert(key, value).is_none() {
                buf.unprefetched_keys.push(key);
            }
        }
        let did_prefetch =
            allow_inline_prefetch && buf.unprefetched_keys.len() >= STREAM_STORAGE_FLUSH_BATCH;
        if did_prefetch {
            prefetch_sharded_buffer(
                &mut self.storage_tries,
                &self.trie_ctx,
                self.handoff.as_ref(),
                prefix,
                buf,
            )?;
            #[cfg(test)]
            if let Some(counters) = test_counters {
                counters
                    .sharded_threshold_flushes
                    .fetch_add(1, Ordering::Release);
            }
        }
        let remaining = buf.unprefetched_keys.len();
        self.update_sharded_prefetch_pending(prefix, remaining);
        Ok(did_prefetch)
    }

    fn hash_slot_slice(items: &[(H256, U256)]) -> Vec<(H256, U256)> {
        let mut hashed_slots = Vec::with_capacity(items.len());
        if items.len() >= 4 {
            let mut out_hashes = [[0u8; 32]; 8];
            for chunk in items.chunks(8) {
                let inputs: [&[u8]; 8] =
                    std::array::from_fn(|j| chunk.get(j).map_or(&[][..], |(k, _)| k.as_bytes()));
                NativeCrypto
                    .keccak256_batch(&inputs[..chunk.len()], &mut out_hashes[..chunk.len()]);
                for (j, &(_, value)) in chunk.iter().enumerate() {
                    hashed_slots.push((H256(out_hashes[j]), value));
                }
            }
        } else {
            for &(key, value) in items {
                hashed_slots.push((keccak(key), value));
            }
        }
        hashed_slots
    }

    fn route_sharded_slots(
        &mut self,
        (prefix, storage_root): (H256, H256),
        hashed_slots: Vec<(H256, U256)>,
        scheduler: &MerkleScheduler,
        dirty_buckets: &mut u16,
        allow_inline_prefetch: bool,
        #[cfg(test)] test_counters: Option<&SubtrieTestCounters>,
    ) -> Result<(usize, bool), StoreError> {
        let already_sharded = self.expected_shards.contains_key(&prefix);
        let promoted_slots = if !already_sharded {
            self.pending_storage_accounts += 1;
            self.remove_dirty_local(&prefix);
            if let Some(local) = self.local_accounts.remove(&prefix) {
                if let Some(prev_trie) = local.trie {
                    self.defer_worker_drop_trie(prev_trie);
                }
                if local.wiped {
                    if let Some(prev_buf) = self.storage_buffer.remove(&prefix) {
                        self.defer_worker_drop_buffer(prev_buf);
                    }
                    self.remove_sharded_prefetch_pending(&prefix);
                    if let Some(prev) = self
                        .storage_tries
                        .insert(prefix, ShardStorageTrie::new(Trie::new_temp()))
                    {
                        self.defer_worker_drop_storage_trie(prev);
                    }
                    for target in 0..16u8 {
                        if target != self.index {
                            scheduler.push_request_unnotified(
                                target,
                                WorkerRequest::DeleteStorage(prefix),
                            );
                            *dirty_buckets |= 1u16 << target;
                        }
                    }
                    self.expected_shards.insert(prefix, 0xFFFF);
                }
                Some((local.storage_root, local.all_slots))
            } else {
                None
            }
        } else {
            None
        };

        enum RoutedBucket {
            Empty,
            One((H256, U256)),
            Many(Vec<(H256, U256)>),
        }

        let mut routed_count = 0usize;
        let mut did_prefetch = false;
        // Replay promoted writes before routing the new ones, keeping each batch's storage root.
        for (storage_root, slots) in promoted_slots
            .into_iter()
            .chain(std::iter::once((storage_root, hashed_slots)))
        {
            routed_count += slots.len();
            let mut per_shard = [const { RoutedBucket::Empty }; 16];
            for (hashed_key, value) in slots {
                let bucket = hashed_key.as_fixed_bytes()[0] >> 4;
                *self.expected_shards.entry(prefix).or_insert(0u16) |= 1 << bucket;
                if bucket == self.index {
                    did_prefetch |= self.push_sharded_slot(
                        prefix,
                        storage_root,
                        hashed_key,
                        value,
                        allow_inline_prefetch && !did_prefetch,
                        #[cfg(test)]
                        test_counters,
                    )?;
                } else {
                    let slot = (hashed_key, value);
                    let bucket = &mut per_shard[bucket as usize];
                    match bucket {
                        RoutedBucket::Empty => *bucket = RoutedBucket::One(slot),
                        RoutedBucket::One(first) => {
                            *bucket = RoutedBucket::Many(vec![*first, slot])
                        }
                        RoutedBucket::Many(slots) => slots.push(slot),
                    }
                }
            }
            for (shard_idx, bucket) in per_shard.into_iter().enumerate() {
                let request = match bucket {
                    RoutedBucket::Empty => continue,
                    RoutedBucket::One((key, value)) => WorkerRequest::MerklizeStorage {
                        prefix,
                        key,
                        value,
                        storage_root,
                    },
                    RoutedBucket::Many(slots) => WorkerRequest::MerklizeStorageBatch {
                        prefix,
                        storage_root,
                        slots,
                    },
                };
                *dirty_buckets |= 1u16 << shard_idx;
                scheduler.push_request_unnotified(shard_idx as u8, request);
            }
        }
        Ok((routed_count, did_prefetch))
    }

    fn advance_pending_slot_routing(
        &mut self,
        scheduler: &MerkleScheduler,
        max_slots: usize,
        #[cfg(test)] test_counters: Option<&SubtrieTestCounters>,
    ) -> Result<(usize, bool), StoreError> {
        let Some(mut pending) = self.pending_slot_routing.take() else {
            return Ok((0, false));
        };
        let raw_chunk = pending.source.take_chunk(max_slots);
        let hashed_chunk = Self::hash_slot_slice(&raw_chunk);

        let mut dirty_buckets = 0u16;
        let res = self.route_sharded_slots(
            (pending.prefix, pending.storage_root),
            hashed_chunk,
            scheduler,
            &mut dirty_buckets,
            false,
            #[cfg(test)]
            test_counters,
        );
        scheduler.notify_urgent_mask(dirty_buckets);
        if !pending.source.is_exhausted() {
            self.pending_slot_routing = Some(pending);
        }
        let (routed_count, did_prefetch) = res?;
        Ok((routed_count, did_prefetch))
    }

    fn state_trie_mut(&mut self) -> Result<&mut Trie, StoreError> {
        if self.state_trie.is_none() {
            let trie = match self.handoff.as_ref() {
                Some(h) => self.trie_ctx.open_state_trie_with_handoff(h)?,
                None => self.trie_ctx.open_state_trie()?,
            };
            self.state_trie = Some(trie);
        }
        Ok(self.state_trie.as_mut().expect("state_trie initialized"))
    }

    /// When cold `ACCOUNT_TRIE` reads have been observed in this block, batch-prefetch distinct
    /// unseen `ProcessAccount` paths from the newly drained bounded inbox quantum via
    /// `Trie::prefetch_sorted` before applying messages in strict FIFO order.
    ///
    /// Speculative prefetch errors are intentionally ignored so canonical error reporting remains
    /// bound to the exact failing message in FIFO order inside [`Self::handle_message`].
    fn prefetch_inbox_account_paths(&mut self, scheduler: &MerkleScheduler) {
        if !scheduler.account_trie_is_cold()
            || self.inbox_prefetched_len >= self.inbox_carryover.len()
        {
            return;
        }
        let mut prefixes = Vec::new();
        for req in self.inbox_carryover.iter().skip(self.inbox_prefetched_len) {
            if let WorkerRequest::ProcessAccount {
                prefix,
                parent_state,
                info,
                storage,
                removed,
                removed_storage,
                ..
            } = req
                && !self.accounts.contains_key(prefix)
                && (parent_state.is_none()
                    || info.is_some()
                    || *removed
                    || *removed_storage
                    || !storage.is_empty())
            {
                prefixes.push(*prefix);
            }
        }
        if prefixes.len() < ACCOUNT_TRIE_INBOX_PREFETCH_MIN_BATCH {
            return;
        }
        prefixes.sort_unstable();
        prefixes.dedup();
        if prefixes.len() < ACCOUNT_TRIE_INBOX_PREFETCH_MIN_BATCH {
            return;
        }
        let paths: Vec<Nibbles> = prefixes
            .iter()
            .map(|p| Nibbles::from_bytes(p.as_bytes()))
            .collect();
        if let Ok(state_trie) = self.state_trie_mut()
            && state_trie.prefetch_sorted(&paths).is_ok()
        {
            self.inbox_prefetched_len = self.inbox_carryover.len();
        }
    }

    fn write_account_to_state_trie(
        &mut self,
        prefix: H256,
        acct: AccountState,
    ) -> Result<(), StoreError> {
        let state_trie = self.state_trie_mut()?;
        let path = prefix.as_bytes();
        if acct != AccountState::default() {
            state_trie.insert_untracked(path.to_vec(), acct.encode_to_vec())?;
            self.state_tombstones.remove(&prefix);
        } else {
            let was_valid = state_trie.root.is_valid();
            state_trie.remove_untracked(path)?;
            if was_valid {
                self.state_tombstones.insert(prefix);
            }
        }
        Ok(())
    }

    fn take_or_open_state_trie(&mut self) -> Result<Trie, StoreError> {
        match self.state_trie.take() {
            Some(trie) => Ok(trie),
            None => match self.handoff.as_ref() {
                Some(h) => self.trie_ctx.open_state_trie_with_handoff(h),
                None => self.trie_ctx.open_state_trie(),
            },
        }
    }

    #[inline]
    fn flush_readiness(&self, phase: SchedulerPhase, all_routing_finished: bool) -> (bool, bool) {
        if self.own_routing_finished {
            if all_routing_finished || self.any_sharded.is_empty() {
                return (false, false);
            }
            return match phase {
                SchedulerPhase::ExecWarming => {
                    if !self.ready_sharded.is_empty() {
                        (true, false)
                    } else {
                        (false, true)
                    }
                }
                SchedulerPhase::ExecPostWarm | SchedulerPhase::Drain => (true, false),
            };
        }
        if !self.dirty_local.is_empty() {
            return (true, false);
        }
        if self.any_sharded.is_empty() {
            return (false, false);
        }
        match phase {
            SchedulerPhase::ExecWarming => {
                if !self.ready_sharded.is_empty() {
                    (true, false)
                } else {
                    (false, true)
                }
            }
            SchedulerPhase::ExecPostWarm | SchedulerPhase::Drain => (true, false),
        }
    }

    #[inline]
    fn has_storage_to_collect(&self) -> bool {
        self.storage_to_collect
            .as_ref()
            .is_some_and(|iter| iter.len() > 0)
    }

    #[inline]
    fn has_pending_storage_work(&self) -> bool {
        !self.pending_storage_batch.is_empty() || self.has_storage_to_collect()
    }

    #[inline]
    fn has_local_to_collect(&self) -> bool {
        self.local_to_collect
            .as_ref()
            .is_some_and(|iter| iter.len() > 0)
    }

    #[inline]
    fn has_pending_local_work(&self) -> bool {
        !self.pending_local_batch.is_empty() || self.has_local_to_collect()
    }

    fn ready_to_collect_state(&self) -> bool {
        self.collect_requested
            && self.own_routing_finished
            && self.sharded_collection_started
            && !self.has_pending_storage_work()
            && !self.has_pending_local_work()
            && self.pending_worker_drops.is_empty()
            && self.pending_storage_accounts == 0
    }

    /// Advances one bounded step of sharded storage trie commit across `pending_storage_batch`:
    /// stages up to `COLLECT_STORAGE_BATCH_SIZE` tries (`<= STREAM_ROUTING_SLOT_QUANTUM` total
    /// dirty slots, always at least 1), commits strictly `<= STREAM_ROUTING_SLOT_QUANTUM` dirty
    /// trie nodes via `NodeRef::commit_many_sequential_budgeted`, and drains shard-local
    /// tombstones within the remaining 64-op budget before emitting `StorageShard`.
    fn advance_storage_batch(&mut self, scheduler: &MerkleScheduler) -> Result<(), StoreError> {
        if self.pending_storage_batch.is_empty() && self.has_storage_to_collect() {
            let mut batch_slots = 0usize;
            while self.pending_storage_batch.len() < COLLECT_STORAGE_BATCH_SIZE {
                if scheduler.is_shutdown() {
                    return Ok(());
                }
                let next_slots = match self
                    .storage_to_collect
                    .as_mut()
                    .and_then(|iter| iter.peek())
                {
                    Some((_, entry)) => entry.dirty_slots,
                    None => break,
                };
                if !self.pending_storage_batch.is_empty()
                    && batch_slots + next_slots > STREAM_COMMIT_NODE_QUANTUM
                {
                    break;
                }
                let (prefix, entry) = self
                    .storage_to_collect
                    .as_mut()
                    .expect("non-empty iter")
                    .next()
                    .expect("checked peek");
                batch_slots += next_slots;
                let commit = PendingStorageCommit::start(prefix, entry, &mut self.failed_payload)?;
                self.pending_storage_batch.push_back(commit);
            }
            if !self.has_storage_to_collect() {
                let _ = self.storage_to_collect.take();
            }
        }

        if self.pending_storage_batch.is_empty() {
            return Ok(());
        }

        let shard_idx = self.index as usize;
        let shard_path = Nibbles::from_hex(vec![self.index]);
        let mut chunk_accs: Vec<Vec<TrieNode>> = (0..self.pending_storage_batch.len())
            .map(|_| Vec::new())
            .collect();
        let nodes_committed = {
            let mut batch_refs: Vec<(Nibbles, &mut NodeRef)> = self
                .pending_storage_batch
                .iter_mut()
                .map(|c| (shard_path.clone(), &mut c.root.choices[shard_idx]))
                .collect();
            NodeRef::commit_many_sequential_budgeted(
                &mut batch_refs,
                &mut chunk_accs,
                STREAM_COMMIT_NODE_QUANTUM,
                &NativeCrypto,
            )
        };
        for (commit, chunk) in self.pending_storage_batch.iter_mut().zip(chunk_accs) {
            if !chunk.is_empty() {
                commit.node_chunks.push_back(chunk);
            }
        }

        let mut remaining_budget = STREAM_COMMIT_NODE_QUANTUM.saturating_sub(nodes_committed);
        let mut dirty_buckets = 0u16;
        while let Some(front) = self.pending_storage_batch.front_mut() {
            if front.root.choices[shard_idx].is_dirty() {
                break;
            }
            if front.tombstones.len() > 0 {
                if remaining_budget == 0 {
                    break;
                }
                let mut tomb_chunk = Vec::new();
                for key in front.tombstones.by_ref().take(remaining_budget) {
                    tomb_chunk.push((Nibbles::from_bytes(key.as_bytes()), Vec::new()));
                }
                remaining_budget = remaining_budget.saturating_sub(tomb_chunk.len());
                if !tomb_chunk.is_empty() {
                    front.node_chunks.push_back(tomb_chunk);
                }
                if front.tombstones.len() > 0 {
                    break;
                }
            }
            let done = self
                .pending_storage_batch
                .pop_front()
                .expect("front exists");
            let bucket = done.prefix.as_fixed_bytes()[0] >> 4;
            scheduler.push_request_unnotified(
                bucket,
                WorkerRequest::StorageShard {
                    prefix: done.prefix,
                    index: self.index,
                    subroot: done.root,
                    node_chunks: done.node_chunks,
                },
            );
            dirty_buckets |= 1u16 << bucket;
        }
        scheduler.notify_urgent_mask(dirty_buckets);
        Ok(())
    }

    /// Advances one bounded step of unsharded local account finalization:
    /// - When `pending_local_batch` is empty, applies slots for up to `COLLECT_STORAGE_BATCH_SIZE`
    ///   accounts (`<= STREAM_ROUTING_SLOT_QUANTUM` total slots, keeping all prepared tries owned
    ///   by `self` across shutdown/error exits so zero prefetched tries drop synchronously on a
    ///   worker), then yields if any slots were mutated so mutation and commit never stack.
    /// - When `pending_local_batch` is non-empty, commits strictly `<= STREAM_ROUTING_SLOT_QUANTUM`
    ///   dirty trie nodes via `NodeRef::commit_many_sequential_budgeted` and emits completed
    ///   accounts to `state_trie`.
    fn finalize_local_batch(
        &mut self,
        scheduler: &MerkleScheduler,
        #[cfg(test)] test_counters: Option<&SubtrieTestCounters>,
    ) -> Result<(), StoreError> {
        let early = !scheduler.all_routing_finished();
        if self.pending_local_batch.is_empty() && self.has_local_to_collect() {
            let mut batch_slots = 0usize;
            while self.pending_local_batch.len() < COLLECT_STORAGE_BATCH_SIZE {
                if scheduler.is_shutdown() {
                    return Ok(());
                }
                let next_slots = match self.local_to_collect.as_mut().and_then(|iter| iter.peek()) {
                    Some((_, local)) => local.all_slots.len(),
                    None => break,
                };
                if !self.pending_local_batch.is_empty()
                    && batch_slots + next_slots > STREAM_ROUTING_SLOT_QUANTUM
                {
                    break;
                }
                let (prefix, local) = self
                    .local_to_collect
                    .as_mut()
                    .expect("non-empty iter")
                    .next()
                    .expect("checked peek");
                let pending = finalize_local_storage_account(
                    &self.trie_ctx,
                    self.handoff.as_ref(),
                    prefix,
                    local,
                    &mut self.failed_payload,
                )?;
                batch_slots += next_slots;
                self.pending_local_batch.push_back(pending);
            }
            if !self.has_local_to_collect() {
                let _ = self.local_to_collect.take();
            }
            // Yield before committing dirty trie nodes if this claim already spent slot mutation
            // budget applying local slots.
            if batch_slots > 0 && !self.pending_local_batch.is_empty() {
                return Ok(());
            }
        }

        if self.pending_local_batch.is_empty() {
            return Ok(());
        }

        let mut chunk_accs: Vec<Vec<TrieNode>> = (0..self.pending_local_batch.len())
            .map(|_| Vec::new())
            .collect();
        {
            let mut batch_refs: Vec<(Nibbles, &mut NodeRef)> = self
                .pending_local_batch
                .iter_mut()
                .map(|item| (Nibbles::default(), &mut item.trie.root))
                .collect();
            let _ = NodeRef::commit_many_sequential_budgeted(
                &mut batch_refs,
                &mut chunk_accs,
                STREAM_COMMIT_NODE_QUANTUM,
                &NativeCrypto,
            );
        }
        for (item, chunk) in self.pending_local_batch.iter_mut().zip(chunk_accs) {
            if !chunk.is_empty() {
                item.node_chunks.push_back(chunk);
            }
        }

        let mut completed_count = 0usize;
        while let Some(front) = self.pending_local_batch.front() {
            if front.trie.root.is_dirty() {
                break;
            }
            let mut item = self.pending_local_batch.pop_front().expect("front exists");
            let new_storage_root = item.trie.hash_no_commit_sequential(&NativeCrypto);
            let mut tail_chunk = Vec::new();
            if new_storage_root == *EMPTY_TRIE_HASH {
                tail_chunk.push((Nibbles::default(), vec![RLP_NULL]));
            }
            item.trie.drain_pending_removals(&mut tail_chunk);
            if !tail_chunk.is_empty() {
                item.node_chunks.push_back(tail_chunk);
            }
            self.defer_worker_drop_trie(item.trie);
            self.storage_nodes
                .push((item.prefix, StorageNodeChunks(item.node_chunks)));
            let old_state = self
                .accounts
                .get_mut(&item.prefix)
                .expect("loaded in ProcessAccount");
            old_state.storage_root = new_storage_root;
            if self.report_storage_roots {
                self.storage_roots.push((item.prefix, new_storage_root));
            }
            let acct_snapshot = *old_state;
            self.write_account_to_state_trie(item.prefix, acct_snapshot)?;
            completed_count += 1;
            if !self.pending_worker_drops.is_empty() {
                break;
            }
        }
        #[cfg(test)]
        if early
            && completed_count > 0
            && let Some(counters) = test_counters
        {
            counters
                .local_early_finalizations
                .fetch_add(completed_count, Ordering::Release);
        }
        let _ = (early, completed_count);
        Ok(())
    }

    fn advance_state_commit(
        &mut self,
        scheduler: &MerkleScheduler,
    ) -> Result<StepOutcome, StoreError> {
        let mut commit = match self.pending_state_commit.take() {
            Some(c) => c,
            None => {
                let state_trie = self.take_or_open_state_trie()?;
                let tombstones = std::mem::take(&mut self.state_tombstones);
                PendingStateCommit::start(state_trie, tombstones, &mut self.failed_payload)?
            }
        };
        if commit.advance(self.index) {
            // Pre-size this shard's committed state subtree within a bounded node quantum only
            // when `DROP_QUEUE` is open with a free slot AND the shard's committed dirty node
            // count does not already exceed the quantum (so oversized shards skip speculative
            // worker walks in O(1) and are sized once on the coordinator's off-lock path).
            const STATE_SUBROOT_PRESIZE_NODE_LIMIT: usize = STREAM_COMMIT_NODE_QUANTUM * 4;
            let choice = &commit.root.choices[self.index as usize];
            let subroot_bytes = if !matches!(choice, NodeRef::Node(..)) {
                Some(0)
            } else if commit.committed_trie_nodes <= STATE_SUBROOT_PRESIZE_NODE_LIMIT {
                drop_queue()
                    .and_then(|queue| queue.available_budget_for_light())
                    .and_then(|budget| {
                        choice.estimated_in_memory_bytes_bounded_nodes(
                            budget,
                            STATE_SUBROOT_PRESIZE_NODE_LIMIT,
                        )
                    })
            } else {
                None
            };
            scheduler.store_collected(
                self.index,
                CollectedStateMsg {
                    index: self.index,
                    subroot: commit.root,
                    subroot_bytes,
                    state_node_chunks: commit.node_chunks,
                    storage_nodes: std::mem::take(&mut self.storage_nodes),
                    storage_roots: std::mem::take(&mut self.storage_roots),
                    prior_storage_roots: std::mem::take(&mut self.prior_storage_roots),
                    prior_code_hashes: std::mem::take(&mut self.prior_code_hashes),
                },
            );
            self.completed = true;
            return Ok(StepOutcome::completed());
        }
        self.pending_state_commit = Some(commit);
        Ok(StepOutcome {
            still_urgent: true,
            still_flush: false,
            deferred_flush: false,
            completed: false,
        })
    }

    fn step(
        &mut self,
        scheduler: &MerkleScheduler,
        phase: SchedulerPhase,
        #[cfg(test)] test_counters: Option<&SubtrieTestCounters>,
    ) -> Result<StepOutcome, StoreError> {
        if self.completed || scheduler.is_shutdown() {
            return Ok(StepOutcome::idle());
        }
        if self.pending_state_commit.is_some() {
            return self.advance_state_commit(scheduler);
        }
        // Drain any pending incremental worker drops (only non-empty when BOTH `DROP_SENDER` and
        // `deferred_garbage` were simultaneously saturated) strictly before popping further inbox
        // messages, bounding both retained memory and per-claim work.
        if !self.pending_worker_drops.is_empty() {
            self.advance_pending_worker_drops(STREAM_ROUTING_SLOT_QUANTUM);
            let drops_all_rf = scheduler.all_routing_finished();
            let still_urgent = !self.pending_worker_drops.is_empty()
                || self.pending_slot_routing.is_some()
                || !self.inbox_carryover.is_empty()
                || !scheduler.inbox_is_empty(self.index)
                || self.ready_to_collect_state()
                || self.has_pending_local_work()
                || self.has_pending_storage_work()
                || self.pending_sharded_finalize.is_some()
                || self.drain_buffers.is_some()
                || (drops_all_rf && !self.sharded_collection_started);
            let (still_flush, deferred_flush) = self.flush_readiness(phase, drops_all_rf);
            return Ok(StepOutcome {
                still_urgent,
                still_flush,
                deferred_flush,
                completed: false,
            });
        }

        // Fair interleaving: once our own shard's routing is finished and independent
        // `local_to_collect` / `pending_local_batch` tries are ready, alternate inbox draining
        // with bounded local finalization steps so a continuous stream of cross-shard
        // `MerklizeStorage` traffic from busy peer shards can never starve independent local
        // finalization.
        if self.own_routing_finished && self.has_pending_local_work() && self.local_finalize_turn {
            self.local_finalize_turn = false;
            self.finalize_local_batch(
                scheduler,
                #[cfg(test)]
                test_counters,
            )?;
            let has_inbox =
                !self.inbox_carryover.is_empty() || !scheduler.inbox_is_empty(self.index);
            let local_finalize_arf = scheduler.all_routing_finished();
            let still_urgent = has_inbox
                || !self.pending_worker_drops.is_empty()
                || self.ready_to_collect_state()
                || self.has_pending_local_work()
                || self.has_pending_storage_work()
                || self.pending_sharded_finalize.is_some()
                || self.drain_buffers.is_some()
                || (local_finalize_arf && !self.sharded_collection_started);
            let (still_flush, deferred_flush) = self.flush_readiness(phase, local_finalize_arf);
            return Ok(StepOutcome {
                still_urgent,
                still_flush,
                deferred_flush,
                completed: false,
            });
        }

        // CRITICAL MEMORY ORDERING:
        // Load `unrouted_shards == 0` with `Acquire` BEFORE draining `inboxes[self.index]`.
        // Every shard `j` pushes all `MerklizeStorage` / `DeleteStorage` messages into
        // `inboxes[self.index]` BEFORE decrementing `unrouted_shards` (`AcqRel`). Observing `0`
        // first guarantees that the subsequent full inbox drain sees 100% of cross-shard storage
        // messages from all 16 shards. While `!all_routing_finished`, bound BOTH inbox message
        // count (`STREAM_INBOX_MSG_QUANTUM`) AND slot hashing/routing work
        // (`STREAM_ROUTING_SLOT_QUANTUM`) per claim while preserving strict per-shard FIFO order.
        let all_routing_finished = scheduler.all_routing_finished();

        // Resume any in-progress chunked slot routing STRICTLY before popping further inbox
        // messages so same-account FIFO order (subsequent updates, wipes, `FinishRouting`) is
        // preserved while yielding cleanly between chunks on low-core hosts.
        if self.pending_slot_routing.is_some() {
            self.advance_pending_slot_routing(
                scheduler,
                STREAM_ROUTING_SLOT_QUANTUM,
                #[cfg(test)]
                test_counters,
            )?;
            let still_urgent = !self.pending_worker_drops.is_empty()
                || self.pending_slot_routing.is_some()
                || !self.inbox_carryover.is_empty()
                || !scheduler.inbox_is_empty(self.index);
            let (still_flush, deferred_flush) = self.flush_readiness(phase, all_routing_finished);
            return Ok(StepOutcome {
                still_urgent,
                still_flush,
                deferred_flush,
                completed: false,
            });
        }

        let inbox_has_more = if self.inbox_carryover.len() < STREAM_INBOX_MSG_QUANTUM {
            let need = STREAM_INBOX_MSG_QUANTUM - self.inbox_carryover.len();
            scheduler.drain_inbox_into(self.index, &mut self.inbox_carryover, need)
        } else {
            !scheduler.inbox_is_empty(self.index)
        };
        self.prefetch_inbox_account_paths(scheduler);

        let had_incoming = !self.inbox_carryover.is_empty();
        let mut msgs_processed = 0usize;
        let mut slots_routed = 0usize;
        let mut did_prefetch = false;
        while let Some(front) = self.inbox_carryover.front() {
            if scheduler.is_shutdown() {
                return Ok(StepOutcome::idle());
            }
            // Peek-before-pop slot budget check: charge BOTH promotion replay slots (for local
            // accounts crossing `STREAM_LOCAL_STORAGE_SHARD_THRESHOLD`) AND incoming
            // `MerklizeStorage` slots so no claim exceeds `STREAM_ROUTING_SLOT_QUANTUM` (64),
            // including when draining remaining receiver queues after `all_routing_finished`.
            if slots_routed > 0 {
                let next_slots = match front {
                    WorkerRequest::ProcessAccount {
                        prefix, storage, ..
                    } => {
                        let incoming = storage.len();
                        if incoming > 0 && !self.expected_shards.contains_key(prefix) {
                            let existing = self
                                .local_accounts
                                .get(prefix)
                                .map_or(0, |l| l.all_slots.len());
                            if existing + incoming >= STREAM_LOCAL_STORAGE_SHARD_THRESHOLD {
                                existing + incoming
                            } else {
                                incoming
                            }
                        } else {
                            incoming
                        }
                    }
                    WorkerRequest::MerklizeStorage { .. } => 1,
                    WorkerRequest::MerklizeStorageBatch { slots, .. } => slots.len(),
                    _ => 0,
                };
                if next_slots > 0 && slots_routed + next_slots > STREAM_ROUTING_SLOT_QUANTUM {
                    break;
                }
            }
            let already_prefetched = self.inbox_prefetched_len > 0;
            let msg = self.inbox_carryover.pop_front().expect("checked front");
            self.inbox_prefetched_len = self.inbox_prefetched_len.saturating_sub(1);
            let (routed, msg_prefetched) = self.handle_message_inner(
                msg,
                already_prefetched,
                scheduler,
                phase,
                #[cfg(test)]
                test_counters,
            )?;
            msgs_processed += 1;
            slots_routed += routed;
            did_prefetch |= msg_prefetched;
            // Cap inline threshold prefetches to AT MOST ONE 64-key batch per claim so a burst
            // of `MerklizeStorage` messages yields cleanly across shards on 1t/6t hosts, and
            // yield immediately if `pending_worker_drops` queued a large wipe drop under
            // `DROP_SENDER` saturation.
            if self.pending_slot_routing.is_some()
                || !self.pending_worker_drops.is_empty()
                || did_prefetch
                || msgs_processed >= STREAM_INBOX_MSG_QUANTUM
                || slots_routed >= STREAM_ROUTING_SLOT_QUANTUM
            {
                break;
            }
        }
        if !self.pending_worker_drops.is_empty() {
            let (still_flush, deferred_flush) = self.flush_readiness(phase, all_routing_finished);
            return Ok(StepOutcome {
                still_urgent: true,
                still_flush,
                deferred_flush,
                completed: false,
            });
        }
        let has_more_inbox = self.pending_slot_routing.is_some()
            || !self.inbox_carryover.is_empty()
            || inbox_has_more;

        // Once all 16 shards have completed routing AND this shard has drained every cross-shard
        // `MerklizeStorage` / `DeleteStorage` (`!has_more_inbox`), stream `storage_buffer` once
        // via a retained `drain_buffers` iterator (zero quadratic hash-table prefix scans) and
        // apply deduplicated final sharded slot values bounded by BOTH `COLLECT_STORAGE_BATCH_SIZE`
        // accounts AND `STREAM_DRAIN_SLOT_QUANTUM` slots per claim, including prefetch work.
        if all_routing_finished && !has_more_inbox && !self.sharded_collection_started {
            // Yield before entering buffer finalization if this claim already spent its budget
            // draining inbox messages or executing an inline threshold prefetch.
            if had_incoming {
                return Ok(StepOutcome {
                    still_urgent: true,
                    still_flush: false,
                    deferred_flush: false,
                    completed: false,
                });
            }
            self.ready_sharded
                .clear(&mut self.deferred_garbage, &mut self.pending_worker_drops);
            self.any_sharded
                .clear(&mut self.deferred_garbage, &mut self.pending_worker_drops);
            if !self.pending_worker_drops.is_empty() {
                return Ok(StepOutcome {
                    still_urgent: true,
                    still_flush: false,
                    deferred_flush: false,
                    completed: false,
                });
            }
            if self.drain_buffers.is_none() && !self.storage_buffer.is_empty() {
                self.drain_buffers = Some(std::mem::take(&mut self.storage_buffer).into_iter());
            }
            let mut slots_processed = 0usize;
            let mut accounts_started = 0usize;
            while slots_processed < STREAM_DRAIN_SLOT_QUANTUM {
                if scheduler.is_shutdown() {
                    return Ok(StepOutcome::idle());
                }
                if self.pending_sharded_finalize.is_none() {
                    if accounts_started >= COLLECT_STORAGE_BATCH_SIZE {
                        break;
                    }
                    let next_entry = self.drain_buffers.as_mut().and_then(|iter| iter.next());
                    let Some((prefix, buf)) = next_entry else {
                        self.drain_buffers = None;
                        break;
                    };
                    self.pending_sharded_finalize = Some(PendingShardedFinalize::from_buffer(
                        &mut self.storage_tries,
                        &self.trie_ctx,
                        self.handoff.as_ref(),
                        prefix,
                        buf,
                        &mut self.failed_payload,
                    )?);
                    accounts_started += 1;
                }
                let fin = self
                    .pending_sharded_finalize
                    .as_mut()
                    .expect("finalizer initialized");
                let budget = STREAM_DRAIN_SLOT_QUANTUM - slots_processed;
                let trie = self
                    .storage_tries
                    .get_mut(&fin.prefix)
                    .expect("opened in from_buffer");
                let prefetched =
                    prefetch_sharded_keys(&mut trie.trie, &mut fin.unprefetched_keys, budget)?;
                if prefetched > 0 {
                    // Yield after one prefetch chunk, even when there is budget left to apply.
                    break;
                }
                slots_processed += fin.apply_chunk(trie, budget)?;
                if fin.is_done() {
                    self.pending_sharded_finalize = None;
                } else {
                    break;
                }
            }
            let has_more_buffers = self
                .drain_buffers
                .as_ref()
                .is_some_and(|iter| iter.len() > 0);
            if self.pending_sharded_finalize.is_some() || has_more_buffers {
                return Ok(StepOutcome {
                    still_urgent: true,
                    still_flush: false,
                    deferred_flush: false,
                    completed: false,
                });
            }
            self.drain_buffers = None;
            if !self.storage_tries.is_empty() {
                self.storage_to_collect = Some(
                    std::mem::take(&mut self.storage_tries)
                        .into_iter()
                        .peekable(),
                );
            }
            self.sharded_collection_started = true;
            // Yield before entering trie commit if this claim already spent its mutation budget
            // finalizing sharded storage buffers so commit never piles on top of a full mutation
            // quantum.
            if (slots_processed > 0 || accounts_started > 0) && self.has_storage_to_collect() {
                return Ok(StepOutcome {
                    still_urgent: true,
                    still_flush: false,
                    deferred_flush: false,
                    completed: false,
                });
            }
        }

        // Fast-path state subtrie commit (bounded to <= 64 dirty nodes or tombstones per claim).
        // Yield once if this claim already spent its budget draining inbox messages.
        if !has_more_inbox && self.ready_to_collect_state() {
            if had_incoming {
                return Ok(StepOutcome {
                    still_urgent: true,
                    still_flush: false,
                    deferred_flush: false,
                    completed: false,
                });
            }
            return self.advance_state_commit(scheduler);
        }

        // While execution is still streaming (`!own_routing_finished`), inbox routing takes strict
        // priority over background storage flushes: if we just processed inbox messages, yield
        // back to the scheduler so any peer shard with urgent inbox work runs first (preserving
        // `still_urgent = has_more_inbox` for bounded leftovers). When claimed with an empty
        // inbox, flush a bounded O(1) quantum of local/sharded storage buffers.
        if !self.own_routing_finished {
            if !had_incoming {
                self.run_background_flush_step(
                    scheduler,
                    phase,
                    #[cfg(test)]
                    test_counters,
                )?;
            }
            let (still_flush, deferred_flush) = self.flush_readiness(phase, all_routing_finished);
            return Ok(StepOutcome {
                still_urgent: has_more_inbox,
                still_flush,
                deferred_flush,
                completed: false,
            });
        }

        // `own_routing_finished == true`:
        // - If we still have leftover inbox messages OR just processed incoming messages on this
        //   claim (e.g. `FinishRouting`, `MerklizeStorage`, or `StorageShard`), yield before
        //   entering trie commit or local finalization so no claim combines inbox work with a
        //   commit/local batch; arm `local_finalize_turn` so ready local work runs on the very
        //   next claim even under continuous cross-shard `MerklizeStorage` traffic.
        if has_more_inbox || had_incoming {
            if self.has_pending_local_work() {
                self.local_finalize_turn = true;
            }
            let (still_flush, deferred_flush) = self.flush_readiness(phase, all_routing_finished);
            return Ok(StepOutcome {
                still_urgent: has_more_inbox
                    || self.ready_to_collect_state()
                    || self.has_pending_storage_work()
                    || self.has_pending_local_work(),
                still_flush,
                deferred_flush,
                completed: false,
            });
        }

        // Peer prefetch: when waiting for other shards to finish routing, prefetch arriving
        // sharded storage buffers so they are ready when all_routing_finished flips true.
        if !all_routing_finished
            && !self.any_sharded.is_empty()
            && !self.has_pending_storage_work()
            && !self.has_pending_local_work()
            && (phase != SchedulerPhase::ExecWarming || !self.ready_sharded.is_empty())
        {
            self.run_background_flush_step(
                scheduler,
                phase,
                #[cfg(test)]
                test_counters,
            )?;
            let (still_flush, deferred_flush) = self.flush_readiness(phase, all_routing_finished);
            return Ok(StepOutcome {
                still_urgent: false,
                still_flush,
                deferred_flush,
                completed: false,
            });
        }

        if self.has_pending_storage_work() {
            self.advance_storage_batch(scheduler)?;
        } else if self.has_pending_local_work() {
            self.finalize_local_batch(
                scheduler,
                #[cfg(test)]
                test_counters,
            )?;
        }

        // Yield once before entering incremental state subtrie commit if this claim just executed
        // storage/local finalization work.
        let (still_flush, deferred_flush) = self.flush_readiness(phase, all_routing_finished);
        let still_urgent = !self.pending_worker_drops.is_empty()
            || self.ready_to_collect_state()
            || self.has_pending_storage_work()
            || self.has_pending_local_work()
            || (all_routing_finished && !self.sharded_collection_started);
        Ok(StepOutcome {
            still_urgent,
            still_flush,
            deferred_flush,
            completed: false,
        })
    }

    fn run_background_flush_step(
        &mut self,
        scheduler: &MerkleScheduler,
        phase: SchedulerPhase,
        #[cfg(test)] test_counters: Option<&SubtrieTestCounters>,
    ) -> Result<(), StoreError> {
        let (local_quantum, sharded_quantum, allow_small_sharded) = match phase {
            SchedulerPhase::ExecWarming => (STREAM_WARMING_LOCAL_FLUSH_QUANTUM, 1usize, false),
            SchedulerPhase::ExecPostWarm | SchedulerPhase::Drain => (
                STREAM_POST_WARM_LOCAL_FLUSH_QUANTUM,
                STREAM_POST_WARM_SHARDED_FLUSH_QUANTUM,
                true,
            ),
        };

        // 1. Strict O(1) pop of up to `sharded_quantum` live sharded storage buffers
        //    (`FifoPrefixSet` maintains zero stale entries).
        let mut sharded_flushed = 0usize;
        while sharded_flushed < sharded_quantum {
            if scheduler.is_shutdown() {
                return Ok(());
            }
            let next_prefix = if let Some(prefix) = self.ready_sharded.pop_front() {
                self.any_sharded.remove(&prefix);
                Some(prefix)
            } else if allow_small_sharded && let Some(prefix) = self.any_sharded.pop_front() {
                self.ready_sharded.remove(&prefix);
                Some(prefix)
            } else {
                None
            };
            let Some(prefix) = next_prefix else {
                break;
            };
            if let Some(buf) = self.storage_buffer.get_mut(&prefix)
                && !buf.unprefetched_keys.is_empty()
            {
                prefetch_sharded_buffer(
                    &mut self.storage_tries,
                    &self.trie_ctx,
                    self.handoff.as_ref(),
                    prefix,
                    buf,
                )?;
                let remaining = buf.unprefetched_keys.len();
                if remaining > 0 {
                    self.update_sharded_prefetch_pending(prefix, remaining);
                }
                sharded_flushed += 1;
                #[cfg(test)]
                if let Some(counters) = test_counters {
                    counters
                        .sharded_idle_flushes
                        .fetch_add(1, Ordering::Release);
                    if phase == SchedulerPhase::ExecWarming {
                        counters
                            .warming_sharded_flushes
                            .fetch_add(1, Ordering::Release);
                    }
                }
            }
        }

        // 2. Strict O(1) pop of up to `local_quantum` live dirty local storage accounts.
        let mut local_flushed = 0usize;
        while local_flushed < local_quantum {
            if scheduler.is_shutdown() {
                return Ok(());
            }
            let Some(prefix) = self.dirty_local.pop_front() else {
                break;
            };
            if let Some(local) = self.local_accounts.get_mut(&prefix) {
                flush_local_storage_account(&self.trie_ctx, self.handoff.as_ref(), prefix, local)?;
                local_flushed += 1;
                #[cfg(test)]
                if let Some(counters) = test_counters {
                    counters.local_idle_flushes.fetch_add(1, Ordering::Release);
                    if phase == SchedulerPhase::ExecWarming {
                        counters
                            .warming_local_flushes
                            .fetch_add(1, Ordering::Release);
                    }
                }
            }
        }
        Ok(())
    }

    #[cfg(test)]
    fn handle_message(
        &mut self,
        msg: WorkerRequest,
        scheduler: &MerkleScheduler,
        phase: SchedulerPhase,
        test_counters: Option<&SubtrieTestCounters>,
    ) -> Result<(usize, bool), StoreError> {
        self.handle_message_inner(msg, false, scheduler, phase, test_counters)
    }

    fn handle_message_inner(
        &mut self,
        msg: WorkerRequest,
        already_prefetched: bool,
        scheduler: &MerkleScheduler,
        phase: SchedulerPhase,
        #[cfg(test)] test_counters: Option<&SubtrieTestCounters>,
    ) -> Result<(usize, bool), StoreError> {
        let mut slots_routed = 0usize;
        let mut did_prefetch = false;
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
                let mut dirty_buckets = 0u16;

                let should_sample =
                    !self.sampled_account_trie_latency && !scheduler.account_trie_is_cold();
                let mut sampled_elapsed: Option<std::time::Duration> = None;

                // Load parent account state once per account. Prefer the authoritative state
                // already cached in `CachingDatabase` / `FlatStateCache`, falling back to
                // `state_trie.get()` whenever absent. For storage-only updates, prefetch the
                // state-trie path now so its branch nodes warm during execution overlap.
                if !self.accounts.contains_key(&prefix) {
                    let state_trie = self.state_trie_mut()?;
                    if !already_prefetched && info.is_none() && !account_storage.is_empty() {
                        let t0 = should_sample.then(std::time::Instant::now);
                        let _ =
                            state_trie.prefetch_sorted(&[Nibbles::from_bytes(prefix.as_bytes())]);
                        if let Some(t0) = t0 {
                            sampled_elapsed = Some(t0.elapsed());
                        }
                    }
                    let account_state = match parent_state {
                        Some(cached) => {
                            #[cfg(test)]
                            if let Some(counters) = test_counters {
                                counters.cached_parent_hits.fetch_add(1, Ordering::Release);
                            }
                            #[cfg(debug_assertions)]
                            {
                                let t0 = (should_sample && sampled_elapsed.is_none())
                                    .then(std::time::Instant::now);
                                let from_trie = match state_trie.get(prefix.as_bytes())? {
                                    Some(rlp) => AccountState::decode(&rlp)?,
                                    None => AccountState::default(),
                                };
                                if let Some(t0) = t0
                                    && t0.elapsed() >= ACCOUNT_TRIE_COLD_SAMPLE_THRESHOLD
                                {
                                    sampled_elapsed = Some(t0.elapsed());
                                }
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
                            let t0 = (should_sample && sampled_elapsed.is_none())
                                .then(std::time::Instant::now);
                            let rlp_res = state_trie.get(prefix.as_bytes());
                            if let Some(t0) = t0 {
                                let elapsed = t0.elapsed();
                                // `state_trie.get` can hit `ACCOUNT_FLATKEYVALUE` directly without
                                // traversing trie nodes; only consume the shard sample here if it
                                // already proved cold latency, otherwise leave the sample for the
                                // subsequent `write_account_to_state_trie`.
                                if elapsed >= ACCOUNT_TRIE_COLD_SAMPLE_THRESHOLD {
                                    sampled_elapsed = Some(elapsed);
                                }
                            }
                            match rlp_res? {
                                Some(rlp) => AccountState::decode(&rlp)?,
                                None => AccountState::default(),
                            }
                        }
                    };
                    self.accounts.insert(prefix, account_state);
                }

                // Apply info immediately and insert into trie
                if let Some(info) = info {
                    let acct = self.accounts.get_mut(&prefix).expect("just loaded");
                    if acct.code_hash != info.code_hash
                        || (has_code && acct.code_hash != *EMPTY_KECCAK_HASH)
                    {
                        self.prior_code_hashes
                            .entry(prefix)
                            .or_insert(acct.code_hash);
                    }
                    acct.nonce = info.nonce;
                    acct.balance = info.balance;
                    acct.code_hash = info.code_hash;
                    let acct_snapshot = *acct;
                    if should_sample && sampled_elapsed.is_none() {
                        let _ = self.state_trie_mut()?;
                        let t0 = std::time::Instant::now();
                        let write_res = self.write_account_to_state_trie(prefix, acct_snapshot);
                        sampled_elapsed = Some(t0.elapsed());
                        self.sampled_account_trie_latency = true;
                        if sampled_elapsed.is_some_and(|d| d >= ACCOUNT_TRIE_COLD_SAMPLE_THRESHOLD)
                        {
                            scheduler.note_cold_account_trie_shard(self.index);
                        }
                        write_res?;
                    } else {
                        self.write_account_to_state_trie(prefix, acct_snapshot)?;
                    }
                }
                if let Some(elapsed) = sampled_elapsed
                    && !self.sampled_account_trie_latency
                {
                    self.sampled_account_trie_latency = true;
                    if elapsed >= ACCOUNT_TRIE_COLD_SAMPLE_THRESHOLD {
                        scheduler.note_cold_account_trie_shard(self.index);
                    }
                }

                if removed || removed_storage {
                    let acct = self.accounts.get_mut(&prefix).expect("just loaded");
                    if self.report_storage_roots && self.recorded_prior_roots.insert(prefix) {
                        self.prior_storage_roots.push((prefix, acct.storage_root));
                    }
                    acct.storage_root = *EMPTY_TRIE_HASH;
                    if let Some(expected) = self.expected_shards.get_mut(&prefix) {
                        // Already promoted to sharded: wipe locally and broadcast DeleteStorage.
                        *expected = 0xFFFF;
                        if let Some(prev_buf) = self.storage_buffer.remove(&prefix) {
                            self.defer_worker_drop_buffer(prev_buf);
                        }
                        self.remove_sharded_prefetch_pending(&prefix);
                        if let Some(prev) = self
                            .storage_tries
                            .insert(prefix, ShardStorageTrie::new(Trie::new_temp()))
                        {
                            self.defer_worker_drop_storage_trie(prev);
                        }
                        for target in 0..16u8 {
                            if target != self.index {
                                scheduler.push_request_unnotified(
                                    target,
                                    WorkerRequest::DeleteStorage(prefix),
                                );
                                dirty_buckets |= 1u16 << target;
                            }
                        }
                    } else {
                        // Keep wipe local unless subsequent writes promote this account.
                        self.remove_dirty_local(&prefix);
                        if let Some(prev) = self.local_accounts.insert(
                            prefix,
                            LocalStorageAccount {
                                storage_root: *EMPTY_TRIE_HASH,
                                wiped: true,
                                all_slots: Vec::new(),
                                prefetched_len: 0,
                                trie: Some(Trie::new_temp()),
                            },
                        ) && let Some(prev_trie) = prev.trie
                        {
                            self.defer_worker_drop_trie(prev_trie);
                        }
                    }
                    if removed {
                        scheduler.notify_urgent_mask(dirty_buckets);
                        return Ok((slots_routed, did_prefetch));
                    }
                }

                if !account_storage.is_empty() {
                    let storage_root = self
                        .accounts
                        .get(&prefix)
                        .map(|a| a.storage_root)
                        .unwrap_or(*EMPTY_TRIE_HASH);

                    let already_sharded = self.expected_shards.contains_key(&prefix);
                    let existing_local_len = self
                        .local_accounts
                        .get(&prefix)
                        .map_or(0, |l| l.all_slots.len());
                    let incoming_len = account_storage.len();
                    let promotion_cost = if !already_sharded
                        && existing_local_len + incoming_len >= STREAM_LOCAL_STORAGE_SHARD_THRESHOLD
                    {
                        existing_local_len
                    } else {
                        0
                    };
                    let first_chunk_budget = STREAM_ROUTING_SLOT_QUANTUM
                        .saturating_sub(promotion_cost)
                        .max(1);

                    let raw_slots: Vec<(H256, U256)> = match account_storage {
                        ProcessAccountStorage::Empty => Vec::new(),
                        ProcessAccountStorage::Chunk(slots) => {
                            if slots.len() > first_chunk_budget {
                                self.pending_slot_routing = Some(PendingSlotRouting {
                                    prefix,
                                    storage_root,
                                    source: PendingSlotSource::Vec(slots, 0),
                                });
                                scheduler.notify_urgent_mask(dirty_buckets);
                                let (routed, prefetched) = self.advance_pending_slot_routing(
                                    scheduler,
                                    first_chunk_budget,
                                    #[cfg(test)]
                                    test_counters,
                                )?;
                                return Ok((slots_routed + routed, did_prefetch || prefetched));
                            }
                            slots
                        }
                        ProcessAccountStorage::Owned(map) => {
                            if map.len() > first_chunk_budget {
                                // Large owned map (or promotion exceeding quantum): move directly
                                // into lazy zero-copy `IntoIter` so this claim scans/routes at
                                // most `STREAM_ROUTING_SLOT_QUANTUM` total slots.
                                self.pending_slot_routing = Some(PendingSlotRouting {
                                    prefix,
                                    storage_root,
                                    source: PendingSlotSource::Owned(map.into_iter()),
                                });
                                scheduler.notify_urgent_mask(dirty_buckets);
                                let (routed, prefetched) = self.advance_pending_slot_routing(
                                    scheduler,
                                    first_chunk_budget,
                                    #[cfg(test)]
                                    test_counters,
                                )?;
                                return Ok((slots_routed + routed, did_prefetch || prefetched));
                            }
                            map.into_iter().collect()
                        }
                        ProcessAccountStorage::Shared { batch, index } => {
                            let map = batch
                                .get(index)
                                .map(|u| &u.added_storage)
                                .expect("valid shared index");
                            if map.len() > first_chunk_budget {
                                let all: Vec<(H256, U256)> =
                                    map.iter().map(|(&k, &v)| (k, v)).collect();
                                self.pending_slot_routing = Some(PendingSlotRouting {
                                    prefix,
                                    storage_root,
                                    source: PendingSlotSource::Vec(all, 0),
                                });
                                scheduler.notify_urgent_mask(dirty_buckets);
                                let (routed, prefetched) = self.advance_pending_slot_routing(
                                    scheduler,
                                    first_chunk_budget,
                                    #[cfg(test)]
                                    test_counters,
                                )?;
                                return Ok((slots_routed + routed, did_prefetch || prefetched));
                            }
                            map.iter().map(|(&k, &v)| (k, v)).collect()
                        }
                    };
                    let hashed_slots = Self::hash_slot_slice(&raw_slots);

                    if !already_sharded
                        && existing_local_len + hashed_slots.len()
                            < STREAM_LOCAL_STORAGE_SHARD_THRESHOLD
                    {
                        slots_routed += hashed_slots.len();
                        // Small storage update: keep local on this owning shard.
                        let local = self.local_accounts.entry(prefix).or_insert_with(|| {
                            LocalStorageAccount {
                                storage_root,
                                wiped: false,
                                all_slots: Vec::with_capacity(hashed_slots.len()),
                                prefetched_len: 0,
                                trie: None,
                            }
                        });
                        local.all_slots.extend(hashed_slots);
                        self.enqueue_dirty_local(prefix);
                    } else {
                        // Already sharded OR crossing the threshold: route across 16 shards,
                        // charging BOTH promoted local slots and new slots against the budget.
                        let inline_prefetch = self.pending_slot_routing.is_none()
                            && self.inbox_carryover.is_empty()
                            && phase != SchedulerPhase::Drain;
                        let (routed, prefetched) = self.route_sharded_slots(
                            (prefix, storage_root),
                            hashed_slots,
                            scheduler,
                            &mut dirty_buckets,
                            inline_prefetch,
                            #[cfg(test)]
                            test_counters,
                        )?;
                        slots_routed += routed;
                        did_prefetch |= prefetched;
                    }
                }

                scheduler.notify_urgent_mask(dirty_buckets);
            }
            WorkerRequest::MerklizeStorage {
                prefix,
                key,
                value,
                storage_root,
            } => {
                slots_routed += 1;
                did_prefetch |= self.push_sharded_slot(
                    prefix,
                    storage_root,
                    key,
                    value,
                    true,
                    #[cfg(test)]
                    test_counters,
                )?;
            }
            WorkerRequest::MerklizeStorageBatch {
                prefix,
                storage_root,
                slots,
            } => {
                slots_routed += slots.len();
                did_prefetch |= self.push_sharded_slots_batch(
                    prefix,
                    storage_root,
                    &slots,
                    true,
                    #[cfg(test)]
                    test_counters,
                )?;
            }
            WorkerRequest::DeleteStorage(prefix) => {
                if let Some(prev_buf) = self.storage_buffer.remove(&prefix) {
                    self.defer_worker_drop_buffer(prev_buf);
                }
                self.remove_sharded_prefetch_pending(&prefix);
                if let Some(prev) = self
                    .storage_tries
                    .insert(prefix, ShardStorageTrie::new(Trie::new_temp()))
                {
                    self.defer_worker_drop_storage_trie(prev);
                }
            }
            WorkerRequest::FinishRouting => {
                if !self.own_routing_finished {
                    self.own_routing_finished = true;
                    // `local_accounts` have zero cross-shard storage routing dependencies:
                    // hand off the ordered iterator in O(1) for immediate bounded finalization
                    // without waiting for other shards' `FinishRouting`.
                    self.dirty_local
                        .clear(&mut self.deferred_garbage, &mut self.pending_worker_drops);
                    if !self.local_accounts.is_empty() {
                        self.local_to_collect = Some(
                            std::mem::take(&mut self.local_accounts)
                                .into_iter()
                                .peekable(),
                        );
                    }
                    scheduler.finish_shard_routing();
                }
            }
            WorkerRequest::StorageShard {
                prefix,
                index: shard_index,
                mut subroot,
                mut node_chunks,
            } => {
                let state = self.storage_state.entry(prefix).or_default();
                match &mut state.storage_root {
                    Some(root) => {
                        root.choices[shard_index as usize] =
                            std::mem::take(&mut subroot.choices[shard_index as usize]);
                    }
                    rootptr => {
                        *rootptr = Some(subroot);
                    }
                }
                // Strictly O(1) linked-list splice: zero `Vec::extend` copies on worker threads.
                state.node_chunks.append(&mut node_chunks);

                let received = {
                    let entry = self.received_shards.entry(prefix).or_insert(0u16);
                    *entry |= 1 << shard_index;
                    *entry
                };
                if received == self.expected_shards.get(&prefix).copied().unwrap_or(0) {
                    // Keep `state` inside `self.storage_state` across fallible parent-trie reads
                    // and root collapse so any storage error NEVER synchronously drops a hot
                    // account's accumulated `node_chunks` on the worker thread.
                    let storage_root = self
                        .storage_state
                        .get_mut(&prefix)
                        .expect("shard without state")
                        .storage_root
                        .take();
                    let reassembled: Result<(H256, Option<Vec<TrieNode>>), StoreError> =
                        if let Some(mut root) = storage_root {
                            // Arrival-order-independent sharded reassembly:
                            // If any unreceived shard holds a `NodeRef::Node(..)` (e.g. because the
                            // first-arriving shard collapsed a parent branch into an untouched
                            // sibling leaf and `branchify` rebuilt that sibling as an unhashed
                            // `Node`), reload the original parent storage root ONCE and restore
                            // every unreceived child directly from the parent root. Untouched
                            // children of a parent branch retain their original `NodeRef::Hash`
                            // (never re-emitted), while children split from a parent leaf/extension
                            // keep their `NodeRef::Node` and commit cleanly after `clear_hash()`.
                            let needs_parent_restore =
                                root.choices.iter().enumerate().any(|(i, c)| {
                                    (received & (1u16 << i)) == 0
                                        && matches!(c, NodeRef::Node(_, _))
                                });
                            let restore_res: Result<(), StoreError> = if needs_parent_restore {
                                let parent_storage_root = self
                                    .accounts
                                    .get(&prefix)
                                    .expect("loaded in ProcessAccount")
                                    .storage_root;
                                if parent_storage_root == *EMPTY_TRIE_HASH {
                                    for (i, choice) in root.choices.iter_mut().enumerate() {
                                        if (received & (1u16 << i)) == 0 {
                                            *choice = NodeRef::default();
                                        }
                                    }
                                    Ok(())
                                } else if let Some(parent_root_node) =
                                    self.handoff.as_ref().and_then(|h| {
                                        h.take_or_clone_node(
                                            Some(prefix),
                                            &[],
                                            parent_storage_root,
                                            false,
                                        )
                                    })
                                {
                                    let mut parent_branch = branchify(parent_root_node);
                                    for (i, choice) in root.choices.iter_mut().enumerate() {
                                        if (received & (1u16 << i)) == 0 {
                                            *choice = std::mem::take(&mut parent_branch.choices[i]);
                                        }
                                    }
                                    Ok(())
                                } else {
                                    match self
                                        .trie_ctx
                                        .open_storage_trie(prefix, parent_storage_root)
                                    {
                                        Ok(parent_trie) => match parent_trie.root_node() {
                                            Ok(parent_root_node) => {
                                                let mut parent_branch = branchify(
                                                    parent_root_node
                                                        .map(Arc::unwrap_or_clone)
                                                        .unwrap_or_else(|| {
                                                            Node::Branch(Box::default())
                                                        }),
                                                );
                                                self.defer_worker_drop_trie(parent_trie);
                                                for (i, choice) in
                                                    root.choices.iter_mut().enumerate()
                                                {
                                                    if (received & (1u16 << i)) == 0 {
                                                        *choice = std::mem::take(
                                                            &mut parent_branch.choices[i],
                                                        );
                                                    }
                                                }
                                                Ok(())
                                            }
                                            Err(err) => {
                                                self.park_failed_payload(parent_trie);
                                                Err(err.into())
                                            }
                                        },
                                        Err(err) => Err(err),
                                    }
                                }
                            } else {
                                Ok(())
                            };
                            match restore_res {
                                Err(err) => {
                                    self.park_failed_payload(root);
                                    Err(err)
                                }
                                Ok(()) => {
                                    for (i, choice) in root.choices.iter_mut().enumerate() {
                                        if (received & (1u16 << i)) == 0 {
                                            choice.clear_hash();
                                        }
                                    }
                                    match collapse_root_node(&self.trie_ctx, Some(prefix), *root) {
                                        Ok(Some(collapsed)) => {
                                            let mut root_ref = NodeRef::from(collapsed);
                                            let mut root_chunk = Vec::new();
                                            let hash = root_ref.commit_sequential(
                                                Nibbles::default(),
                                                &mut root_chunk,
                                                &NativeCrypto,
                                            );
                                            self.defer_worker_drop_node_ref(root_ref);
                                            let chunk =
                                                (!root_chunk.is_empty()).then_some(root_chunk);
                                            Ok((hash.finalize(&NativeCrypto), chunk))
                                        }
                                        Ok(None) => Ok((
                                            *EMPTY_TRIE_HASH,
                                            Some(vec![(Nibbles::default(), vec![RLP_NULL])]),
                                        )),
                                        Err(err) => Err(err),
                                    }
                                }
                            }
                        } else {
                            Ok((*EMPTY_TRIE_HASH, None))
                        };
                    let (new_storage_root, root_chunk) = reassembled?;
                    let mut state = self
                        .storage_state
                        .remove(&prefix)
                        .expect("shard without state");
                    if let Some(chunk) = root_chunk {
                        state.node_chunks.push_back(chunk);
                    }
                    self.storage_nodes
                        .push((prefix, StorageNodeChunks(state.node_chunks)));

                    let old_state = self
                        .accounts
                        .get_mut(&prefix)
                        .expect("loaded in ProcessAccount");
                    old_state.storage_root = new_storage_root;
                    if self.report_storage_roots {
                        self.storage_roots.push((prefix, new_storage_root));
                    }
                    let acct_snapshot = *old_state;
                    self.write_account_to_state_trie(prefix, acct_snapshot)?;

                    self.pending_storage_accounts -= 1;
                }
            }
            WorkerRequest::CollectState => {
                self.collect_requested = true;
            }
            #[cfg(test)]
            WorkerRequest::TestPanicWithDroppingPayload => {
                struct PanickingDrop;
                impl Drop for PanickingDrop {
                    fn drop(&mut self) {
                        panic!("panicking drop payload");
                    }
                }
                std::panic::panic_any(PanickingDrop);
            }
        }
        Ok((slots_routed, did_prefetch))
    }
}

fn run_merkle_worker_loop(
    scheduler: &MerkleScheduler,
    preferred_shard: u8,
    #[cfg(test)] test_counters: Option<&SubtrieTestCounters>,
) {
    let active_shard = std::cell::Cell::new(None::<u8>);
    let mut worker_pin = ethrex_common::utils::WorkerCore0YieldGuard::new_merkle();
    let body = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let mut next = scheduler.claim_next_shard(
            preferred_shard,
            #[cfg(test)]
            test_counters,
        );
        while let Some((shard_idx, phase)) = next {
            worker_pin.sync(phase != SchedulerPhase::Drain);
            active_shard.set(Some(shard_idx));
            let step_result = {
                let mut shard = scheduler.shards[shard_idx as usize]
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                shard.step(
                    scheduler,
                    phase,
                    #[cfg(test)]
                    test_counters,
                )
            };
            match step_result {
                Ok(outcome) => {
                    active_shard.set(None);
                    next = scheduler.release_and_claim_next_shard(
                        shard_idx,
                        outcome,
                        preferred_shard,
                        #[cfg(test)]
                        test_counters,
                    );
                }
                Err(err) => {
                    scheduler.fail(Some(shard_idx), err);
                    active_shard.set(None);
                    return;
                }
            }
        }
    }));
    if let Err(payload) = body {
        let shard = active_shard.get();
        ethrex_vm::backends::levm::dispose_panic_payload(payload);
        let msg = match shard {
            Some(idx) => format!("shard worker {idx} panicked"),
            None => "merkle scheduler worker panicked".to_string(),
        };
        scheduler.fail(shard, StoreError::Custom(msg));
    }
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

fn new_evm_pooled<D: VmDatabase + 'static>(
    blockchain_type: &BlockchainType,
    vm_db: D,
) -> Result<Evm, EvmError> {
    let mut evm = match blockchain_type {
        BlockchainType::L1 => Evm::new_for_l1_pooled(vm_db, ethrex_crypto::native_crypto_arc()),
        BlockchainType::L2(l2_config) => {
            // Keep L2 on fresh tables because `l2_hook` clones `GeneralizedDatabase` during
            // fee-token simulations.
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

/// Maximum number of storage tries committed together per claim so cross-trie
/// depth-synchronized 4/8-way SIMD Keccak stays saturated while still interleaving cleanly.
const COLLECT_STORAGE_BATCH_SIZE: usize = 16;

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
    // Drop `TrieDB` inline and offload only the pure-memory dirty set / nodes off `merkle_drain`.
    defer_drop_trie(trie);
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
        if !value.is_zero() {
            trie.insert(hashed_key.as_bytes().to_vec(), value.encode_to_vec())?;
        }
    }
    for (hashed_key, value) in hashed_storage {
        if value.is_zero() {
            trie.record_pending_removal(hashed_key.as_bytes());
            trie.remove(hashed_key.as_bytes())?;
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
    // Stable sort groups identical keys in arrival order; deduplicate in place
    // keeping the last write per key (last-write-wins) so insert-before-remove
    // ordering never resurrects or deletes a key overwritten later in the slice.
    let mut sorted = hashed_storage.to_vec();
    sorted.sort_by_key(|a| a.0);
    let mut write_idx = 0;
    for read_idx in 0..sorted.len() {
        let entry = sorted[read_idx];
        if write_idx > 0 && sorted[write_idx - 1].0 == entry.0 {
            sorted[write_idx - 1].1 = entry.1;
        } else {
            sorted[write_idx] = entry;
            write_idx += 1;
        }
    }
    sorted.truncate(write_idx);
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
    let inherited_baseline = ethrex_common::utils::pending_thread_baseline_affinity();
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
                            ethrex_common::utils::seed_inherited_baseline_affinity(
                                inherited_baseline,
                            );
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
                                if !value.is_zero() {
                                    trie.insert(
                                        hashed_key.as_bytes().to_vec(),
                                        value.encode_to_vec(),
                                    )?;
                                }
                            }
                            for (hashed_key, value) in &bucket {
                                if value.is_zero() {
                                    trie.record_pending_removal(hashed_key.as_bytes());
                                    trie.remove(hashed_key.as_bytes())?;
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
    defer_drop_root(root_ref);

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

    /// A block imported with witnesses precomputed gets its witness built on the witness
    /// thread, kept in memory and written to the database; the witness built on demand for
    /// it, and the one the re-execution reference builds, are the same bytes.
    #[tokio::test]
    async fn precomputed_and_on_demand_witnesses_match_the_reference() {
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
        let blockchain = Blockchain::new(
            store.clone(),
            BlockchainOptions {
                precompute_witnesses: true,
                ..Default::default()
            },
        );
        // Witnesses are only precomputed once synced.
        blockchain.set_synced();
        let genesis_header = store
            .get_block_header(0)
            .expect("genesis header read")
            .expect("genesis header stored");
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
        let block_template = create_payload(&args, &store, Bytes::new()).expect("template");
        let block = blockchain
            .build_payload(block_template)
            .expect("payload")
            .payload;
        let hash = block.hash();
        blockchain
            .add_block_pipeline(block.clone(), None)
            .expect("import");

        let precomputed = match store.witness_cache().slot(hash) {
            ethrex_storage::WitnessSlot::Ready(json) => json,
            ethrex_storage::WitnessSlot::Pending(waiter) => {
                waiter.wait().await.expect("built on the witness thread")
            }
            ethrex_storage::WitnessSlot::Build(_) => {
                panic!("the import hands the witness to the witness thread")
            }
        };
        let on_demand = blockchain
            .build_block_witness_json(hash)
            .expect("built on demand");
        let reference = serde_json::to_vec(
            &ethrex_common::types::block_execution_witness::RpcExecutionWitness::try_from(
                blockchain
                    .generate_witness_for_blocks(std::slice::from_ref(&block))
                    .await
                    .expect("reference witness"),
            )
            .expect("reference rpc witness"),
        )
        .expect("serialize");
        assert_eq!(precomputed, reference);
        assert_eq!(on_demand, reference);

        // The witness thread writes the witness to the database after publishing it.
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if let Some(json) = store
                .read_persisted_witness_json(block.header.number, hash)
                .expect("witness read")
            {
                assert_eq!(json, reference);
                break;
            }
            assert!(Instant::now() < deadline, "the witness is written");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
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
        let done = WarmingSignal::new(true);
        let vm_for_cache = blockchain
            .new_evm(StoreVmDatabase::new(store.clone(), genesis_header.clone()).unwrap())
            .unwrap();
        let test_cache = CachingDatabase::new(vm_for_cache.db.store.clone(), false);
        let test_commit_gen = store.trie_commit_generation();
        let (seq_list, _, _, _, _) = blockchain
            .handle_merkleization(
                rx1,
                &genesis_header,
                None,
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
                None,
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
                None,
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
                None,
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
                None,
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
                None,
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
                None,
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
                None,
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
                None,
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

    /// Pre-Amsterdam `add_block_pipeline` accepts a valid block and still classifies a corrupted
    /// `header.gas_used` as `InvalidBlockError::GasUsedMismatch` when detailed per-tx gas
    /// breakdown collection is disabled by default.
    #[tokio::test]
    async fn pre_amsterdam_pipeline_preserves_valid_block_and_gas_mismatch_classification() {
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
        let valid_block = build_child(&blockchain, &store, &genesis_header, 1);

        let mut bad_block = valid_block.clone();
        bad_block.header.gas_used = valid_block.header.gas_used.saturating_add(1);
        let err = blockchain
            .add_block_pipeline(bad_block, None)
            .expect_err("corrupted header.gas_used must be rejected");
        assert!(
            matches!(
                err,
                ChainError::InvalidBlock(InvalidBlockError::GasUsedMismatch(actual, expected))
                    if actual == valid_block.header.gas_used
                        && expected == valid_block.header.gas_used.saturating_add(1)
            ),
            "unexpected error: {err:?}"
        );

        blockchain
            .add_block_pipeline(valid_block, None)
            .expect("valid pre-Amsterdam block must succeed through add_block_pipeline");
    }

    /// Fresh-process check that constructing a production `Blockchain::new` installs the
    /// persistent VM worker `io_uring` registration hook before lazy warming pools can be built.
    #[cfg(feature = "rayon")]
    #[test]
    fn blockchain_constructor_installs_persistent_vm_worker_hook() {
        const CHILD_ENV: &str = "ETHREX_TEST_BLOCKCHAIN_VM_HOOK_CHILD";
        const OK_MARKER: &str = "BLOCKCHAIN_VM_HOOK_CHILD_OK";

        if std::env::var(CHILD_ENV).is_err() {
            let exe = std::env::current_exe().expect("current_exe");
            let output = std::process::Command::new(&exe)
                .args([
                    "--exact",
                    "tests::blockchain_constructor_installs_persistent_vm_worker_hook",
                    "--nocapture",
                ])
                .env(CHILD_ENV, "1")
                .output()
                .expect("spawn child test");
            let stdout = String::from_utf8_lossy(&output.stdout);
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(
                output.status.success(),
                "child failed:\nstdout:\n{stdout}\nstderr:\n{stderr}"
            );
            assert!(
                stdout.contains(OK_MARKER),
                "missing marker {OK_MARKER}:\nstdout:\n{stdout}\nstderr:\n{stderr}"
            );
            return;
        }

        let store = Store::new("store.db", EngineType::InMemory).expect("in-memory store");
        let _blockchain = Blockchain::new(
            store,
            BlockchainOptions {
                mempool_prewarm_enabled: false,
                ..BlockchainOptions::default()
            },
        );
        assert!(
            !ethrex_vm::set_persistent_worker_start_hook(|| {}),
            "Blockchain::new must already have installed the persistent VM worker hook"
        );
        println!("{OK_MARKER}");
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
        let warming_done = WarmingSignal::new(true);
        let vm_for_cache = blockchain
            .new_evm(StoreVmDatabase::new(store.clone(), genesis_header.clone()).unwrap())
            .unwrap();
        let test_cache = CachingDatabase::new(vm_for_cache.db.store.clone(), false);
        let test_commit_gen = store.trie_commit_generation();
        let (_, _, _, mut prior_roots, batches) = blockchain
            .handle_merkleization(
                rx,
                &genesis_header,
                None,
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
        let parent_header = BlockHeader {
            parent_hash: genesis_header.hash(),
            number: 1,
            state_root: seed_batch.state_trie_hash,
            gas_limit: genesis_header.gas_limit,
            timestamp: genesis_header.timestamp + 12,
            ..Default::default()
        };
        assert_ne!(parent_header.hash(), genesis_header.hash());
        let parent_block = Block::new(parent_header.clone(), Default::default());
        store
            .store_block_updates_with_parent_state_root(
                UpdateBatch {
                    account_updates: seed_batch.state_updates,
                    storage_updates: seed_batch.storage_updates,
                    wiped_storages: seed_batch.wiped_storages,
                    blocks: vec![parent_block],
                    receipts: vec![],
                    code_updates: seed_batch.code_updates,
                    commit_depth: Some(0),
                    wait_for_flush: true,
                },
                genesis_header.state_root,
            )
            .expect("persist seed state");
        // Flush `parent_header.state_root` to disk and deterministically wait for the flat-KV
        // generator to finish sweeping it, so every pre-wipe account and storage slot (`1..=6` on
        // `0x23..=0x27, 0x2b`) is genuinely populated in `ACCOUNT_FLATKEYVALUE` /
        // `STORAGE_FLATKEYVALUE` before we test post-flush direct and `StateView` reads below.
        let seed_flush_header = BlockHeader {
            parent_hash: parent_header.hash(),
            number: 2,
            state_root: parent_header.state_root,
            gas_limit: parent_header.gas_limit,
            timestamp: parent_header.timestamp + 12,
            ..Default::default()
        };
        assert_ne!(seed_flush_header.hash(), parent_header.hash());
        store
            .store_block_updates_with_parent_state_root(
                UpdateBatch {
                    account_updates: vec![],
                    storage_updates: vec![],
                    wiped_storages: vec![],
                    blocks: vec![Block::new(seed_flush_header.clone(), Default::default())],
                    receipts: vec![],
                    code_updates: vec![],
                    commit_depth: Some(0),
                    wait_for_flush: true,
                },
                parent_header.state_root,
            )
            .expect("flush seed state to disk");
        // `commit_to_disk` above already sent `Continue` to the FKV generator; wait until BOTH the
        // durable `[0xff]` marker AND the in-memory `last_written` frontier are published so
        // direct and `StateView` reads below deterministically take the flat-KV fast path.
        let fkv_deadline = Instant::now() + Duration::from_secs(2);
        while !store
            .flatkeyvalue_fully_generated()
            .expect("check FKV generator status")
            || store.last_written().expect("read FKV frontier").first() != Some(&0xff)
        {
            assert!(
                Instant::now() < fkv_deadline,
                "timed out waiting for FKV generator to finish sweeping seed state"
            );
            std::thread::sleep(Duration::from_millis(2));
        }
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
            .attach_with_generation_and_root(
                parent_header.hash(),
                parent_header.state_root,
                Fork::Prague,
                true,
                || true,
            )
            .0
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
        let warming_done = WarmingSignal::new(true);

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
                None,
                &queue_length,
                &mut max_q,
                false,
                &warming_done,
                true,
                &block_cache,
                cache_commit_gen,
                Some(&subtrie_counters),
                None,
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

        // 3. No duplicate state-trie paths emitted (Item 4: no mid-block pre-collect bloat),
        // and explicit flat-KV leaf tombstones ARE emitted for removed accounts and zeroed slots.
        let mut seen_state_paths: FxHashSet<&Nibbles> = FxHashSet::default();
        for (nib, _) in &streamed.state_updates {
            assert!(
                seen_state_paths.insert(nib),
                "duplicate state_updates node emitted for path {nib:?}"
            );
        }
        let h26_nib = Nibbles::from_bytes(keccak(addr(0x26)).as_bytes());
        assert!(
            streamed
                .state_updates
                .iter()
                .any(|(nib, val)| *nib == h26_nib && val.is_empty()),
            "removed account 0x26 must emit an explicit state leaf tombstone"
        );
        let h23 = keccak(addr(0x23));
        let h23_slot2_nib = Nibbles::from_bytes(keccak(slot(2)).as_bytes());
        assert!(
            streamed
                .storage_updates
                .iter()
                .filter(|(acct, _)| *acct == h23)
                .flat_map(|(_, nodes)| nodes.iter())
                .any(|(nib, val)| *nib == h23_slot2_nib && val.is_empty()),
            "promoted account 0x23 slot 2 must emit an explicit storage leaf tombstone"
        );
        let h27 = keccak(addr(0x27));
        for s in 1..=6u64 {
            let slot_nib = Nibbles::from_bytes(keccak(slot(s)).as_bytes());
            assert!(
                streamed
                    .storage_updates
                    .iter()
                    .filter(|(acct, _)| *acct == h27)
                    .flat_map(|(_, nodes)| nodes.iter())
                    .any(|(nib, val)| *nib == slot_nib && val.is_empty()),
                "emptied local account 0x27 slot {s} must emit an explicit storage leaf tombstone"
            );
        }

        // 4. Persist the streamed diff, flush `post_header.state_root` all the way to disk
        // (committing the post-state layer via a follow-up flush batch whose parent is
        // `post_header.state_root`), and reopen DIRECTLY from the backend DB via
        // `open_direct_state_trie` / `open_direct_storage_trie` (bypassing `TrieLayerCache`)
        // to prove every emitted trie node and tombstone is complete on disk.
        // Construct fresh `BlockHeader`s (never cloning after `.hash()`, which preserves `OnceLock`).
        let post_header = BlockHeader {
            parent_hash: seed_flush_header.hash(),
            number: 3,
            state_root: streamed.state_trie_hash,
            gas_limit: seed_flush_header.gas_limit,
            timestamp: seed_flush_header.timestamp + 12,
            ..Default::default()
        };
        assert_ne!(post_header.hash(), seed_flush_header.hash());
        let post_block = Block::new(post_header.clone(), Default::default());
        store
            .store_block_updates_with_parent_state_root(
                UpdateBatch {
                    account_updates: streamed.state_updates,
                    storage_updates: streamed.storage_updates,
                    wiped_storages: streamed.wiped_storages,
                    blocks: vec![post_block],
                    receipts: vec![],
                    code_updates: streamed.code_updates,
                    commit_depth: Some(0),
                    wait_for_flush: true,
                },
                parent_header.state_root,
            )
            .expect("persist streamed state");

        let flush_header = BlockHeader {
            parent_hash: post_header.hash(),
            number: 4,
            state_root: post_header.state_root,
            gas_limit: post_header.gas_limit,
            timestamp: post_header.timestamp + 12,
            ..Default::default()
        };
        assert_ne!(flush_header.hash(), post_header.hash());
        let flush_block = Block::new(flush_header, Default::default());
        store
            .store_block_updates_with_parent_state_root(
                UpdateBatch {
                    account_updates: vec![],
                    storage_updates: vec![],
                    wiped_storages: vec![],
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

        // Also exercise direct `Trie::get` AND pinned `StateView` point/batch reads against the
        // flushed on-disk state with FKV deterministically active, proving updated slots, zeroed
        // slots (`0x23` slot 2, `0x27` slots 1..=6), and removed account `0x26` all persist
        // cleanly into flat-KV.
        assert!(
            store
                .flatkeyvalue_fully_generated()
                .expect("FKV must stay complete after flush")
        );
        let read_direct_slot = |id: u8, s: u64| -> Option<U256> {
            let hashed_addr = keccak(addr(id));
            let acct_rlp = direct_state
                .get(hashed_addr.as_bytes())
                .expect("direct state get")?;
            let acct = AccountState::decode(&acct_rlp).expect("decode acct");
            if acct.storage_root == *EMPTY_TRIE_HASH {
                return None;
            }
            let st = store
                .open_direct_storage_trie(hashed_addr, acct.storage_root)
                .expect("open direct storage trie");
            st.get(keccak(slot(s)).as_bytes())
                .expect("direct storage get")
                .map(|rlp| U256::decode(&rlp).expect("decode slot"))
        };
        assert_eq!(read_direct_slot(0x20, 1), Some(U256::from(777)));
        assert_eq!(read_direct_slot(0x23, 1), Some(U256::from(9999)));
        assert_eq!(read_direct_slot(0x23, 2), None);
        assert_eq!(read_direct_slot(0x23, 38), Some(U256::from(380)));
        assert_eq!(read_direct_slot(0x24, 51), Some(U256::from(51)));
        assert_eq!(read_direct_slot(0x25, 60), Some(U256::from(60)));
        assert_eq!(read_direct_slot(0x25, 99), Some(U256::from(99)));
        assert_eq!(
            direct_state
                .get(keccak(addr(0x26)).as_bytes())
                .expect("direct removed account get"),
            None
        );
        assert_eq!(read_direct_slot(0x27, 1), None);
        assert_eq!(read_direct_slot(0x28, 900), Some(U256::from(900)));
        assert_eq!(read_direct_slot(0x29, 901), Some(U256::from(901)));
        assert_eq!(read_direct_slot(0x2a, 4), Some(U256::from(4)));
        assert_eq!(read_direct_slot(0x2b, 403), Some(U256::from(403)));

        // Pinned `StateView` point + batch reads (taking the flat-KV fast path) MUST agree with
        // the trie walk for zeroed slots (`0x23` slot 2) and updated/recreated slots.
        let post_view = store
            .unshared_state_view(post_header.state_root)
            .expect("pin post state")
            .expect("post state view present");
        let a23 = addr(0x23);
        let h23_view = keccak(a23);
        let st23_root = post_view
            .account_state(a23)
            .expect("account_state")
            .expect("account 0x23 present")
            .storage_root;
        assert_eq!(
            post_view
                .storage_at_with_root(a23, h23_view, st23_root, slot(2))
                .expect("zeroed slot point read"),
            None,
            "zeroed slot 2 on promoted account 0x23 must not survive in FKV"
        );
        assert_eq!(
            post_view
                .storage_at_with_root(a23, h23_view, st23_root, slot(38))
                .expect("kept slot point read"),
            Some(U256::from(380))
        );
        let (batch23, _) = post_view
            .storage_values_batch(
                &[
                    (h23_view, st23_root, slot(2)),
                    (h23_view, st23_root, slot(38)),
                ],
                false,
            )
            .expect("batch storage read");
        assert_eq!(batch23, vec![None, Some(U256::from(380))]);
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
                // Seed only the first half of `wipe_cleared_keys` in the pre-block trie so the
                // remaining zero-written keys are absent from pre-state, ensuring tombstone
                // assertions below directly verify the post-wipe deduplicated zero-write path.
                added_storage: wipe_cleared_keys
                    .iter()
                    .take(wipe_cleared_keys.len() / 2)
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
        let parent_header = BlockHeader {
            parent_hash: genesis_header.hash(),
            number: 1,
            state_root: seed_batch.state_trie_hash,
            gas_limit: genesis_header.gas_limit,
            timestamp: genesis_header.timestamp + 12,
            ..Default::default()
        };
        assert_ne!(parent_header.hash(), genesis_header.hash());
        let parent_block = Block::new(parent_header.clone(), Default::default());
        store
            .store_block_updates_with_parent_state_root(
                UpdateBatch {
                    account_updates: seed_batch.state_updates,
                    storage_updates: seed_batch.storage_updates,
                    wiped_storages: seed_batch.wiped_storages,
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

        let h_promote = keccak(addr_promote);
        let h_tombstone = keccak(addr_tombstone);
        let h_post_wipe = keccak(addr_post_wipe);
        let bucket_promote = h_promote.as_fixed_bytes()[0] >> 4;
        let bucket_tombstone = h_tombstone.as_fixed_bytes()[0] >> 4;
        let bucket_post_wipe = h_post_wipe.as_fixed_bytes()[0] >> 4;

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

        let budgets = MerkleWorkerBudgets::for_host(6, 6);
        let scheduler = MerkleScheduler::new(trie_ctx.clone(), budgets, true, true);
        let (state_root, all_storage_nodes) = std::thread::scope(|s| {
            struct AbortGuard<'a>(&'a MerkleScheduler);
            impl Drop for AbortGuard<'_> {
                fn drop(&mut self) {
                    self.0.abort();
                }
            }
            let _abort_guard = AbortGuard(&scheduler);

            for worker_idx in 0..budgets.drain {
                let scheduler_ref = &scheduler;
                let counters = Arc::clone(&counters);
                s.spawn(move || {
                    run_merkle_worker_loop(
                        scheduler_ref,
                        worker_idx as u8,
                        Some(counters.as_ref()),
                    );
                });
            }

            // Send TX 1 for `addr_promote` (10 slots -> local) and wait deterministically until
            // its owner shard completes an idle flush of that local trie.
            scheduler.push_request_unnotified(
                bucket_promote,
                WorkerRequest::ProcessAccount {
                    prefix: h_promote,
                    parent_state: None,
                    info: None,
                    storage: ProcessAccountStorage::Owned(tx1_promote_storage),
                    removed: false,
                    removed_storage: false,
                    has_code: false,
                },
            );
            scheduler.notify_urgent_mask(1u16 << bucket_promote);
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
            scheduler.push_request_unnotified(
                bucket_promote,
                WorkerRequest::ProcessAccount {
                    prefix: h_promote,
                    parent_state: None,
                    info: None,
                    storage: ProcessAccountStorage::Owned(tx2_promote_storage),
                    removed: false,
                    removed_storage: false,
                    has_code: false,
                },
            );
            scheduler.push_request_unnotified(
                bucket_tombstone,
                WorkerRequest::ProcessAccount {
                    prefix: h_tombstone,
                    parent_state: None,
                    info: None,
                    storage: ProcessAccountStorage::Owned(tx1_tombstone_storage),
                    removed: false,
                    removed_storage: false,
                    has_code: false,
                },
            );
            scheduler.push_request_unnotified(
                bucket_post_wipe,
                WorkerRequest::ProcessAccount {
                    prefix: h_post_wipe,
                    parent_state: None,
                    info: None,
                    storage: ProcessAccountStorage::Owned(tx1_post_wipe),
                    removed: false,
                    removed_storage: true,
                    has_code: false,
                },
            );
            scheduler.push_request_unnotified(
                bucket_post_wipe,
                WorkerRequest::ProcessAccount {
                    prefix: h_post_wipe,
                    parent_state: None,
                    info: None,
                    storage: ProcessAccountStorage::Owned(tx2_post_wipe),
                    removed: false,
                    removed_storage: false,
                    has_code: false,
                },
            );
            scheduler.push_request_unnotified(
                bucket_post_wipe,
                WorkerRequest::ProcessAccount {
                    prefix: h_post_wipe,
                    parent_state: None,
                    info: None,
                    storage: ProcessAccountStorage::Owned(tx3_post_wipe),
                    removed: false,
                    removed_storage: false,
                    has_code: false,
                },
            );

            scheduler.enter_drain();
            for shard in 0..16u8 {
                scheduler.push_request_unnotified(shard, WorkerRequest::FinishRouting);
                scheduler.push_request_unnotified(shard, WorkerRequest::CollectState);
            }
            scheduler.notify_urgent_mask(0xFFFF);
            scheduler.wait_until_done();

            assert_eq!(
                scheduler.take_error().map(|e| e.to_string()),
                None,
                "shard worker returned error"
            );
            let collected = scheduler.take_collected().expect("all 16 shards collected");
            let mut root = BranchNode::default();
            let mut state_updates = Vec::new();
            let mut storage_nodes: FxHashMap<H256, Vec<TrieNode>> = Default::default();
            for msg in collected {
                for chunk in msg.state_node_chunks {
                    state_updates.extend(chunk);
                }
                for (prefix, chunks) in msg.storage_nodes.into_iter_flat() {
                    storage_nodes.insert(prefix, chunks.into_vec());
                }
                root.choices[msg.index as usize] = msg.subroot.choices[msg.index as usize].clone();
            }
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

    /// Deterministically verifies Phase 1b overlap & batch flush policy (zero arbitrary sleeps):
    /// 1. While `warming_done == false`, `dirty_local_accounts` AND sharded buffers with
    ///    `>= STREAM_STORAGE_PREFETCH_THRESHOLD` (4) slots overlap execution and flush under the
    ///    tight `exec_warming` worker budget instead of stalling until `warming_done`.
    /// 2. Small sharded buffers (`< STREAM_STORAGE_PREFETCH_THRESHOLD`) stay deferred during
    ///    `ExecWarming` and wake promptly to flush as soon as `warming_done` flips `true`
    ///    without receiving any further worker messages.
    /// 3. Pre-enqueued `STREAM_STORAGE_FLUSH_BATCH` (64) bursts trigger mid-routing threshold
    ///    flushes both when `warming_done == true` and when `warming_done == false`.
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

        // Phase 1: While `warming_done == false`:
        // - local accounts flush immediately during `ExecWarming`
        // - sharded buffer with >= 4 slots flushes immediately during `ExecWarming`
        // - sharded buffer with < 4 slots defers until `warming_done.signal()` directly wakes
        //   the scheduler with zero polling timeouts.
        {
            let counters = Arc::new(SubtrieTestCounters::default());
            let warming_done = WarmingSignal::new(false);
            let budgets = MerkleWorkerBudgets::for_host(6, 6);
            assert_eq!(budgets.exec_warming, 1);
            let scheduler = Arc::new(MerkleScheduler::new(
                trie_ctx.clone(),
                budgets,
                false,
                false,
            ));
            warming_done.attach(&scheduler);

            // Enqueue a local account on shard 0 + a 4-slot sharded buffer on shard 1 +
            // a 2-slot sharded buffer on shard 2.
            let mut local_prefix = H256::from_low_u64_be(0x70);
            local_prefix.0[0] &= 0x0f; // bucket 0
            let mut local_slots = SeededHashMap::default();
            local_slots.insert(H256::from_low_u64_be(1), U256::from(99));
            scheduler.push_request_unnotified(
                0,
                WorkerRequest::ProcessAccount {
                    prefix: local_prefix,
                    parent_state: None,
                    info: Some(AccountInfo {
                        code_hash: *EMPTY_KECCAK_HASH,
                        balance: U256::from(1u64),
                        nonce: 1,
                    }),
                    storage: ProcessAccountStorage::Owned(local_slots),
                    removed: false,
                    removed_storage: false,
                    has_code: false,
                },
            );
            let sharded_ready_prefix = H256::from_low_u64_be(0x71);
            for n in 0..STREAM_STORAGE_PREFETCH_THRESHOLD as u64 {
                let mut k = H256::from_low_u64_be(100 + n);
                k.0[0] = (1 << 4) | (k.0[0] & 0x0f);
                scheduler.push_request_unnotified(
                    1,
                    WorkerRequest::MerklizeStorage {
                        prefix: sharded_ready_prefix,
                        key: k,
                        value: U256::from(n + 1),
                        storage_root: *EMPTY_TRIE_HASH,
                    },
                );
            }
            let sharded_small_prefix = H256::from_low_u64_be(0x72);
            for n in 0..2u64 {
                let mut k = H256::from_low_u64_be(200 + n);
                k.0[0] = (2 << 4) | (k.0[0] & 0x0f);
                scheduler.push_request_unnotified(
                    2,
                    WorkerRequest::MerklizeStorage {
                        prefix: sharded_small_prefix,
                        key: k,
                        value: U256::from(n + 1),
                        storage_root: *EMPTY_TRIE_HASH,
                    },
                );
            }
            scheduler.notify_urgent_mask(0b111);

            std::thread::scope(|s| {
                struct AbortGuard<'a>(&'a MerkleScheduler);
                impl Drop for AbortGuard<'_> {
                    fn drop(&mut self) {
                        self.0.abort();
                    }
                }
                let _abort_guard = AbortGuard(&scheduler);

                for worker_idx in 0..budgets.drain {
                    let scheduler_ref = scheduler.as_ref();
                    let counters_worker = Arc::clone(&counters);
                    s.spawn(move || {
                        run_merkle_worker_loop(
                            scheduler_ref,
                            worker_idx as u8,
                            Some(counters_worker.as_ref()),
                        );
                    });
                }

                // Deterministically wait for both the local account AND the >=4-slot sharded
                // buffer to flush while `warming_done` is STILL `false`.
                let deadline = Instant::now() + Duration::from_secs(2);
                while counters.warming_local_flushes.load(Ordering::Acquire) < 1
                    || counters.warming_sharded_flushes.load(Ordering::Acquire) < 1
                {
                    assert!(
                        Instant::now() < deadline,
                        "expected local + >=4-slot sharded overlap flushes during ExecWarming"
                    );
                    std::thread::yield_now();
                }
                assert!(
                    counters
                        .max_warming_concurrent_workers
                        .load(Ordering::Acquire)
                        <= budgets.exec_warming,
                    "ExecWarming exceeded host runnable budget"
                );
                // The 2-slot sharded buffer on shard 2 must still be deferred (not flushed yet).
                assert_eq!(
                    counters.sharded_idle_flushes.load(Ordering::Acquire),
                    1,
                    "small (<4) sharded buffer must defer during ExecWarming"
                );

                // Signal warming done WITHOUT sending another message: shard 2 must wake directly
                // via `notify_warming_done()` and flush its deferred 2-slot sharded buffer.
                warming_done.signal();
                let deadline = Instant::now() + Duration::from_secs(2);
                while counters.sharded_idle_flushes.load(Ordering::Acquire) < 2 {
                    assert!(
                        Instant::now() < deadline,
                        "deferred small sharded buffer missed warming_done false -> true transition"
                    );
                    std::thread::yield_now();
                }
            });
        }

        // Phase 2 & Phase 3: pre-enqueue the exact `STREAM_STORAGE_FLUSH_BATCH` (64) burst
        // BEFORE spawning workers so it hits the mid-routing threshold flush in BOTH warming
        // and post-warm phases (no more 1024-slot warming stall!).
        for (label, warming_flag, prefix_id) in [
            ("ExecPostWarm_64", true, 0x78u64),
            ("ExecWarming_64", false, 0x79u64),
        ] {
            let counters = Arc::new(SubtrieTestCounters::default());
            let budgets = MerkleWorkerBudgets::for_host(6, 6);
            let scheduler = MerkleScheduler::new(trie_ctx.clone(), budgets, false, warming_flag);
            let prefix = H256::from_low_u64_be(prefix_id);
            for n in 0..STREAM_STORAGE_FLUSH_BATCH as u64 {
                scheduler.push_request_unnotified(
                    0,
                    WorkerRequest::MerklizeStorage {
                        prefix,
                        key: make_key_in_bucket0(prefix_id * 10_000 + n),
                        value: U256::from(n + 1),
                        storage_root: *EMPTY_TRIE_HASH,
                    },
                );
            }
            scheduler.notify_urgent_mask(1);

            std::thread::scope(|s| {
                struct AbortGuard<'a>(&'a MerkleScheduler);
                impl Drop for AbortGuard<'_> {
                    fn drop(&mut self) {
                        self.0.abort();
                    }
                }
                let _abort_guard = AbortGuard(&scheduler);

                let scheduler_ref = &scheduler;
                let counters_worker = Arc::clone(&counters);
                s.spawn(move || {
                    run_merkle_worker_loop(scheduler_ref, 0, Some(counters_worker.as_ref()));
                });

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
            });
        }
    }

    /// Deterministically proves `local_accounts` finalize immediately upon their own shard's
    /// `FinishRouting` without waiting for other shards to finish routing (`unrouted_shards > 0`),
    /// while producing a bit-identical state root once all shards complete.
    #[tokio::test]
    async fn phase1b_local_accounts_finalize_before_cross_shard_routing_done() {
        let store = Store::new("store.db", EngineType::InMemory).expect("store");
        let trie_ctx = store
            .open_trie_read_context(*EMPTY_TRIE_HASH)
            .expect("open trie_ctx");
        let counters = Arc::new(SubtrieTestCounters::default());
        let budgets = MerkleWorkerBudgets::for_host(6, 6);
        let scheduler = MerkleScheduler::new(trie_ctx.clone(), budgets, true, false);

        // Pick an account whose hashed address lands in shard 0.
        let addr_local = (1u64..1000)
            .map(Address::from_low_u64_be)
            .find(|a| (keccak(*a).as_fixed_bytes()[0] >> 4) == 0)
            .expect("address in shard 0");
        let hashed_local = keccak(addr_local);
        let local_storage: SeededHashMap<H256, U256> = (1..=5u64)
            .map(|k| (H256::from_low_u64_be(k), U256::from(k * 7)))
            .collect();
        let canonical_update = AccountUpdate {
            address: addr_local,
            removed: false,
            info: Some(AccountInfo {
                code_hash: *EMPTY_KECCAK_HASH,
                balance: U256::from(1234u64),
                nonce: 2,
            }),
            code: None,
            added_storage: local_storage.clone(),
            removed_storage: false,
        };
        let mut canonical_trie = trie_ctx.open_state_trie().expect("canonical trie");
        let canonical = store
            .apply_account_updates_from_trie_batch(&mut canonical_trie, &[canonical_update])
            .expect("canonical batch");

        let state_root = std::thread::scope(|s| {
            struct AbortGuard<'a>(&'a MerkleScheduler);
            impl Drop for AbortGuard<'_> {
                fn drop(&mut self) {
                    self.0.abort();
                }
            }
            let _abort_guard = AbortGuard(&scheduler);

            for worker_idx in 0..budgets.drain {
                let scheduler_ref = &scheduler;
                let counters = Arc::clone(&counters);
                s.spawn(move || {
                    run_merkle_worker_loop(
                        scheduler_ref,
                        worker_idx as u8,
                        Some(counters.as_ref()),
                    );
                });
            }

            // Send ProcessAccount + FinishRouting ONLY to shard 0 (shards 1..16 remain unrouted).
            scheduler.push_request_unnotified(
                0,
                WorkerRequest::ProcessAccount {
                    prefix: hashed_local,
                    parent_state: None,
                    info: Some(AccountInfo {
                        code_hash: *EMPTY_KECCAK_HASH,
                        balance: U256::from(1234u64),
                        nonce: 2,
                    }),
                    storage: ProcessAccountStorage::Owned(local_storage),
                    removed: false,
                    removed_storage: false,
                    has_code: false,
                },
            );
            scheduler.push_request_unnotified(0, WorkerRequest::FinishRouting);
            scheduler.notify_urgent_mask(1);

            let deadline = Instant::now() + Duration::from_secs(2);
            while counters.local_early_finalizations.load(Ordering::Acquire) < 1 {
                assert!(
                    Instant::now() < deadline,
                    "shard 0 did not finalize local_accounts before cross-shard routing finished"
                );
                std::thread::yield_now();
            }
            assert!(
                !scheduler.all_routing_finished(),
                "shards 1..16 must still be unrouted when shard 0 finalized its local account"
            );

            // Now complete routing and collect all 16 shards.
            scheduler.enter_drain();
            scheduler.push_request_unnotified(0, WorkerRequest::CollectState);
            for shard in 1..16u8 {
                scheduler.push_request_unnotified(shard, WorkerRequest::FinishRouting);
                scheduler.push_request_unnotified(shard, WorkerRequest::CollectState);
            }
            scheduler.notify_urgent_mask(0xFFFF);
            scheduler.wait_until_done();

            assert!(scheduler.take_error().is_none());
            let collected = scheduler.take_collected().expect("collected");
            let mut root = BranchNode::default();
            let mut state_updates = Vec::new();
            for msg in collected {
                for chunk in msg.state_node_chunks {
                    state_updates.extend(chunk);
                }
                root.choices[msg.index as usize] = msg.subroot.choices[msg.index as usize].clone();
            }
            let collapsed = collapse_root_node(&trie_ctx, None, root)
                .expect("collapse")
                .expect("non-empty root");
            let mut root_ref = NodeRef::from(collapsed);
            root_ref
                .commit_sequential(Nibbles::default(), &mut state_updates, &NativeCrypto)
                .finalize(&NativeCrypto)
        });

        assert_eq!(state_root, canonical.state_trie_hash);
    }

    /// Stress-tests the Phase 1b scheduler across 1-thread, 6-thread, and 16-thread pools:
    /// - empty blocks (0 updates),
    /// - mixed local + promoted + sharded + wiped + re-inserted + code-changing multi-tx blocks,
    /// - `warming_done == false` transitioning mid-stream,
    /// asserting 100% bit-identical state roots, storage roots, and trie node diffs vs canonical
    /// sequential execution, plus strict adherence to the pool-sized runnable budget.
    #[tokio::test]
    async fn phase1b_scheduler_equivalence_across_1_6_and_16_threads() {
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
        let parent_header = store
            .get_block_header(0)
            .expect("header lookup")
            .expect("genesis header");

        let addr = |id: u64| Address::from_low_u64_be(0x100 + id);
        let slot = |s: u64| H256::from_low_u64_be(s);

        // Construct 4 streaming batches covering:
        // - 20 local-only accounts across all 16 shards (1..6 slots each)
        // - 2 accounts that start local in tx1 and promote to sharded in tx2 (>= 40 slots)
        // - 1 heavy sharded account with 160 slots (triggers threshold flushes)
        // - 1 wiped-then-reinserted account and 1 removed account
        let mut batches: Vec<Vec<AccountUpdate>> = vec![Vec::new(); 4];
        for id in 0..20u64 {
            let mut st = SeededHashMap::default();
            for s in 1..=((id % 5) + 1) {
                st.insert(slot(s), U256::from(id * 100 + s));
            }
            batches[(id as usize) % 4].push(AccountUpdate {
                address: addr(id),
                removed: false,
                info: Some(AccountInfo {
                    code_hash: *EMPTY_KECCAK_HASH,
                    balance: U256::from(1000 + id),
                    nonce: id + 1,
                }),
                code: None,
                added_storage: st,
                removed_storage: false,
            });
        }
        for promo_id in [20u64, 21u64] {
            let tx1_slots: SeededHashMap<H256, U256> = (1..=10u64)
                .map(|s| (slot(s), U256::from(promo_id * 10 + s)))
                .collect();
            let mut tx2_slots: SeededHashMap<H256, U256> = (11..=45u64)
                .map(|s| (slot(s), U256::from(promo_id * 10 + s)))
                .collect();
            tx2_slots.insert(slot(2), U256::zero());
            batches[0].push(AccountUpdate {
                address: addr(promo_id),
                removed: false,
                info: Some(AccountInfo {
                    code_hash: *EMPTY_KECCAK_HASH,
                    balance: U256::from(5000u64),
                    nonce: 1,
                }),
                code: None,
                added_storage: tx1_slots,
                removed_storage: false,
            });
            batches[2].push(AccountUpdate {
                address: addr(promo_id),
                removed: false,
                info: Some(AccountInfo {
                    code_hash: *EMPTY_KECCAK_HASH,
                    balance: U256::from(4500u64),
                    nonce: 2,
                }),
                code: None,
                added_storage: tx2_slots,
                removed_storage: false,
            });
        }
        let heavy_slots: SeededHashMap<H256, U256> =
            (1..=160u64).map(|s| (slot(s), U256::from(s * 3))).collect();
        batches[1].push(AccountUpdate {
            address: addr(30),
            removed: false,
            info: Some(AccountInfo {
                code_hash: *EMPTY_KECCAK_HASH,
                balance: U256::from(9999u64),
                nonce: 3,
            }),
            code: None,
            added_storage: heavy_slots,
            removed_storage: false,
        });
        batches[0].push(AccountUpdate {
            address: addr(31),
            removed: false,
            info: Some(AccountInfo {
                code_hash: *EMPTY_KECCAK_HASH,
                balance: U256::from(10u64),
                nonce: 1,
            }),
            code: None,
            added_storage: [(slot(1), U256::from(11))].into_iter().collect(),
            removed_storage: false,
        });
        batches[3].push(AccountUpdate {
            address: addr(31),
            removed: false,
            info: None,
            code: None,
            added_storage: [(slot(2), U256::from(22))].into_iter().collect(),
            removed_storage: true,
        });

        let mut merged_map: SeededHashMap<Address, AccountUpdate> = SeededHashMap::default();
        for batch in &batches {
            for u in batch.iter().cloned() {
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
        }
        let merged_updates: Vec<AccountUpdate> = merged_map.into_values().collect();
        let mut canonical_trie = store
            .open_state_trie(parent_header.state_root)
            .expect("canonical trie");
        let canonical = store
            .apply_account_updates_from_trie_batch(&mut canonical_trie, &merged_updates)
            .expect("canonical batch");
        let canonical_state_nodes: BTreeMap<Nibbles, Vec<u8>> =
            canonical.state_updates.iter().cloned().collect();
        let canonical_storage_nodes: BTreeMap<H256, BTreeMap<Nibbles, Vec<u8>>> = canonical
            .storage_updates
            .iter()
            .filter(|(_, nodes)| !nodes.is_empty())
            .map(|(h, nodes)| {
                let non_tombstone: BTreeMap<Nibbles, Vec<u8>> = nodes
                    .iter()
                    .filter(|(_, val)| !val.is_empty())
                    .cloned()
                    .collect();
                (*h, non_tombstone)
            })
            .collect();
        let mut expected_storage_roots: BTreeMap<H256, H256> = BTreeMap::new();
        for u in &merged_updates {
            let h = keccak(u.address);
            if u.removed || u.removed_storage || !u.added_storage.is_empty() {
                let expected_root = match canonical_trie.get(h.as_bytes()).expect("canonical get") {
                    Some(rlp) => AccountState::decode(&rlp).expect("decode").storage_root,
                    None => *EMPTY_TRIE_HASH,
                };
                expected_storage_roots.insert(h, expected_root);
            }
        }

        // Assert exact host budget table against explicit literals (not self-referential).
        assert_eq!(
            MerkleWorkerBudgets::for_host(1, 1),
            MerkleWorkerBudgets {
                exec_warming: 1,
                exec_post_warm: 1,
                drain: 1,
            }
        );
        assert_eq!(
            MerkleWorkerBudgets::for_host(6, 6),
            MerkleWorkerBudgets {
                exec_warming: 1,
                exec_post_warm: 3,
                drain: 6,
            }
        );
        assert_eq!(
            MerkleWorkerBudgets::for_host(12, 12),
            MerkleWorkerBudgets {
                exec_warming: 6,
                exec_post_warm: 10,
                drain: 12,
            }
        );
        assert_eq!(
            MerkleWorkerBudgets::for_host(16, 16),
            MerkleWorkerBudgets {
                exec_warming: 8,
                exec_post_warm: 14,
                drain: 16,
            }
        );

        for (label, num_threads, budgets) in [
            (
                "1t",
                1usize,
                MerkleWorkerBudgets {
                    exec_warming: 1,
                    exec_post_warm: 1,
                    drain: 1,
                },
            ),
            (
                "sigma_6t",
                6usize,
                MerkleWorkerBudgets {
                    exec_warming: 1,
                    exec_post_warm: 3,
                    drain: 6,
                },
            ),
            (
                "utility_16t",
                16usize,
                MerkleWorkerBudgets {
                    exec_warming: 8,
                    exec_post_warm: 14,
                    drain: 16,
                },
            ),
        ] {
            let pool = Blockchain::build_merkle_pool_with_threads(num_threads);
            let blockchain = Blockchain::for_test_harness_with_pool(store.clone(), pool);
            let vm_db =
                StoreVmDatabase::new_with_unshared_state_view(store.clone(), parent_header.clone())
                    .expect("pinned vm_db");
            let vm = blockchain.new_evm(vm_db).expect("evm");
            let block_cache = CachingDatabase::new(vm.db.store.clone(), false);
            let commit_gen = store.trie_commit_generation();

            // 1. Empty block equivalence on `num_threads` pool (zero deadlock, empty diffs).
            {
                let (tx, rx) = channel();
                drop(tx);
                let queue_length = AtomicUsize::new(0);
                let mut max_q = 0;
                let warming_done = WarmingSignal::new(false);
                let (empty_res, _, empty_roots, _, _) = blockchain
                    .handle_merkleization_inner(
                        rx,
                        &parent_header,
                        None,
                        &queue_length,
                        &mut max_q,
                        false,
                        &warming_done,
                        true,
                        &block_cache,
                        commit_gen,
                        None,
                        Some(budgets),
                    )
                    .expect("empty block merkleization");
                assert_eq!(
                    empty_res.state_trie_hash, parent_header.state_root,
                    "empty block state root mismatch on {label}"
                );
                // Reassembling the unchanged root branch emits solely the existing root node
                // `(Nibbles::default(), root_rlp)` whose keccak equals `parent_header.state_root`,
                // matching `origin/main` bit-for-bit across 1t/6t/16t.
                assert_eq!(
                    empty_res.state_updates.len(),
                    1,
                    "empty block must emit only the unchanged root node on {label}"
                );
                assert_eq!(
                    empty_res.state_updates[0].0,
                    Nibbles::default(),
                    "empty block state diff must be at root path on {label}"
                );
                assert_eq!(
                    keccak(&empty_res.state_updates[0].1),
                    parent_header.state_root,
                    "empty block root node hash mismatch on {label}"
                );
                assert!(
                    empty_res.storage_updates.is_empty(),
                    "empty block must emit no storage diffs on {label}"
                );
                assert!(
                    empty_roots.is_empty(),
                    "empty block must report no storage roots on {label}"
                );
            }

            // 2. Heavy mixed multi-tx streaming equivalence + full storage root/diff check +
            //    deterministic `ExecWarming -> ExecPostWarm -> Drain` budget enforcement.
            {
                let (tx, rx) = channel();
                let queue_length = AtomicUsize::new(batches.len());
                let warming_done = Arc::new(WarmingSignal::new(false));
                let warming_sender = Arc::clone(&warming_done);
                let counters = Arc::new(SubtrieTestCounters::default());
                let counters_sender = Arc::clone(&counters);
                let send_batches = batches.clone();
                let sender = std::thread::spawn(move || {
                    for (idx, b) in send_batches.into_iter().enumerate() {
                        tx.send(b).expect("send batch");
                        if idx == 0 {
                            // Wait deterministically until at least one worker actually runs in
                            // `ExecWarming` before raising `warming_done`.
                            let deadline = Instant::now() + Duration::from_secs(2);
                            while counters_sender.warming_steps.load(Ordering::Acquire) == 0
                                && Instant::now() < deadline
                            {
                                std::thread::sleep(Duration::from_millis(1));
                            }
                            warming_sender.signal();
                        } else if idx == 1 {
                            // Wait deterministically until at least one worker runs in
                            // `ExecPostWarm` before finishing the stream and entering `Drain`.
                            let deadline = Instant::now() + Duration::from_secs(2);
                            while counters_sender.post_warm_steps.load(Ordering::Acquire) == 0
                                && Instant::now() < deadline
                            {
                                std::thread::sleep(Duration::from_millis(1));
                            }
                        }
                    }
                });
                let mut max_q = 0;
                let (streamed, _, storage_roots, _, _) = blockchain
                    .handle_merkleization_inner(
                        rx,
                        &parent_header,
                        None,
                        &queue_length,
                        &mut max_q,
                        false,
                        &warming_done,
                        true,
                        &block_cache,
                        commit_gen,
                        Some(&counters),
                        Some(budgets),
                    )
                    .expect("mixed block merkleization");
                sender.join().expect("sender");

                assert_eq!(
                    streamed.state_trie_hash, canonical.state_trie_hash,
                    "state root mismatch on {label}"
                );
                let streamed_state_nodes: BTreeMap<Nibbles, Vec<u8>> =
                    streamed.state_updates.iter().cloned().collect();
                assert_eq!(
                    streamed_state_nodes, canonical_state_nodes,
                    "state trie node diffs mismatch on {label}"
                );
                let streamed_roots: BTreeMap<H256, H256> = storage_roots.into_iter().collect();
                assert_eq!(
                    streamed_roots, expected_storage_roots,
                    "per-account storage roots mismatch on {label}"
                );
                let streamed_storage_nodes: BTreeMap<H256, BTreeMap<Nibbles, Vec<u8>>> = streamed
                    .storage_updates
                    .iter()
                    .filter(|(_, nodes)| !nodes.is_empty())
                    .map(|(h, nodes)| {
                        let non_tombstone: BTreeMap<Nibbles, Vec<u8>> = nodes
                            .iter()
                            .filter(|(_, val)| !val.is_empty())
                            .cloned()
                            .collect();
                        (*h, non_tombstone)
                    })
                    .collect();
                assert_eq!(
                    streamed_storage_nodes, canonical_storage_nodes,
                    "per-account storage trie node diffs mismatch on {label}"
                );
                assert!(
                    counters.warming_steps.load(Ordering::Acquire) > 0,
                    "expected ExecWarming phase to execute on {label}"
                );
                assert!(
                    counters.post_warm_steps.load(Ordering::Acquire) > 0,
                    "expected ExecPostWarm phase to execute on {label}"
                );
                assert!(
                    counters
                        .max_warming_concurrent_workers
                        .load(Ordering::Acquire)
                        <= budgets.exec_warming,
                    "warming concurrency exceeded budget on {label}"
                );
                assert!(
                    counters
                        .max_post_warm_concurrent_workers
                        .load(Ordering::Acquire)
                        <= budgets.exec_post_warm,
                    "post-warm concurrency exceeded budget on {label}"
                );
                assert!(
                    counters.max_concurrent_workers.load(Ordering::Acquire) <= budgets.drain,
                    "drain concurrency exceeded budget on {label}"
                );
            }
        }
    }

    /// Stress-tests error propagation, real worker panics with panicking payload destructors,
    /// coordinator wakeup while the update sender is held open and idle, and early abort across
    /// 1-, 6-, and 16-thread pools — guaranteeing zero deadlock or Rayon unwind leaks.
    #[tokio::test]
    async fn phase1b_scheduler_error_and_abort_zero_deadlock() {
        let store = Store::new("store.db", EngineType::InMemory).expect("store");
        let trie_ctx = store
            .open_trie_read_context(*EMPTY_TRIE_HASH)
            .expect("open trie_ctx");

        for num_threads in [1usize, 6, 16] {
            let pool = Blockchain::build_merkle_pool_with_threads(num_threads);
            let budgets = MerkleWorkerBudgets::for_host(num_threads, num_threads);

            // Case 1: Real worker panic whose payload `Drop` ALSO panics is contained cleanly
            // without unwinding into Rayon or hanging any sibling worker.
            let scheduler = MerkleScheduler::new(trie_ctx.clone(), budgets, false, false);
            pool.in_place_scope(|s| {
                for worker_idx in 0..budgets.drain {
                    let sched = &scheduler;
                    s.spawn(move |_| {
                        run_merkle_worker_loop(sched, worker_idx as u8, None);
                    });
                }
                scheduler.push_request_unnotified(0, WorkerRequest::TestPanicWithDroppingPayload);
                scheduler.notify_urgent_mask(1);
                scheduler.wait_until_done();
            });
            assert!(
                matches!(
                    scheduler.take_error(),
                    Some(StoreError::Custom(ref m)) if m.contains("panicked")
                ),
                "expected contained panic error on {num_threads}-thread pool"
            );

            // Case 2: Coordinator early abort wakes all parked workers with zero deadlock.
            let scheduler2 = MerkleScheduler::new(trie_ctx.clone(), budgets, false, false);
            pool.in_place_scope(|s| {
                for worker_idx in 0..budgets.drain {
                    let sched = &scheduler2;
                    s.spawn(move |_| {
                        run_merkle_worker_loop(sched, worker_idx as u8, None);
                    });
                }
                scheduler2.abort();
                scheduler2.wait_until_done();
            });
            assert!(scheduler2.is_shutdown());
        }

        // Case 3: Production `handle_merkleization_inner` wakes promptly and returns the EXACT
        // worker `StoreError` even while the update `tx` sender is held open and idle (no further
        // batches or EOF). We corrupt ONLY a contract's `STORAGE_TRIE_NODES` root so
        // `open_trie_read_context` succeeds, workers actually start and execute in `ExecWarming`,
        // and the worker's storage-trie read hits `RLPDecode` while `tx` remains open.
        {
            let genesis_path = Path::new(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../../fixtures/genesis/execution-api.json"
            ));
            let genesis = Genesis::try_from(genesis_path).expect("genesis");
            let mut corrupt_store =
                Store::new("corrupt.db", EngineType::InMemory).expect("corrupt store");
            corrupt_store
                .add_initial_state(genesis)
                .await
                .expect("add genesis");
            let genesis_header = corrupt_store
                .get_block_header(0)
                .expect("header lookup")
                .expect("genesis header");

            let target_addr = Address::from_low_u64_be(0x4242);
            let target_hashed = keccak(target_addr);
            let slot_a = H256::from_low_u64_be(1);
            let slot_b = H256::from_low_u64_be(2);
            let b1_updates = vec![AccountUpdate {
                address: target_addr,
                removed: false,
                info: Some(AccountInfo {
                    code_hash: *EMPTY_KECCAK_HASH,
                    balance: U256::from(100u64),
                    nonce: 1,
                }),
                code: None,
                added_storage: [(slot_a, U256::from(111u64))].into_iter().collect(),
                removed_storage: false,
            }];
            let mut t0 = corrupt_store
                .open_state_trie(genesis_header.state_root)
                .expect("open genesis trie");
            let b1_batch = corrupt_store
                .apply_account_updates_from_trie_batch(&mut t0, &b1_updates)
                .expect("b1 batch");
            let mut b1_header = genesis_header.clone();
            b1_header.parent_hash = genesis_header.hash();
            b1_header.number = 1;
            b1_header.state_root = b1_batch.state_trie_hash;
            corrupt_store
                .store_block_updates_with_parent_state_root(
                    UpdateBatch {
                        account_updates: b1_batch.state_updates,
                        storage_updates: b1_batch.storage_updates,
                        wiped_storages: b1_batch.wiped_storages,
                        blocks: vec![Block::new(b1_header.clone(), Default::default())],
                        receipts: vec![],
                        code_updates: b1_batch.code_updates,
                        commit_depth: Some(0),
                        wait_for_flush: true,
                    },
                    genesis_header.state_root,
                )
                .expect("persist b1");
            // Flush block 1 to disk so `STORAGE_TRIE_NODES` holds `target_addr`'s storage root
            // on disk, then corrupt ONLY that storage root row (leaving `ACCOUNT_TRIE_NODES` valid!).
            let mut flush_hdr = b1_header.clone();
            flush_hdr.parent_hash = b1_header.hash();
            flush_hdr.number = 2;
            corrupt_store
                .store_block_updates_with_parent_state_root(
                    UpdateBatch {
                        account_updates: vec![],
                        storage_updates: vec![],
                        wiped_storages: vec![],
                        blocks: vec![Block::new(flush_hdr, Default::default())],
                        receipts: vec![],
                        code_updates: vec![],
                        commit_depth: Some(0),
                        wait_for_flush: true,
                    },
                    b1_header.state_root,
                )
                .expect("flush b1");
            let storage_root_key =
                ethrex_storage::apply_prefix(Some(target_hashed), Nibbles::default()).into_vec();
            corrupt_store
                .write(
                    ethrex_storage::api::tables::STORAGE_TRIE_NODES,
                    storage_root_key,
                    vec![0xff, 0xff],
                )
                .expect("corrupt storage root");

            let pool = Blockchain::build_merkle_pool_with_threads(6);
            let blockchain = Blockchain::for_test_harness_with_pool(corrupt_store.clone(), pool);
            let vm_db = StoreVmDatabase::new_with_unshared_state_view(
                corrupt_store.clone(),
                b1_header.clone(),
            )
            .expect("vm_db");
            let vm = blockchain.new_evm(vm_db).expect("evm");
            let block_cache = CachingDatabase::new(vm.db.store.clone(), false);
            let commit_gen = corrupt_store.trie_commit_generation();

            let (tx, rx) = channel::<Vec<AccountUpdate>>();
            let _tx_held_open = tx.clone();
            tx.send(vec![AccountUpdate {
                address: target_addr,
                removed: false,
                info: None,
                code: None,
                added_storage: [(slot_b, U256::from(222u64))].into_iter().collect(),
                removed_storage: false,
            }])
            .expect("send triggering storage update");

            let counters = Arc::new(SubtrieTestCounters::default());
            let counters_worker = Arc::clone(&counters);
            let (done_tx, done_rx) = channel();
            let handle = std::thread::spawn(move || {
                let queue_length = AtomicUsize::new(1);
                let mut max_q = 0;
                let warming_done = WarmingSignal::new(false);
                let res = blockchain.handle_merkleization_inner(
                    rx,
                    &b1_header,
                    None,
                    &queue_length,
                    &mut max_q,
                    false,
                    &warming_done,
                    true,
                    &block_cache,
                    commit_gen,
                    Some(&counters_worker),
                    Some(MerkleWorkerBudgets::for_host(6, 6)),
                );
                let _ = done_tx.send(res.map(|_| ()));
            });
            let worker_res = done_rx
                .recv_timeout(Duration::from_secs(2))
                .expect(
                    "handle_merkleization_inner deadlocked waiting on idle open sender after worker failure",
                );
            assert!(
                counters.warming_steps.load(Ordering::Acquire) > 0,
                "expected at least one merkle worker step to execute before failing"
            );
            assert!(
                matches!(
                    worker_res,
                    Err(StoreError::Trie(ethrex_trie::TrieError::RLPDecode(_)))
                ),
                "expected exact worker storage-trie RLPDecode error while tx remained open, got {worker_res:?}"
            );
            drop(_tx_held_open);
            drop(tx);
            handle.join().expect("coordinator thread");
        }
    }

    /// Verifies that `FifoPrefixSet` maintains strict O(1) arbitrary removal with ZERO stale
    /// entries even when a live sub-threshold sentinel stays active across 50 distinct completed
    /// threshold-flushed prefixes, and preserves FIFO order for `dirty_local` / `ready_sharded` /
    /// `any_sharded` background flushes.
    #[test]
    fn phase1b_stale_flush_queue_pops_are_bounded() {
        let store = Store::new("store.db", EngineType::InMemory).expect("store");
        let trie_ctx = store
            .open_trie_read_context(*EMPTY_TRIE_HASH)
            .expect("trie_ctx");
        let budgets = MerkleWorkerBudgets::for_host(6, 6);
        let scheduler = MerkleScheduler::new(trie_ctx.clone(), budgets, false, false);
        let mut shard = ShardState::new(0, trie_ctx, false);

        // Keep ONE sub-threshold sharded buffer active as a sentinel during warming so
        // `any_sharded` never empties while 50 distinct prefixes threshold-flush and complete.
        let sentinel = H256::from_low_u64_be(0x9999);
        shard
            .push_sharded_slot(
                sentinel,
                *EMPTY_TRIE_HASH,
                H256::from_low_u64_be(1),
                U256::from(1u64),
                true,
                None,
            )
            .expect("push sentinel slot");
        assert_eq!(shard.any_sharded.len(), 1);
        assert_eq!(shard.ready_sharded.len(), 0);

        for acct_idx in 1u64..=50 {
            let prefix = H256::from_low_u64_be(0x5000 + acct_idx);
            for slot_idx in 0..STREAM_STORAGE_FLUSH_BATCH {
                shard
                    .push_sharded_slot(
                        prefix,
                        *EMPTY_TRIE_HASH,
                        H256::from_low_u64_be(acct_idx * 1000 + slot_idx as u64),
                        U256::from(slot_idx as u64 + 1),
                        true,
                        None,
                    )
                    .expect("push sharded slot");
            }
        }
        // `any_sharded` MUST contain ONLY the 1 live sentinel (ZERO stale entries from the 50
        // completed threshold-flushed accounts!), and `ready_sharded` MUST be empty!
        assert_eq!(
            shard.any_sharded.len(),
            1,
            "expected zero stale entries in any_sharded while sentinel stays active"
        );
        assert_eq!(
            shard.ready_sharded.len(),
            0,
            "expected zero stale entries in ready_sharded after threshold flushes"
        );

        // Verify O(1) wipe/promotion removal from the middle of `dirty_local` leaves zero stale
        // entries, compacts backing slab/index capacity once live occupancy falls, and preserves
        // FIFO order for surviving live entries.
        for i in 1u64..=300 {
            let p = H256::from_low_u64_be(i);
            shard.local_accounts.insert(
                p,
                LocalStorageAccount {
                    storage_root: *EMPTY_TRIE_HASH,
                    wiped: false,
                    all_slots: vec![(H256::from_low_u64_be(7), U256::from(i))],
                    prefetched_len: 0,
                    trie: None,
                },
            );
            shard.enqueue_dirty_local(p);
        }
        for i in 1u64..=299 {
            shard.remove_dirty_local(&H256::from_low_u64_be(i));
        }
        assert_eq!(shard.dirty_local.len(), 1);

        // Also verify `clear()` resets an oversized FIFO set cleanly via deferred/incremental drop.
        let mut oversized_fifo = FifoPrefixSet::default();
        let mut garbage = std::collections::LinkedList::new();
        let mut pending_drops = VecDeque::new();
        for i in 1u64..=300 {
            oversized_fifo.insert(H256::from_low_u64_be(0x7000 + i));
        }
        assert_eq!(oversized_fifo.len(), 300);
        oversized_fifo.clear(&mut garbage, &mut pending_drops);
        assert!(oversized_fifo.is_empty());
        assert_eq!(oversized_fifo.len(), 0);
        let _ = (garbage, pending_drops);

        // Verify `PendingWorkerDrop` drains large buffers, tries, and prefix sets incrementally in
        // strictly bounded chunks when both `DROP_SENDER` and `deferred_garbage` are saturated.
        let mut drop_buf = PendingWorkerDrop::Buffer(ShardedStorageBuffer {
            storage_root: *EMPTY_TRIE_HASH,
            final_slots: (0u64..210)
                .map(|i| {
                    (
                        H256::from_low_u64_be(i),
                        if i < 150 {
                            U256::from(i + 1)
                        } else {
                            U256::zero()
                        },
                    )
                })
                .collect(),
            unprefetched_keys: Vec::new(),
        });
        let mut buf_steps = 0usize;
        while !drop_buf.advance(STREAM_ROUTING_SLOT_QUANTUM) {
            buf_steps += 1;
            assert!(buf_steps < 10);
        }
        assert_eq!(
            buf_steps, 3,
            "210 entries at 64/step takes 4 calls (3 non-final)"
        );

        let mut big_trie = Trie::new_temp();
        for i in 0u64..90 {
            let k = keccak(H256::from_low_u64_be(i));
            big_trie
                .insert_untracked(k.as_bytes().to_vec(), U256::from(i + 1).encode_to_vec())
                .expect("insert");
        }
        let mut drop_trie = PendingWorkerDrop::from_trie(big_trie);
        let mut trie_steps = 0usize;
        while !drop_trie.advance(STREAM_ROUTING_SLOT_QUANTUM) {
            trie_steps += 1;
            assert!(trie_steps < 20);
        }
        assert!(
            trie_steps >= 1,
            "90-leaf trie should drain across >1 bounded step"
        );

        let counters = SubtrieTestCounters::default();
        // One ExecWarming step flushes the sole surviving local entry immediately in O(1)!
        shard
            .run_background_flush_step(&scheduler, SchedulerPhase::ExecWarming, Some(&counters))
            .expect("warming step");
        assert_eq!(counters.warming_local_flushes.load(Ordering::Acquire), 1);
        assert_eq!(shard.dirty_local.len(), 0);
        assert_eq!(
            shard.flush_readiness(SchedulerPhase::ExecWarming, false),
            (false, true),
            "only the sub-threshold sentinel should remain deferred during ExecWarming"
        );
        // One ExecPostWarm step flushes the sub-threshold sentinel immediately in O(1)!
        shard
            .run_background_flush_step(&scheduler, SchedulerPhase::ExecPostWarm, Some(&counters))
            .expect("post-warm step");
        assert_eq!(counters.sharded_idle_flushes.load(Ordering::Acquire), 1);
        assert_eq!(shard.any_sharded.len(), 0);
        assert_eq!(
            shard.flush_readiness(SchedulerPhase::ExecPostWarm, false),
            (false, false)
        );
    }

    /// Regression test: clearing slot A in tx1, forcing an `ExecWarming` flush (both local AND
    /// sharded), then writing a nonzero value to slot A in tx2 MUST NOT collapse the branch into
    /// untouched sibling B or emit extra unchanged bytes for B — state roots and storage node
    /// diffs must stay 100% bit-identical to canonical `Store::apply_account_updates_from_trie_batch`.
    #[tokio::test]
    async fn phase1b_warming_flush_clear_then_reinsert_bit_identical_diff() {
        let genesis_path = Path::new(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../fixtures/genesis/execution-api.json"
        ));
        let genesis = Genesis::try_from(genesis_path).expect("genesis");
        let mut store = Store::new("store.db", EngineType::InMemory).expect("store");
        store.add_initial_state(genesis).await.expect("add genesis");
        let genesis_header = store
            .get_block_header(0)
            .expect("header lookup")
            .expect("genesis header");

        // Find two slots A and B whose keccak hashes start with DIFFERENT first nibbles so a
        // 2-leaf storage trie forms a root branch with children at two distinct nibbles.
        let slot_a = H256::from_low_u64_be(1);
        let nib_a = keccak(slot_a).as_fixed_bytes()[0] >> 4;
        let slot_b = (2u64..1000)
            .map(H256::from_low_u64_be)
            .find(|s| (keccak(*s).as_fixed_bytes()[0] >> 4) != nib_a)
            .expect("distinct first nibble slot B");
        let hashed_b = keccak(slot_b);
        let leaf_b_nib = Nibbles::from_bytes(hashed_b.as_bytes());

        let addr_local = Address::from_low_u64_be(0x9101);
        let addr_sharded = Address::from_low_u64_be(0x9102);

        // Seed block 1 with `{slot_a: 111, slot_b: 222}` on `addr_local`, and `{slot_a, slot_b}`
        // plus two more slots on `addr_sharded`.
        let b1_updates = vec![
            AccountUpdate {
                address: addr_local,
                removed: false,
                info: Some(AccountInfo {
                    code_hash: *EMPTY_KECCAK_HASH,
                    balance: U256::from(100u64),
                    nonce: 1,
                }),
                code: None,
                added_storage: [(slot_a, U256::from(111u64)), (slot_b, U256::from(222u64))]
                    .into_iter()
                    .collect(),
                removed_storage: false,
            },
            AccountUpdate {
                address: addr_sharded,
                removed: false,
                info: Some(AccountInfo {
                    code_hash: *EMPTY_KECCAK_HASH,
                    balance: U256::from(100u64),
                    nonce: 1,
                }),
                code: None,
                added_storage: [(slot_a, U256::from(333u64)), (slot_b, U256::from(444u64))]
                    .into_iter()
                    .collect(),
                removed_storage: false,
            },
        ];
        let mut t0 = store
            .open_state_trie(genesis_header.state_root)
            .expect("open genesis trie");
        let b1_batch = store
            .apply_account_updates_from_trie_batch(&mut t0, &b1_updates)
            .expect("b1 batch");
        let mut b1_header = genesis_header.clone();
        b1_header.parent_hash = genesis_header.hash();
        b1_header.number = 1;
        b1_header.state_root = b1_batch.state_trie_hash;
        store
            .store_block_updates_with_parent_state_root(
                UpdateBatch {
                    account_updates: b1_batch.state_updates,
                    storage_updates: b1_batch.storage_updates,
                    wiped_storages: b1_batch.wiped_storages,
                    blocks: vec![Block::new(b1_header.clone(), Default::default())],
                    receipts: vec![],
                    code_updates: b1_batch.code_updates,
                    commit_depth: Some(0),
                    wait_for_flush: true,
                },
                genesis_header.state_root,
            )
            .expect("persist b1");

        // Block 2:
        // - tx1 clears `slot_a = 0` on `addr_local` AND promotes `addr_sharded` (36 slots
        //   including `slot_a = 0`, enough to trigger `ExecWarming` sharded flush too).
        // - Wait deterministically for `ExecWarming` flushes (`warming_local_flushes >= 1` AND
        //   `warming_sharded_flushes >= 1`) while `warming_done == false`!
        // - tx2 writes nonzero `slot_a = 999` on BOTH `addr_local` and `addr_sharded`.
        let mut sharded_tx1: SeededHashMap<H256, U256> = (100u64..180)
            .map(|k| (H256::from_low_u64_be(k), U256::from(k)))
            .collect();
        sharded_tx1.insert(slot_a, U256::zero());

        let tx1 = vec![
            AccountUpdate {
                address: addr_local,
                removed: false,
                info: None,
                code: None,
                added_storage: [(slot_a, U256::zero())].into_iter().collect(),
                removed_storage: false,
            },
            AccountUpdate {
                address: addr_sharded,
                removed: false,
                info: None,
                code: None,
                added_storage: sharded_tx1,
                removed_storage: false,
            },
        ];
        let tx2 = vec![
            AccountUpdate {
                address: addr_local,
                removed: false,
                info: None,
                code: None,
                added_storage: [(slot_a, U256::from(999u64))].into_iter().collect(),
                removed_storage: false,
            },
            AccountUpdate {
                address: addr_sharded,
                removed: false,
                info: None,
                code: None,
                added_storage: [(slot_a, U256::from(999u64))].into_iter().collect(),
                removed_storage: false,
            },
        ];

        // Canonical reference merges tx1 + tx2 (so `slot_a` ends up nonzero 999, never removed!).
        let mut merged_map: SeededHashMap<Address, AccountUpdate> = SeededHashMap::default();
        for batch in [&tx1, &tx2] {
            for u in batch.iter().cloned() {
                match merged_map.entry(u.address) {
                    Entry::Vacant(e) => {
                        e.insert(u);
                    }
                    Entry::Occupied(mut e) => {
                        e.get_mut().merge(u);
                    }
                }
            }
        }
        let merged_updates: Vec<AccountUpdate> = merged_map.into_values().collect();
        let mut canonical_trie = store
            .open_state_trie(b1_header.state_root)
            .expect("canonical trie");
        let canonical = store
            .apply_account_updates_from_trie_batch(&mut canonical_trie, &merged_updates)
            .expect("canonical batch");
        let canonical_storage: BTreeMap<H256, BTreeMap<Nibbles, Vec<u8>>> = canonical
            .storage_updates
            .iter()
            .filter(|(_, n)| !n.is_empty())
            .map(|(h, n)| (*h, n.iter().cloned().collect()))
            .collect();

        // Streamed execution with forced `ExecWarming` flush between tx1 and tx2:
        let pool = Blockchain::build_merkle_pool_with_threads(6);
        let blockchain = Blockchain::for_test_harness_with_pool(store.clone(), pool);
        let vm = blockchain
            .new_evm(
                StoreVmDatabase::new_with_unshared_state_view(store.clone(), b1_header.clone())
                    .expect("vm"),
            )
            .expect("evm");
        let cache = CachingDatabase::new(vm.db.store.clone(), false);

        let (tx, rx) = channel();
        let queue_length = AtomicUsize::new(2);
        let counters = Arc::new(SubtrieTestCounters::default());
        let counters_sender = Arc::clone(&counters);
        let warming = Arc::new(WarmingSignal::new(false));
        let sender = std::thread::spawn(move || {
            tx.send(tx1).expect("send tx1");
            // Wait deterministically until BOTH local AND sharded `ExecWarming` flushes run!
            let deadline = Instant::now() + Duration::from_secs(2);
            while (counters_sender
                .warming_local_flushes
                .load(Ordering::Acquire)
                < 1
                || counters_sender
                    .warming_sharded_flushes
                    .load(Ordering::Acquire)
                    < 1)
                && Instant::now() < deadline
            {
                std::thread::sleep(Duration::from_millis(1));
            }
            tx.send(tx2).expect("send tx2");
        });
        let mut max_q = 0;
        let (streamed, _, _, _, _) = blockchain
            .handle_merkleization_inner(
                rx,
                &b1_header,
                None,
                &queue_length,
                &mut max_q,
                false,
                &warming,
                true,
                &cache,
                store.trie_commit_generation(),
                Some(&counters),
                Some(MerkleWorkerBudgets::for_host(6, 6)),
            )
            .expect("streamed merkleization");
        sender.join().expect("sender");

        assert!(
            counters.warming_local_flushes.load(Ordering::Acquire) >= 1,
            "expected ExecWarming local flush to run between tx1 and tx2"
        );
        assert!(
            counters.warming_sharded_flushes.load(Ordering::Acquire) >= 1,
            "expected ExecWarming sharded flush to run between tx1 and tx2"
        );
        assert_eq!(streamed.state_trie_hash, canonical.state_trie_hash);
        let streamed_storage: BTreeMap<H256, BTreeMap<Nibbles, Vec<u8>>> = streamed
            .storage_updates
            .iter()
            .filter(|(_, n)| !n.is_empty())
            .map(|(h, n)| (*h, n.iter().cloned().collect()))
            .collect();
        // Sibling B's untouched leaf MUST NOT be re-emitted!
        let local_nodes = streamed_storage
            .get(&keccak(addr_local))
            .expect("local storage nodes");
        assert!(
            !local_nodes.contains_key(&leaf_b_nib),
            "unchanged sibling B leaf must not be emitted after ExecWarming flush"
        );
        assert_eq!(
            streamed_storage, canonical_storage,
            "storage trie node diffs diverged from canonical after clear-then-reinsert across ExecWarming flush"
        );

        // Case B (insert-before-remove invariant): Start with persisted `{slot_a, slot_b}` in
        // distinct root branches, pick a third slot `slot_c` in a 3rd root branch with
        // `keccak(slot_a) < keccak(slot_c)`. Insert `slot_c`, force an `ExecWarming` flush, then
        // clear `slot_a = 0`. Applying inserts before removes guarantees the root branch NEVER
        // collapses into untouched sibling B, so sibling B's leaf nibble MUST NOT be emitted!
        let nib_b = hashed_b.as_fixed_bytes()[0] >> 4;
        let hashed_a = keccak(slot_a);
        let slot_c = (2u64..10000)
            .map(H256::from_low_u64_be)
            .find(|s| {
                let h = keccak(*s);
                let n = h.as_fixed_bytes()[0] >> 4;
                n != nib_a && n != nib_b && hashed_a < h
            })
            .expect("distinct 3rd branch slot C with hash(A) < hash(C)");

        let (tx_b, rx_b) = channel();
        let q_b = AtomicUsize::new(2);
        let counters_b = Arc::new(SubtrieTestCounters::default());
        let counters_b_sender = Arc::clone(&counters_b);
        let warming_b = Arc::new(WarmingSignal::new(false));
        let sender_b = std::thread::spawn(move || {
            tx_b.send(vec![AccountUpdate {
                address: addr_local,
                removed: false,
                info: None,
                code: None,
                added_storage: [(slot_c, U256::from(777u64))].into_iter().collect(),
                removed_storage: false,
            }])
            .expect("send insert C");
            let deadline = Instant::now() + Duration::from_secs(2);
            while counters_b_sender
                .warming_local_flushes
                .load(Ordering::Acquire)
                < 1
                && Instant::now() < deadline
            {
                std::thread::sleep(Duration::from_millis(1));
            }
            tx_b.send(vec![AccountUpdate {
                address: addr_local,
                removed: false,
                info: None,
                code: None,
                added_storage: [(slot_a, U256::zero())].into_iter().collect(),
                removed_storage: false,
            }])
            .expect("send clear A");
        });
        let mut max_q_b = 0;
        let (streamed_b, _, _, _, _) = blockchain
            .handle_merkleization_inner(
                rx_b,
                &b1_header,
                None,
                &q_b,
                &mut max_q_b,
                false,
                &warming_b,
                true,
                &cache,
                store.trie_commit_generation(),
                Some(&counters_b),
                Some(MerkleWorkerBudgets::for_host(6, 6)),
            )
            .expect("streamed Case B");
        sender_b.join().expect("sender_b");

        let local_nodes_b: BTreeMap<Nibbles, Vec<u8>> = streamed_b
            .storage_updates
            .iter()
            .find(|(h, _)| *h == keccak(addr_local))
            .expect("local storage updates Case B")
            .1
            .iter()
            .cloned()
            .collect();
        let mut canonical_trie_b = store
            .open_state_trie(b1_header.state_root)
            .expect("canonical trie Case B");
        let canonical_b = store
            .apply_account_updates_from_trie_batch(
                &mut canonical_trie_b,
                &[AccountUpdate {
                    address: addr_local,
                    removed: false,
                    info: None,
                    code: None,
                    added_storage: [(slot_c, U256::from(777u64)), (slot_a, U256::zero())]
                        .into_iter()
                        .collect(),
                    removed_storage: false,
                }],
            )
            .expect("canonical batch Case B");
        let canonical_nodes_b: BTreeMap<Nibbles, Vec<u8>> = canonical_b
            .storage_updates
            .iter()
            .find(|(h, _)| *h == keccak(addr_local))
            .expect("canonical storage updates Case B")
            .1
            .iter()
            .cloned()
            .collect();
        assert_eq!(streamed_b.state_trie_hash, canonical_b.state_trie_hash);
        for (k, v) in &canonical_nodes_b {
            assert_eq!(
                local_nodes_b.get(k),
                Some(v),
                "Case B storage node {k:?} must match canonical RLP bytes bit-for-bit"
            );
        }

        // Case B2: Clearing the sole existing slot `A` alongside clearing an absent slot `B`
        // (`{A: 1}` -> `{A: 0, B: 0}`) must emit deterministic, bit-identical tombstones in both
        // canonical `apply_account_updates_from_trie_batch` and streaming regardless of map order.
        let addr_empty_two = Address::from_low_u64_be(0x9103);
        let slot_absent = H256::from_low_u64_be(9999);
        let mut t_b2_seed = store
            .open_state_trie(b1_header.state_root)
            .expect("seed b2 trie");
        let b2_seed_batch = store
            .apply_account_updates_from_trie_batch(
                &mut t_b2_seed,
                &[AccountUpdate {
                    address: addr_empty_two,
                    removed: false,
                    info: Some(AccountInfo {
                        code_hash: *EMPTY_KECCAK_HASH,
                        balance: U256::from(10u64),
                        nonce: 1,
                    }),
                    code: None,
                    added_storage: [(slot_a, U256::from(1u64))].into_iter().collect(),
                    removed_storage: false,
                }],
            )
            .expect("seed b2");
        let mut b2_seed_hdr = b1_header.clone();
        b2_seed_hdr.parent_hash = b1_header.hash();
        b2_seed_hdr.number = 2;
        b2_seed_hdr.state_root = b2_seed_batch.state_trie_hash;
        store
            .store_block_updates_with_parent_state_root(
                UpdateBatch {
                    account_updates: b2_seed_batch.state_updates,
                    storage_updates: b2_seed_batch.storage_updates,
                    wiped_storages: b2_seed_batch.wiped_storages,
                    blocks: vec![Block::new(b2_seed_hdr.clone(), Default::default())],
                    receipts: vec![],
                    code_updates: b2_seed_batch.code_updates,
                    commit_depth: Some(0),
                    wait_for_flush: true,
                },
                b1_header.state_root,
            )
            .expect("persist b2_seed");
        let clear_two_update = vec![AccountUpdate {
            address: addr_empty_two,
            removed: false,
            info: None,
            code: None,
            added_storage: [(slot_a, U256::zero()), (slot_absent, U256::zero())]
                .into_iter()
                .collect(),
            removed_storage: false,
        }];
        let mut canonical_trie_b2 = store
            .open_state_trie(b2_seed_hdr.state_root)
            .expect("canonical b2");
        let canonical_b2 = store
            .apply_account_updates_from_trie_batch(&mut canonical_trie_b2, &clear_two_update)
            .expect("canonical b2 batch");
        let vm_b2 = blockchain
            .new_evm(
                StoreVmDatabase::new_with_unshared_state_view(store.clone(), b2_seed_hdr.clone())
                    .expect("vm_b2"),
            )
            .expect("evm_b2");
        let cache_b2 = CachingDatabase::new(vm_b2.db.store.clone(), false);
        let (tx_b2, rx_b2) = channel();
        tx_b2.send(clear_two_update).expect("send b2");
        drop(tx_b2);
        let q_b2 = AtomicUsize::new(1);
        let mut max_q_b2 = 0;
        let warming_b2 = WarmingSignal::new(true);
        let (streamed_b2, _, _, _, _) = blockchain
            .handle_merkleization_inner(
                rx_b2,
                &b2_seed_hdr,
                None,
                &q_b2,
                &mut max_q_b2,
                false,
                &warming_b2,
                true,
                &cache_b2,
                store.trie_commit_generation(),
                None,
                Some(MerkleWorkerBudgets::for_host(6, 6)),
            )
            .expect("streamed b2");
        let canonical_b2_nodes: BTreeMap<Nibbles, Vec<u8>> = canonical_b2
            .storage_updates
            .iter()
            .find(|(h, _)| *h == keccak(addr_empty_two))
            .expect("canonical b2 nodes")
            .1
            .iter()
            .cloned()
            .collect();
        let mut streamed_b2_nodes: BTreeMap<Nibbles, Vec<u8>> = streamed_b2
            .storage_updates
            .iter()
            .find(|(h, _)| *h == keccak(addr_empty_two))
            .expect("streamed b2 nodes")
            .1
            .iter()
            .cloned()
            .collect();
        assert_eq!(streamed_b2.state_trie_hash, canonical_b2.state_trie_hash);
        // Streaming explicitly writes `(Nibbles::default(), [RLP_NULL])` on empty storage roots
        // plus unconditional flat-KV tombstones for every zero write (matching `origin/main`).
        assert_eq!(
            streamed_b2_nodes.remove(&Nibbles::default()),
            Some(vec![RLP_NULL])
        );
        assert_eq!(
            streamed_b2_nodes.len(),
            2,
            "expected both slot_a and slot_absent tombstones"
        );
        assert!(
            canonical_b2_nodes
                .keys()
                .all(|k| streamed_b2_nodes.contains_key(k)),
            "streaming tombstones must be a superset of canonical tombstones"
        );
        // Witness-backed persistence (`apply_account_updates_from_trie_with_witness`) must also
        // produce the exact same state root!
        let witness_state_trie = store
            .open_state_trie(b2_seed_hdr.state_root)
            .expect("witness state trie");
        let (_, witness_trie_logged) = TrieLogger::open_trie(witness_state_trie);
        let (_, witness_b2) = store
            .apply_account_updates_from_trie_with_witness(
                witness_trie_logged,
                &[AccountUpdate {
                    address: addr_empty_two,
                    removed: false,
                    info: None,
                    code: None,
                    added_storage: [(slot_a, U256::zero()), (slot_absent, U256::zero())]
                        .into_iter()
                        .collect(),
                    removed_storage: false,
                }],
                HashMap::new(),
            )
            .expect("witness b2");
        assert_eq!(witness_b2.state_trie_hash, canonical_b2.state_trie_hash);
        let _ = witness_b2;

        // Case C (sharded arrival-order independence):
        // Parent storage trie has `{slot_a, slot_b}` in distinct nibble shards (`nib_a`, `nib_b`).
        // Shard `nib_a` clears `slot_a = 0` (collapsing its local copy of the root into `Leaf(B)`),
        // while shard `nib_c` inserts `slot_c = 777`. Feed `StorageShard(nib_a)` BEFORE
        // `StorageShard(nib_c)` AND `StorageShard(nib_c)` BEFORE `StorageShard(nib_a)` into
        // `ShardState`, and assert BOTH arrival orders produce 100% identical `storage_nodes` with
        // untouched sibling B NEVER re-emitted!
        let hashed_c = keccak(slot_c);
        let nib_c = hashed_c.as_fixed_bytes()[0] >> 4;
        let trie_ctx_b1 = store
            .open_trie_read_context(b1_header.state_root)
            .expect("trie_ctx b1");
        let parent_acct = AccountState::decode(
            &trie_ctx_b1
                .open_state_trie()
                .expect("state trie")
                .get(keccak(addr_local).as_bytes())
                .expect("get acct")
                .expect("acct exists"),
        )
        .expect("decode acct");
        let prefix_local = keccak(addr_local);
        let owner_shard = prefix_local.as_fixed_bytes()[0] >> 4;

        let build_shard_msg = |shard_idx: u8, key: H256, val: U256| {
            let mut trie = trie_ctx_b1
                .open_storage_trie(prefix_local, parent_acct.storage_root)
                .expect("open storage");
            if val.is_zero() {
                trie.record_pending_removal(key.as_bytes());
                trie.remove(key.as_bytes()).expect("remove");
            } else {
                trie.insert(key.as_bytes().to_vec(), val.encode_to_vec())
                    .expect("insert");
            }
            let (subroot, nodes) = collect_trie(shard_idx, trie).expect("collect shard");
            (subroot, nodes)
        };
        let (sub_a, nodes_a) = build_shard_msg(nib_a, hashed_a, U256::zero());
        let (sub_c, nodes_c) = build_shard_msg(nib_c, hashed_c, U256::from(777u64));

        let mut results_by_order: Vec<(H256, BTreeMap<Nibbles, Vec<u8>>)> = Vec::new();
        for a_first in [true, false] {
            let sched = MerkleScheduler::new(
                trie_ctx_b1.clone(),
                MerkleWorkerBudgets::for_host(6, 6),
                false,
                true,
            );
            let mut shard = ShardState::new(owner_shard, trie_ctx_b1.clone(), true);
            shard.accounts.insert(prefix_local, parent_acct);
            shard
                .expected_shards
                .insert(prefix_local, (1u16 << nib_a) | (1u16 << nib_c));
            shard.pending_storage_accounts = 1;

            let msg_a = WorkerRequest::StorageShard {
                prefix: prefix_local,
                index: nib_a,
                subroot: sub_a.clone(),
                node_chunks: std::collections::LinkedList::from([nodes_a.clone()]),
            };
            let msg_c = WorkerRequest::StorageShard {
                prefix: prefix_local,
                index: nib_c,
                subroot: sub_c.clone(),
                node_chunks: std::collections::LinkedList::from([nodes_c.clone()]),
            };
            let order = if a_first {
                [msg_a, msg_c]
            } else {
                [msg_c, msg_a]
            };
            for msg in order {
                shard
                    .handle_message(msg, &sched, SchedulerPhase::ExecPostWarm, None)
                    .expect("handle StorageShard");
            }
            let root = std::mem::take(&mut shard.storage_roots)
                .into_iter_flat()
                .find(|(h, _)| *h == prefix_local)
                .expect("storage root")
                .1;
            let nodes_map: BTreeMap<Nibbles, Vec<u8>> = std::mem::take(&mut shard.storage_nodes)
                .into_iter_flat()
                .find(|(h, _)| *h == prefix_local)
                .expect("storage nodes")
                .1
                .into_vec()
                .into_iter()
                .collect();
            assert!(
                !nodes_map.contains_key(&leaf_b_nib),
                "sharded reassembly (a_first={a_first}) must NOT re-emit untouched sibling B"
            );
            results_by_order.push((root, nodes_map));
        }
        assert_eq!(
            results_by_order[0], results_by_order[1],
            "sharded reassembly storage_root and storage_updates must be identical regardless of StorageShard arrival order"
        );

        // Case D (`compute_sharded_storage_root` duplicate-key last-write-wins):
        // Duplicate keys `(k, 0)` followed by `(k, 42)` and `(k2, 777)` followed by `(k2, 0)`
        // must resolve last-write-wins identically to sequential apply across both parallel
        // (>=2 occupied buckets) and serial fallback (<=1 occupied bucket).
        let mut dup_key_1 = [0u8; 32];
        dup_key_1[0] = 0x20;
        dup_key_1[31] = 1;
        let k_resurrect = H256(dup_key_1);
        let mut dup_key_2 = [0u8; 32];
        dup_key_2[0] = 0x70;
        dup_key_2[31] = 2;
        let k_kill = H256(dup_key_2);
        let dup_delta = vec![
            (k_resurrect, U256::zero()),
            (k_resurrect, U256::from(42u64)),
            (k_kill, U256::from(777u64)),
            (k_kill, U256::zero()),
        ];
        let mut seq_ref_trie = store
            .open_storage_trie(prefix_local, b1_header.state_root, parent_acct.storage_root)
            .expect("open seq ref trie");
        for &(k, v) in &dup_delta {
            if v.is_zero() {
                seq_ref_trie.remove(k.as_bytes()).expect("seq remove");
            } else {
                seq_ref_trie
                    .insert(k.as_bytes().to_vec(), v.encode_to_vec())
                    .expect("seq insert");
            }
        }
        let (seq_dup_root, mut seq_dup_nodes) =
            seq_ref_trie.collect_changes_since_last_hash(&NativeCrypto);
        let (sharded_dup_root, mut sharded_dup_nodes) = compute_sharded_storage_root(
            &store,
            b1_header.state_root,
            prefix_local,
            parent_acct.storage_root,
            &dup_delta,
        )
        .expect("sharded dup");
        seq_dup_nodes.sort_by(|a, b| a.0.cmp(&b.0));
        sharded_dup_nodes.sort_by(|a, b| a.0.cmp(&b.0));
        assert_eq!(sharded_dup_root, seq_dup_root);
        assert_eq!(sharded_dup_nodes, seq_dup_nodes);
    }

    /// Verifies that a single large `ProcessAccount` (`> STREAM_ROUTING_SLOT_QUANTUM` slots)
    /// yields across bounded slot-routing chunks without monopolizing SIGMA's warming worker,
    /// while preserving exact per-shard FIFO ordering with a subsequent wipe + rewrite on the
    /// same account.
    #[tokio::test]
    async fn phase1b_large_account_slot_routing_yields_and_preserves_fifo() {
        let store = Store::new("store.db", EngineType::InMemory).expect("store");
        let trie_ctx = store
            .open_trie_read_context(*EMPTY_TRIE_HASH)
            .expect("trie_ctx");
        let budgets = MerkleWorkerBudgets::for_host(6, 6);
        let scheduler = MerkleScheduler::new(trie_ctx.clone(), budgets, false, false);

        let addr = Address::from_low_u64_be(0x9201);
        let prefix = keccak(addr);
        let shard_idx = prefix.as_fixed_bytes()[0] >> 4;
        let big_slots: SeededHashMap<H256, U256> = (1u64..=200)
            .map(|k| (H256::from_low_u64_be(k), U256::from(k * 10)))
            .collect();
        let after_wipe_slots: SeededHashMap<H256, U256> = (1u64..=5)
            .map(|k| (H256::from_low_u64_be(k + 500), U256::from(k * 100)))
            .collect();

        // Push the 200-slot update followed immediately by a wipe + 5-slot rewrite on the SAME
        // account, then run ONE `step` on that shard: it MUST yield after 64 slots with
        // `pending_slot_routing.is_some()` and keep the wipe message queued behind it in FIFO order!
        scheduler.push_request_unnotified(
            shard_idx,
            WorkerRequest::ProcessAccount {
                prefix,
                parent_state: Some(AccountState::default()),
                info: Some(AccountInfo {
                    code_hash: *EMPTY_KECCAK_HASH,
                    balance: U256::from(10u64),
                    nonce: 1,
                }),
                storage: ProcessAccountStorage::Owned(big_slots.clone()),
                removed: false,
                removed_storage: false,
                has_code: false,
            },
        );
        scheduler.push_request_unnotified(
            shard_idx,
            WorkerRequest::ProcessAccount {
                prefix,
                parent_state: None,
                info: None,
                storage: ProcessAccountStorage::Owned(after_wipe_slots.clone()),
                removed: false,
                removed_storage: true,
                has_code: false,
            },
        );
        let mut shard = ShardState::new(shard_idx, trie_ctx.clone(), false);
        let outcome = shard
            .step(&scheduler, SchedulerPhase::ExecWarming, None)
            .expect("first bounded step");
        assert!(
            outcome.still_urgent,
            "expected large ProcessAccount to stay urgent across chunks"
        );
        let pending = shard
            .pending_slot_routing
            .as_ref()
            .expect("expected pending_slot_routing continuation after first 64-slot quantum");
        assert_eq!(
            pending.source.remaining(),
            200 - STREAM_ROUTING_SLOT_QUANTUM
        );
        assert_eq!(
            shard.inbox_carryover.len(),
            1,
            "subsequent wipe update must remain behind pending_slot_routing in FIFO carryover"
        );

        // Case B: Peek-before-pop slot budget check — a 63-slot update followed by a 64-slot
        // update MUST stop at 63 slots on the first claim (NEVER 63 + 64 = 127 slots!).
        let scheduler_b = MerkleScheduler::new(trie_ctx.clone(), budgets, false, false);
        let addr_b1 = Address::from_low_u64_be(0x9202);
        let addr_b2 = Address::from_low_u64_be(0x9203);
        let p_b1 = keccak(addr_b1);
        let p_b2 = keccak(addr_b2);
        let slots_63: SeededHashMap<H256, U256> = (1u64..=63)
            .map(|k| (H256::from_low_u64_be(k), U256::from(k)))
            .collect();
        let slots_64: SeededHashMap<H256, U256> = (101u64..=164)
            .map(|k| (H256::from_low_u64_be(k), U256::from(k)))
            .collect();
        scheduler_b.push_request_unnotified(
            0,
            WorkerRequest::ProcessAccount {
                prefix: p_b1,
                parent_state: Some(AccountState::default()),
                info: None,
                storage: ProcessAccountStorage::Owned(slots_63),
                removed: false,
                removed_storage: false,
                has_code: false,
            },
        );
        scheduler_b.push_request_unnotified(
            0,
            WorkerRequest::ProcessAccount {
                prefix: p_b2,
                parent_state: Some(AccountState::default()),
                info: None,
                storage: ProcessAccountStorage::Owned(slots_64),
                removed: false,
                removed_storage: false,
                has_code: false,
            },
        );
        let mut shard_b = ShardState::new(0, trie_ctx.clone(), false);
        let outcome_b = shard_b
            .step(&scheduler_b, SchedulerPhase::ExecWarming, None)
            .expect("63+64 step");
        assert!(outcome_b.still_urgent);
        assert_eq!(
            shard_b.inbox_carryover.len(),
            1,
            "64-slot update must stay deferred behind 63-slot update so claim never routes 127 slots"
        );

        // Case C: Per-claim inline threshold prefetch cap — 8 buffers each 1 key below
        // `STREAM_STORAGE_FLUSH_BATCH` receiving their 64th key in one inbox burst MUST trigger
        // AT MOST ONE inline threshold prefetch per claim while `!all_routing_finished`!
        let scheduler_c = MerkleScheduler::new(trie_ctx.clone(), budgets, false, false);
        let mut shard_c = ShardState::new(0, trie_ctx, false);
        for i in 1u64..=8 {
            let p = H256::from_low_u64_be(0x7000 + i);
            for k in 0..(STREAM_STORAGE_FLUSH_BATCH - 1) {
                let prefetched = shard_c
                    .push_sharded_slot(
                        p,
                        *EMPTY_TRIE_HASH,
                        H256::from_low_u64_be(i * 1000 + k as u64),
                        U256::from(1u64),
                        true,
                        None,
                    )
                    .expect("seed 63 keys");
                assert!(!prefetched);
            }
            scheduler_c.push_request_unnotified(
                0,
                WorkerRequest::MerklizeStorage {
                    prefix: p,
                    key: H256::from_low_u64_be(i * 1000 + 999),
                    value: U256::from(2u64),
                    storage_root: *EMPTY_TRIE_HASH,
                },
            );
        }
        let counters_c = SubtrieTestCounters::default();
        let outcome_c = shard_c
            .step(&scheduler_c, SchedulerPhase::ExecWarming, Some(&counters_c))
            .expect("prefetch cap step");
        assert!(outcome_c.still_urgent);
        assert_eq!(
            counters_c.sharded_threshold_flushes.load(Ordering::Acquire),
            1,
            "one claim while !all_routing_finished must execute at most 1 inline threshold prefetch"
        );
        assert_eq!(
            shard_c.inbox_carryover.len(),
            7,
            "remaining 7 MerklizeStorage messages must yield to subsequent claims"
        );

        // Case D: Promotion replay budget accounting — 4 local accounts each holding 31 slots
        // receiving 1 new slot each (4 promotions * 32 = 128 routed slots) MUST cap claim 1 at
        // `<= STREAM_ROUTING_SLOT_QUANTUM` (64 slots = 2 promotions) and defer the remaining 2!
        let trie_ctx_d = store
            .open_trie_read_context(*EMPTY_TRIE_HASH)
            .expect("trie_ctx_d");
        let scheduler_d = MerkleScheduler::new(trie_ctx_d.clone(), budgets, false, false);
        let mut shard_d = ShardState::new(0, trie_ctx_d, false);
        for i in 1u64..=4 {
            let p = H256::from_low_u64_be(0x8800 + i);
            shard_d.accounts.insert(p, AccountState::default());
            shard_d.local_accounts.insert(
                p,
                LocalStorageAccount {
                    storage_root: *EMPTY_TRIE_HASH,
                    wiped: false,
                    all_slots: (1u64..=31)
                        .map(|k| (H256::from_low_u64_be(i * 100 + k), U256::from(k)))
                        .collect(),
                    prefetched_len: 0,
                    trie: None,
                },
            );
            scheduler_d.push_request_unnotified(
                0,
                WorkerRequest::ProcessAccount {
                    prefix: p,
                    parent_state: None,
                    info: None,
                    storage: ProcessAccountStorage::Owned(
                        [(H256::from_low_u64_be(i * 100 + 99), U256::from(99u64))]
                            .into_iter()
                            .collect(),
                    ),
                    removed: false,
                    removed_storage: false,
                    has_code: false,
                },
            );
        }
        let outcome_d = shard_d
            .step(&scheduler_d, SchedulerPhase::ExecWarming, None)
            .expect("promotion budget step");
        assert!(outcome_d.still_urgent);
        assert_eq!(
            shard_d.inbox_carryover.len(),
            2,
            "promotion replay slots must be charged against the 64-slot claim budget (2 promotions = 64 slots, 2 deferred)"
        );

        // Case E: Post-`all_routing_finished` bounded receiver drain — even after all 16 shards
        // finish routing (`unrouted_shards == 0`), a receiver with 80 queued `MerklizeStorage`
        // messages MUST still yield after `STREAM_INBOX_MSG_QUANTUM` (32) messages instead of
        // draining all 80 and finalizing all buffered tries in a single claim!
        let trie_ctx_e = store
            .open_trie_read_context(*EMPTY_TRIE_HASH)
            .expect("trie_ctx_e");
        let scheduler_e = MerkleScheduler::new(trie_ctx_e.clone(), budgets, false, true);
        for _ in 0..16 {
            scheduler_e.finish_shard_routing();
        }
        assert!(scheduler_e.all_routing_finished());
        for k in 0u64..80 {
            scheduler_e.push_request_unnotified(
                0,
                WorkerRequest::MerklizeStorage {
                    prefix: H256::from_low_u64_be(0x9900 + (k % 4)),
                    key: H256::from_low_u64_be(k + 1),
                    value: U256::from(k + 1),
                    storage_root: *EMPTY_TRIE_HASH,
                },
            );
        }
        let mut shard_e = ShardState::new(0, trie_ctx_e, false);
        shard_e.own_routing_finished = true;
        let outcome_e = shard_e
            .step(&scheduler_e, SchedulerPhase::Drain, None)
            .expect("post-routing bounded drain step");
        assert!(outcome_e.still_urgent);
        assert!(
            !shard_e.sharded_collection_started,
            "sharded collection must not start while receiver inbox still has queued MerklizeStorage messages"
        );
        assert!(
            !scheduler_e.inbox_is_empty(0),
            "receiver drain after all_routing_finished must remain bounded by STREAM_INBOX_MSG_QUANTUM"
        );

        // Case F: Single hot account buffer finalization during drain is bounded to one prefetch
        // chunk or `STREAM_DRAIN_SLOT_QUANTUM` (256) slot applications per claim. Nonzero->zero flips
        // leave a strictly dense ordered `final_slots` BTreeMap with zero sparse hash-table gaps!
        let trie_ctx_f = store
            .open_trie_read_context(*EMPTY_TRIE_HASH)
            .expect("trie_ctx_f");
        let scheduler_f = MerkleScheduler::new(trie_ctx_f.clone(), budgets, false, true);
        for _ in 0..16 {
            scheduler_f.finish_shard_routing();
        }
        let mut shard_f = ShardState::new(0, trie_ctx_f, false);
        shard_f.own_routing_finished = true;
        let hot_prefix = H256::from_low_u64_be(0xCAFE);
        let mut hot_slots = std::collections::BTreeMap::new();
        // Insert 768 keys into `final_slots`, then flip 400 of them to zero, leaving 368 live
        // inserts + 400 zero removals in ascending hashed-key order!
        for k in 1u64..=768 {
            hot_slots.insert(H256::from_low_u64_be(k), U256::from(k));
        }
        for k in 369u64..=768 {
            hot_slots.insert(H256::from_low_u64_be(k), U256::zero());
        }
        let unprefetched_keys: Vec<_> = hot_slots.keys().copied().collect();
        let slot_count = hot_slots.len();
        shard_f.storage_buffer.insert(
            hot_prefix,
            ShardedStorageBuffer {
                storage_root: *EMPTY_TRIE_HASH,
                final_slots: hot_slots,
                unprefetched_keys,
            },
        );
        for remaining in (0..slot_count).step_by(STREAM_STORAGE_FLUSH_BATCH).rev() {
            let outcome = shard_f
                .step(&scheduler_f, SchedulerPhase::Drain, None)
                .expect("bounded drain prefetch");
            assert!(outcome.still_urgent);
            let pending = shard_f
                .pending_sharded_finalize
                .as_ref()
                .expect("prefetch claim must leave writes pending");
            assert_eq!(pending.unprefetched_keys.len(), remaining);
            assert_eq!(pending.slots.len(), slot_count);
        }
        let outcome_f = shard_f
            .step(&scheduler_f, SchedulerPhase::Drain, None)
            .expect("hot account drain step 1");
        assert!(outcome_f.still_urgent);
        assert!(
            !shard_f.sharded_collection_started,
            "single 768-slot hot account must yield after 256 slots during drain finalization"
        );
        let fin_ref = shard_f
            .pending_sharded_finalize
            .as_ref()
            .expect("expected pending_sharded_finalize cursor after first 256-slot drain chunk");
        assert_eq!(fin_ref.slots.len(), 512);
        // 2 more bounded steps (256 * 3 = 768) complete buffer finalization cleanly AND yield
        // BEFORE entering trie commit so commit never piles onto the final mutation claim!
        for _ in 0..2 {
            let _ = shard_f
                .step(&scheduler_f, SchedulerPhase::Drain, None)
                .expect("subsequent drain step");
        }
        assert!(shard_f.pending_sharded_finalize.is_none());
        assert!(shard_f.sharded_collection_started);
        assert!(
            shard_f.has_storage_to_collect(),
            "final mutation claim must yield before committing the hot storage trie"
        );
        assert!(
            scheduler_f.inbox_is_empty(0),
            "hot storage trie must not be committed on the final mutation claim"
        );
        // Next step starts incremental `pending_storage_batch` commit (committing <= 256 dirty
        // nodes per claim via `commit_many_sequential_budgeted`, then draining <= 256 tombstones
        // per claim) instead of committing all 368+ dirty nodes + 400 tombstones in a single claim!
        let commit_step1 = shard_f
            .step(&scheduler_f, SchedulerPhase::Drain, None)
            .expect("hot commit step 1");
        assert!(commit_step1.still_urgent);
        assert!(
            !shard_f.pending_storage_batch.is_empty(),
            "hot storage trie must commit incrementally across multiple claims"
        );
        assert!(
            scheduler_f.inbox_is_empty(0),
            "hot storage trie should not emit StorageShard until all bounded commit/tombstone steps finish"
        );
        let mut commit_steps = 1usize;
        while !shard_f.pending_storage_batch.is_empty() {
            let _ = shard_f
                .step(&scheduler_f, SchedulerPhase::Drain, None)
                .expect("incremental commit step");
            commit_steps += 1;
            assert!(
                commit_steps < 32,
                "incremental hot commit must converge quickly"
            );
        }
        assert!(
            commit_steps >= 3,
            "expected >=3 bounded steps for 368 dirty leaves + 400 tombstones (got {commit_steps})"
        );
        assert!(
            !scheduler_f.inbox_is_empty(0),
            "completed hot storage trie should emit StorageShard to owning bucket 0"
        );
        // Verify incremental `PendingStorageCommit` output is 100% bit-identical to `collect_trie`!
        let mut emitted = VecDeque::new();
        scheduler_f.drain_inbox_into(0, &mut emitted, 4);
        let Some(WorkerRequest::StorageShard {
            subroot: inc_root,
            node_chunks: inc_chunks,
            ..
        }) = emitted.pop_front()
        else {
            panic!("expected StorageShard from hot commit");
        };
        assert!(
            inc_chunks.len() >= 3,
            "hot commit output must stay in bounded chunks without flat-Vec relocation (got {} chunks)",
            inc_chunks.len()
        );
        let mut inc_nodes = StorageNodeChunks(inc_chunks).into_vec();
        let mut ref_trie = Trie::new_temp();
        for k in 1u64..=368 {
            let hk = H256::from_low_u64_be(k);
            ref_trie
                .insert(hk.as_bytes().to_vec(), U256::from(k).encode_to_vec())
                .expect("ref insert");
        }
        for k in 369u64..=768 {
            let hk = H256::from_low_u64_be(k);
            ref_trie.remove(hk.as_bytes()).expect("ref remove");
        }
        let (ref_root, mut ref_nodes) = collect_trie(0, ref_trie).expect("ref collect_trie");
        assert_eq!(
            inc_root.choices[0].compute_hash(&NativeCrypto),
            ref_root.choices[0].compute_hash(&NativeCrypto),
            "incremental hot commit subtrie hash must match collect_trie bit-for-bit"
        );
        inc_nodes.sort_by(|a, b| a.0.cmp(&b.0));
        ref_nodes.sort_by(|a, b| a.0.cmp(&b.0));
        assert_eq!(
            inc_nodes, ref_nodes,
            "incremental hot commit emitted nodes + tombstones must match collect_trie bit-for-bit"
        );

        // Case G: Continuous cross-shard `MerklizeStorage` traffic while peers are still routing
        // MUST NOT starve ready `local_to_collect` finalization after `FinishRouting`!
        let trie_ctx_g = store
            .open_trie_read_context(*EMPTY_TRIE_HASH)
            .expect("trie_ctx_g");
        let scheduler_g = MerkleScheduler::new(trie_ctx_g.clone(), budgets, false, true);
        let mut shard_g = ShardState::new(0, trie_ctx_g, false);
        let local_prefix_g = H256::from_low_u64_be(0x0011);
        shard_g
            .accounts
            .insert(local_prefix_g, AccountState::default());
        shard_g.local_accounts.insert(
            local_prefix_g,
            LocalStorageAccount {
                storage_root: *EMPTY_TRIE_HASH,
                wiped: false,
                all_slots: vec![(H256::from_low_u64_be(1), U256::from(77u64))],
                prefetched_len: 0,
                trie: None,
            },
        );
        scheduler_g.push_request_unnotified(0, WorkerRequest::FinishRouting);
        // Flood 200 cross-shard `MerklizeStorage` messages behind `FinishRouting` while peers
        // still have `unrouted_shards > 0`.
        for k in 1u64..=200 {
            scheduler_g.push_request_unnotified(
                0,
                WorkerRequest::MerklizeStorage {
                    prefix: H256::from_low_u64_be(0xABCD),
                    key: H256::from_low_u64_be(k),
                    value: U256::from(k),
                    storage_root: *EMPTY_TRIE_HASH,
                },
            );
        }
        let counters_g = SubtrieTestCounters::default();
        // Step 1 handles `FinishRouting` + first inbox quantum and arms `local_finalize_turn`.
        let out_g1 = shard_g
            .step(&scheduler_g, SchedulerPhase::Drain, Some(&counters_g))
            .expect("anti-starvation step 1");
        assert!(out_g1.still_urgent);
        assert!(shard_g.own_routing_finished);
        assert!(shard_g.has_local_to_collect());
        // Step 2 MUST advance local mutation (`pending_local_batch`) despite 160+ `MerklizeStorage`
        // messages still sitting in the inbox and peers still routing!
        let out_g2 = shard_g
            .step(&scheduler_g, SchedulerPhase::Drain, Some(&counters_g))
            .expect("anti-starvation step 2");
        assert!(out_g2.still_urgent);
        assert!(!shard_g.pending_local_batch.is_empty());
        // Step 3 drains one bounded inbox quantum and re-arms `local_finalize_turn`.
        let out_g3 = shard_g
            .step(&scheduler_g, SchedulerPhase::Drain, Some(&counters_g))
            .expect("anti-starvation step 3");
        assert!(out_g3.still_urgent);
        // Step 4 commits `pending_local_batch` via `commit_many_sequential_budgeted`, completing
        // early local finalization while 120+ `MerklizeStorage` messages remain in inbox!
        let out_g4 = shard_g
            .step(&scheduler_g, SchedulerPhase::Drain, Some(&counters_g))
            .expect("anti-starvation step 4");
        assert!(out_g4.still_urgent);
        assert_eq!(
            counters_g.local_early_finalizations.load(Ordering::Acquire),
            1,
            "continuous MerklizeStorage traffic must not starve ready local_to_collect finalization"
        );
        assert!(!shard_g.has_pending_local_work());
        assert!(!scheduler_g.inbox_is_empty(0));

        // Case H: `SegmentedInbox` preserves strict FIFO order across many segments without
        // relocating queued items on growth.
        let mut seg_inbox = SegmentedInbox::default();
        for i in 0u64..300 {
            seg_inbox.push_back(WorkerRequest::DeleteStorage(H256::from_low_u64_be(i)));
        }
        assert!(seg_inbox.segments.len() >= 5);
        let mut drained_ids = Vec::with_capacity(300);
        let mut tmp_q = VecDeque::new();
        while !seg_inbox.is_empty() {
            let _ = seg_inbox.drain_into(&mut tmp_q, 32);
            while let Some(WorkerRequest::DeleteStorage(h)) = tmp_q.pop_front() {
                drained_ids.push(h);
            }
        }
        let expected_ids: Vec<H256> = (0u64..300).map(H256::from_low_u64_be).collect();
        assert_eq!(drained_ids, expected_ids);

        // Case I: Account-only drain commits a large dirty state subtrie incrementally via
        // `PendingStateCommit` (<= 64 dirty state trie nodes or <= 64 state tombstones per claim
        // into chunked output), matching `collect_trie` bit-for-bit on both inserts AND account
        // removals (tombstones), and exiting immediately on mid-commit cancellation!
        let trie_ctx_i = store
            .open_trie_read_context(*EMPTY_TRIE_HASH)
            .expect("trie_ctx_i");
        let scheduler_i = MerkleScheduler::new(trie_ctx_i.clone(), budgets, false, true);
        for _ in 0..16 {
            scheduler_i.finish_shard_routing();
        }
        let mut shard_i = ShardState::new(0, trie_ctx_i.clone(), false);
        let mut ref_state_trie = Trie::new_temp();
        // Seed 200 accounts, then remove 100 of them (producing 100 live leaves + 100 state
        // tombstones across multiple 64-entry chunks!).
        for k in 1u64..=200 {
            let prefix = H256::from_low_u64_be(k);
            let acct = AccountState {
                nonce: k,
                balance: U256::from(k * 10),
                storage_root: *EMPTY_TRIE_HASH,
                code_hash: *EMPTY_KECCAK_HASH,
            };
            shard_i.accounts.insert(prefix, acct);
            shard_i
                .write_account_to_state_trie(prefix, acct)
                .expect("write state trie");
            ref_state_trie
                .insert(prefix.as_bytes().to_vec(), acct.encode_to_vec())
                .expect("ref state insert");
        }
        for k in 101u64..=200 {
            let prefix = H256::from_low_u64_be(k);
            shard_i
                .write_account_to_state_trie(prefix, AccountState::default())
                .expect("remove state trie");
            ref_state_trie
                .remove(prefix.as_bytes())
                .expect("ref state remove");
        }
        shard_i.own_routing_finished = true;
        shard_i.sharded_collection_started = true;
        shard_i.collect_requested = true;
        let state_step1 = shard_i
            .step(&scheduler_i, SchedulerPhase::Drain, None)
            .expect("state commit step 1");
        assert!(state_step1.still_urgent);
        assert!(!state_step1.completed);
        assert!(
            shard_i.pending_state_commit.is_some(),
            "large dirty state subtrie must commit incrementally across multiple claims"
        );
        let mut state_steps = 1usize;
        while !shard_i.completed {
            let _ = shard_i
                .step(&scheduler_i, SchedulerPhase::Drain, None)
                .expect("subsequent state commit step");
            state_steps += 1;
            assert!(state_steps < 32, "incremental state commit must converge");
        }
        assert!(
            state_steps >= 2,
            "expected >=2 bounded state commit/tombstone steps (got {state_steps})"
        );
        let collected_i = scheduler_i.collected[0]
            .lock()
            .unwrap()
            .take()
            .expect("collected shard 0");
        assert!(
            collected_i.state_node_chunks.len() >= 2,
            "expected >=2 bounded chunks in state_node_chunks"
        );
        let mut inc_state_nodes: Vec<TrieNode> = collected_i
            .state_node_chunks
            .into_iter()
            .flatten()
            .collect();
        let (ref_state_root, mut ref_state_nodes) =
            collect_trie(0, ref_state_trie).expect("ref state collect_trie");
        assert_eq!(
            collected_i.subroot.choices[0].compute_hash(&NativeCrypto),
            ref_state_root.choices[0].compute_hash(&NativeCrypto),
            "incremental state commit subtrie hash must match collect_trie bit-for-bit"
        );
        inc_state_nodes.sort_by(|a, b| a.0.cmp(&b.0));
        ref_state_nodes.sort_by(|a, b| a.0.cmp(&b.0));
        assert_eq!(
            inc_state_nodes, ref_state_nodes,
            "incremental state commit nodes + tombstones must match collect_trie bit-for-bit"
        );

        // Verify mid-`PendingStateCommit` cancellation exits immediately with `StepOutcome::idle()`.
        let scheduler_cancel = MerkleScheduler::new(trie_ctx_i.clone(), budgets, false, true);
        for _ in 0..16 {
            scheduler_cancel.finish_shard_routing();
        }
        let mut shard_cancel = ShardState::new(0, trie_ctx_i, false);
        for k in 1u64..=320 {
            let prefix = H256::from_low_u64_be(k);
            let acct = AccountState {
                nonce: k,
                balance: U256::from(k),
                storage_root: *EMPTY_TRIE_HASH,
                code_hash: *EMPTY_KECCAK_HASH,
            };
            shard_cancel
                .write_account_to_state_trie(prefix, acct)
                .expect("write cancel state trie");
        }
        shard_cancel.own_routing_finished = true;
        shard_cancel.sharded_collection_started = true;
        shard_cancel.collect_requested = true;
        let _ = shard_cancel
            .step(&scheduler_cancel, SchedulerPhase::Drain, None)
            .expect("cancel step 1");
        assert!(shard_cancel.pending_state_commit.is_some());
        scheduler_cancel.abort();
        let cancel_out = shard_cancel
            .step(&scheduler_cancel, SchedulerPhase::Drain, None)
            .expect("cancelled state commit step");
        assert!(!cancel_out.still_urgent);
        assert!(!cancel_out.completed);
        assert!(!shard_cancel.completed);

        // Also run the same sequence end-to-end through `handle_merkleization_inner` on a 6t
        // SIGMA pool and verify bit-identical state root & storage diffs vs canonical!
        let genesis_header = BlockHeader {
            state_root: *EMPTY_TRIE_HASH,
            ..BlockHeader::default()
        };
        let pool = Blockchain::build_merkle_pool_with_threads(6);
        let blockchain = Blockchain::for_test_harness_with_pool(store.clone(), pool);
        let vm = blockchain
            .new_evm(StoreVmDatabase::new(store.clone(), genesis_header.clone()).expect("vm"))
            .expect("evm");
        let cache = CachingDatabase::new(vm.db.store.clone(), false);

        let tx1 = vec![AccountUpdate {
            address: addr,
            removed: false,
            info: Some(AccountInfo {
                code_hash: *EMPTY_KECCAK_HASH,
                balance: U256::from(10u64),
                nonce: 1,
            }),
            code: None,
            added_storage: big_slots,
            removed_storage: false,
        }];
        let tx2 = vec![AccountUpdate {
            address: addr,
            removed: false,
            info: None,
            code: None,
            added_storage: after_wipe_slots.clone(),
            removed_storage: true,
        }];
        let mut canonical_trie = store
            .open_state_trie(genesis_header.state_root)
            .expect("canonical trie");
        let canonical = store
            .apply_account_updates_from_trie_batch(
                &mut canonical_trie,
                &[AccountUpdate {
                    address: addr,
                    removed: false,
                    info: Some(AccountInfo {
                        code_hash: *EMPTY_KECCAK_HASH,
                        balance: U256::from(10u64),
                        nonce: 1,
                    }),
                    code: None,
                    added_storage: after_wipe_slots,
                    removed_storage: true,
                }],
            )
            .expect("canonical");

        let (tx, rx) = channel();
        tx.send(tx1).expect("send tx1");
        tx.send(tx2).expect("send tx2");
        drop(tx);
        let q = AtomicUsize::new(2);
        let mut max_q = 0;
        let warming = WarmingSignal::new(false);
        let (streamed, _, _, _, _) = blockchain
            .handle_merkleization_inner(
                rx,
                &genesis_header,
                None,
                &q,
                &mut max_q,
                false,
                &warming,
                true,
                &cache,
                store.trie_commit_generation(),
                None,
                Some(MerkleWorkerBudgets::for_host(6, 6)),
            )
            .expect("streamed");
        assert_eq!(streamed.state_trie_hash, canonical.state_trie_hash);
        let streamed_storage: BTreeMap<H256, BTreeMap<Nibbles, Vec<u8>>> = streamed
            .storage_updates
            .iter()
            .filter(|(_, n)| !n.is_empty())
            .map(|(h, n)| (*h, n.iter().cloned().collect()))
            .collect();
        let canonical_storage: BTreeMap<H256, BTreeMap<Nibbles, Vec<u8>>> = canonical
            .storage_updates
            .iter()
            .filter(|(_, n)| !n.is_empty())
            .map(|(h, n)| (*h, n.iter().cloned().collect()))
            .collect();
        assert_eq!(streamed_storage, canonical_storage);
    }

    /// Verifies bit-identical state roots, storage roots, and storage node diffs across local and
    /// sharded storage wipes (`removed` and `removed_storage`) — including writing a different slot,
    /// reinserting a wiped parent slot, and promoting a wiped local account to sharded — across
    /// 1-, 6-, and 16-thread pools vs canonical `Store::apply_account_updates_from_trie_batch`.
    #[tokio::test]
    async fn phase1b_storage_wipe_equivalence_local_and_sharded() {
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

        let addr_local_diff = Address::from_low_u64_be(0x801);
        let addr_local_reinsert = Address::from_low_u64_be(0x802);
        let addr_sharded_wipe = Address::from_low_u64_be(0x803);
        let addr_removed = Address::from_low_u64_be(0x804);
        let slot_old = H256::from_low_u64_be(10);
        let slot_new = H256::from_low_u64_be(20);

        let b1_updates: Vec<AccountUpdate> = [
            addr_local_diff,
            addr_local_reinsert,
            addr_sharded_wipe,
            addr_removed,
        ]
        .into_iter()
        .map(|address| AccountUpdate {
            address,
            removed: false,
            info: Some(AccountInfo {
                code_hash: *EMPTY_KECCAK_HASH,
                balance: U256::from(100u64),
                nonce: 1,
            }),
            code: None,
            added_storage: [(slot_old, U256::from(111u64))].into_iter().collect(),
            removed_storage: false,
        })
        .collect();
        let mut t0 = store
            .open_state_trie(genesis_header.state_root)
            .expect("open genesis trie");
        let b1_batch = store
            .apply_account_updates_from_trie_batch(&mut t0, &b1_updates)
            .expect("b1 batch");
        let mut b1_header = genesis_header.clone();
        b1_header.parent_hash = genesis_header.hash();
        b1_header.number = 1;
        b1_header.state_root = b1_batch.state_trie_hash;
        store
            .store_block_updates_with_parent_state_root(
                UpdateBatch {
                    account_updates: b1_batch.state_updates,
                    storage_updates: b1_batch.storage_updates,
                    wiped_storages: b1_batch.wiped_storages,
                    blocks: vec![Block::new(b1_header.clone(), Default::default())],
                    receipts: vec![],
                    code_updates: b1_batch.code_updates,
                    commit_depth: Some(0),
                    wait_for_flush: true,
                },
                genesis_header.state_root,
            )
            .expect("persist block 1");

        // Block 2 exercises all four wipe patterns:
        // - `addr_local_diff`: local wipe + write different slot `slot_new`
        // - `addr_local_reinsert`: local wipe + reinsert `slot_old` with a new value + write `slot_new`
        // - `addr_sharded_wipe`: promote to sharded (36 slots) -> wipe -> write 36 fresh slots (including `slot_old`)
        // - `addr_removed`: full `removed = true`
        let sharded_pre: SeededHashMap<H256, U256> = (1u64..=36)
            .map(|k| (H256::from_low_u64_be(k + 100), U256::from(k)))
            .collect();
        let mut sharded_post: SeededHashMap<H256, U256> = (1u64..=35)
            .map(|k| (H256::from_low_u64_be(k + 200), U256::from(k * 7)))
            .collect();
        sharded_post.insert(slot_old, U256::from(777u64));

        let tx_batches = vec![
            vec![AccountUpdate {
                address: addr_sharded_wipe,
                removed: false,
                info: None,
                code: None,
                added_storage: sharded_pre,
                removed_storage: false,
            }],
            vec![
                AccountUpdate {
                    address: addr_local_diff,
                    removed: false,
                    info: None,
                    code: None,
                    added_storage: [(slot_new, U256::from(333u64))].into_iter().collect(),
                    removed_storage: true,
                },
                AccountUpdate {
                    address: addr_local_reinsert,
                    removed: false,
                    info: None,
                    code: None,
                    added_storage: [
                        (slot_old, U256::from(555u64)),
                        (slot_new, U256::from(666u64)),
                    ]
                    .into_iter()
                    .collect(),
                    removed_storage: true,
                },
                AccountUpdate {
                    address: addr_sharded_wipe,
                    removed: false,
                    info: None,
                    code: None,
                    added_storage: sharded_post,
                    removed_storage: true,
                },
                AccountUpdate {
                    address: addr_removed,
                    removed: true,
                    info: None,
                    code: None,
                    added_storage: SeededHashMap::default(),
                    removed_storage: true,
                },
            ],
        ];

        let mut merged_map: SeededHashMap<Address, AccountUpdate> = SeededHashMap::default();
        for batch in &tx_batches {
            for u in batch.iter().cloned() {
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
        }
        let merged_updates: Vec<AccountUpdate> = merged_map.into_values().collect();
        let mut canonical_trie = store
            .open_state_trie(b1_header.state_root)
            .expect("canonical trie");
        let canonical = store
            .apply_account_updates_from_trie_batch(&mut canonical_trie, &merged_updates)
            .expect("canonical batch");
        let canonical_state_nodes: BTreeMap<Nibbles, Vec<u8>> =
            canonical.state_updates.iter().cloned().collect();
        let canonical_storage_nodes: BTreeMap<H256, BTreeMap<Nibbles, Vec<u8>>> = canonical
            .storage_updates
            .iter()
            .filter(|(_, nodes)| !nodes.is_empty())
            .map(|(h, nodes)| (*h, nodes.iter().cloned().collect()))
            .collect();

        for num_threads in [1usize, 6, 16] {
            let pool = Blockchain::build_merkle_pool_with_threads(num_threads);
            let blockchain = Blockchain::for_test_harness_with_pool(store.clone(), pool);
            let vm = blockchain
                .new_evm(
                    StoreVmDatabase::new_with_unshared_state_view(store.clone(), b1_header.clone())
                        .expect("vm"),
                )
                .expect("evm");
            let cache = CachingDatabase::new(vm.db.store.clone(), false);
            let (tx, rx) = channel();
            for batch in &tx_batches {
                tx.send(batch.clone()).expect("send");
            }
            drop(tx);
            let q = AtomicUsize::new(tx_batches.len());
            let mut max_q = 0;
            let warming = WarmingSignal::new(true);
            let (streamed, _, _, _, _) = blockchain
                .handle_merkleization_inner(
                    rx,
                    &b1_header,
                    None,
                    &q,
                    &mut max_q,
                    false,
                    &warming,
                    true,
                    &cache,
                    store.trie_commit_generation(),
                    None,
                    Some(MerkleWorkerBudgets::for_host(num_threads, num_threads)),
                )
                .expect("streamed wipe merkleization");

            assert_eq!(
                streamed.state_trie_hash, canonical.state_trie_hash,
                "wipe state root mismatch on {num_threads}t"
            );
            let streamed_state_nodes: BTreeMap<Nibbles, Vec<u8>> =
                streamed.state_updates.iter().cloned().collect();
            assert_eq!(
                streamed_state_nodes, canonical_state_nodes,
                "wipe state diffs mismatch on {num_threads}t"
            );
            let mut streamed_storage_nodes: BTreeMap<H256, BTreeMap<Nibbles, Vec<u8>>> = streamed
                .storage_updates
                .iter()
                .filter(|(_, nodes)| !nodes.is_empty())
                .map(|(h, nodes)| (*h, nodes.iter().cloned().collect()))
                .collect();
            // For `addr_removed` (`removed = true`), streaming emits `(Nibbles::default(), [RLP_NULL])`
            // (matching `origin/main`), whereas `apply_account_updates_from_trie_batch` omits
            // storage entries for removed accounts; verify that exact sentinel and compare all
            // non-removed accounts bit-for-bit against canonical.
            let removed_nodes = streamed_storage_nodes
                .remove(&keccak(addr_removed))
                .expect("removed account RLP_NULL sentinel");
            assert_eq!(
                removed_nodes,
                BTreeMap::from([(Nibbles::default(), vec![RLP_NULL])]),
                "removed account storage diff mismatch on {num_threads}t"
            );
            assert_eq!(
                streamed_storage_nodes, canonical_storage_nodes,
                "wipe storage diffs mismatch on {num_threads}t"
            );
        }
    }

    /// Verifies Requirement #3 (FCU `parent_state` hint preservation & reorg/provenance soundness):
    /// 1. With a snapshot-pinned `StoreVmDatabase` (`new_with_unshared_state_view`), a concurrent
    ///    FCU disk commit that bumps `trie_commit_generation()` STILL preserves 100% of
    ///    `parent_state` hints on BOTH streaming and BAL merkleization!
    /// 2. With a mismatched/reorged parent root (`block_cache` pinned to root A while merkleizing
    ///    against root B, even with unchanged `cache_commit_gen`), ALL hints are rejected (`0`
    ///    hits, 100% `state_trie` fallbacks) so stale/wrong-branch state can never leak!
    /// 3. With a mismatched or uncertified `FlatStateView` attached to a pinned `CachingDatabase`,
    ///    provenance degrades to `Unverified` and ALL hints are rejected!
    /// 4. With an unpinned `StoreVmDatabase::new`, a bumped `cache_commit_gen` still falls back.
    #[tokio::test]
    async fn phase1b_pinned_parent_state_hints_survive_fcu_commit_and_reject_reorg() {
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

        let acct_a = Address::from_low_u64_be(0x701);
        let acct_b = Address::from_low_u64_be(0x702);
        let slot1 = H256::from_low_u64_be(1);

        // Commit block 1 (`parent_header`) with initial balances/storage.
        let b1_updates = vec![
            AccountUpdate {
                address: acct_a,
                removed: false,
                info: Some(AccountInfo {
                    code_hash: *EMPTY_KECCAK_HASH,
                    balance: U256::from(1000u64),
                    nonce: 1,
                }),
                code: None,
                added_storage: [(slot1, U256::from(11u64))].into_iter().collect(),
                removed_storage: false,
            },
            AccountUpdate {
                address: acct_b,
                removed: false,
                info: Some(AccountInfo {
                    code_hash: *EMPTY_KECCAK_HASH,
                    balance: U256::from(2000u64),
                    nonce: 2,
                }),
                code: None,
                added_storage: [(slot1, U256::from(22u64))].into_iter().collect(),
                removed_storage: false,
            },
        ];
        let mut t0 = store
            .open_state_trie(genesis_header.state_root)
            .expect("open genesis trie");
        let b1_batch = store
            .apply_account_updates_from_trie_batch(&mut t0, &b1_updates)
            .expect("b1 batch");
        let mut parent_header = genesis_header.clone();
        parent_header.parent_hash = genesis_header.hash();
        parent_header.number = 1;
        parent_header.state_root = b1_batch.state_trie_hash;
        store
            .store_block_updates_with_parent_state_root(
                UpdateBatch {
                    account_updates: b1_batch.state_updates,
                    storage_updates: b1_batch.storage_updates,
                    wiped_storages: b1_batch.wiped_storages,
                    blocks: vec![Block::new(parent_header.clone(), Default::default())],
                    receipts: vec![],
                    code_updates: b1_batch.code_updates,
                    commit_depth: Some(0),
                    wait_for_flush: true,
                },
                genesis_header.state_root,
            )
            .expect("persist block 1");

        // Open a pinned VM DB on `parent_header` and populate `pinned_cache` BEFORE an FCU commit.
        let blockchain = Blockchain::default_with_store(store.clone());
        let old_commit_gen = store.trie_commit_generation();
        let pinned_vm_db =
            StoreVmDatabase::new_with_unshared_state_view(store.clone(), parent_header.clone())
                .expect("pinned vm_db");
        assert_eq!(
            VmDatabase::state_root_provenance(&pinned_vm_db),
            StateRootProvenance::Pinned(parent_header.state_root)
        );
        let pinned_vm = blockchain.new_evm(pinned_vm_db).expect("evm");
        let pinned_cache = CachingDatabase::new(pinned_vm.db.store.clone(), false);
        for a in [acct_a, acct_b] {
            let _ = ethrex_vm::backends::LevmDatabase::get_account_state(&pinned_cache, a)
                .expect("warm pinned cache");
        }

        // Also build an unpinned cache for comparison.
        let unpinned_vm = blockchain
            .new_evm(StoreVmDatabase::new(store.clone(), parent_header.clone()).expect("unpinned"))
            .expect("evm");
        let unpinned_cache = CachingDatabase::new(unpinned_vm.db.store.clone(), false);
        for a in [acct_a, acct_b] {
            let _ = ethrex_vm::backends::LevmDatabase::get_account_state(&unpinned_cache, a)
                .expect("warm unpinned cache");
        }

        // Commit a sibling/newer block (`other_header`) to disk, bumping `trie_commit_generation()`.
        let sibling_updates = vec![AccountUpdate {
            address: acct_a,
            removed: false,
            info: Some(AccountInfo {
                code_hash: *EMPTY_KECCAK_HASH,
                balance: U256::from(9999u64),
                nonce: 99,
            }),
            code: None,
            added_storage: [(slot1, U256::from(999u64))].into_iter().collect(),
            removed_storage: false,
        }];
        let mut t1 = store
            .open_state_trie(parent_header.state_root)
            .expect("open parent trie");
        let sibling_batch = store
            .apply_account_updates_from_trie_batch(&mut t1, &sibling_updates)
            .expect("sibling batch");
        let mut other_header = parent_header.clone();
        other_header.parent_hash = parent_header.hash();
        other_header.number = 2;
        other_header.state_root = sibling_batch.state_trie_hash;
        store
            .store_block_updates_with_parent_state_root(
                UpdateBatch {
                    account_updates: sibling_batch.state_updates,
                    storage_updates: sibling_batch.storage_updates,
                    wiped_storages: sibling_batch.wiped_storages,
                    blocks: vec![Block::new(other_header.clone(), Default::default())],
                    receipts: vec![],
                    code_updates: sibling_batch.code_updates,
                    commit_depth: Some(0),
                    wait_for_flush: true,
                },
                parent_header.state_root,
            )
            .expect("persist sibling block");
        let new_commit_gen = store.trie_commit_generation();
        assert_ne!(
            new_commit_gen, old_commit_gen,
            "expected FCU commit to advance trie_commit_generation"
        );

        // Next-block updates touching `acct_a` and `acct_b`.
        let next_updates = vec![
            AccountUpdate {
                address: acct_a,
                removed: false,
                info: None,
                code: None,
                added_storage: [(slot1, U256::from(55u64))].into_iter().collect(),
                removed_storage: false,
            },
            AccountUpdate {
                address: acct_b,
                removed: false,
                info: None,
                code: None,
                added_storage: [(slot1, U256::from(66u64))].into_iter().collect(),
                removed_storage: false,
            },
        ];
        let mut canonical_parent_trie = store
            .open_state_trie(parent_header.state_root)
            .expect("canonical parent trie");
        let canonical_on_parent = store
            .apply_account_updates_from_trie_batch(&mut canonical_parent_trie, &next_updates)
            .expect("canonical on parent");
        let mut canonical_other_trie = store
            .open_state_trie(other_header.state_root)
            .expect("canonical other trie");
        let canonical_on_other = store
            .apply_account_updates_from_trie_batch(&mut canonical_other_trie, &next_updates)
            .expect("canonical on other");

        // 1. Streaming merkleizer with `pinned_cache` + STALE `old_commit_gen` (post-FCU commit):
        //    MUST preserve 100% of `parent_state` hints (2 hits, 0 fallbacks)!
        {
            let (tx, rx) = channel();
            tx.send(next_updates.clone()).expect("send");
            drop(tx);
            let q = AtomicUsize::new(1);
            let mut max_q = 0;
            let warming_done = WarmingSignal::new(true);
            let counters = SubtrieTestCounters::default();
            let (out, _, _, _, _) = blockchain
                .handle_merkleization_inner(
                    rx,
                    &parent_header,
                    None,
                    &q,
                    &mut max_q,
                    false,
                    &warming_done,
                    true,
                    &pinned_cache,
                    old_commit_gen,
                    Some(&counters),
                    None,
                )
                .expect("streaming with pinned cache after FCU commit");
            assert_eq!(out.state_trie_hash, canonical_on_parent.state_trie_hash);
            assert_eq!(counters.cached_parent_hits.load(Ordering::Acquire), 2);
            assert_eq!(counters.state_trie_fallbacks.load(Ordering::Acquire), 0);
        }

        // 2. BAL merkleizer with `pinned_cache` + STALE `old_commit_gen`:
        //    MUST also preserve 100% of Stage B `parent_state` hints!
        {
            let mut prepared: SeededHashMap<Address, BalSynthesisItem> = SeededHashMap::default();
            for u in &next_updates {
                prepared.insert(
                    u.address,
                    BalSynthesisItem {
                        nonce: None,
                        balance: None,
                        code: None,
                        code_hash: None,
                        added_storage: u.added_storage.clone(),
                    },
                );
            }
            let bal_counters = BalCacheTestCounters::default();
            let (bal_out, _) = blockchain
                .handle_merkleization_bal_from_updates_inner(
                    prepared,
                    &parent_header,
                    None,
                    true,
                    &pinned_cache,
                    old_commit_gen,
                    Some(&bal_counters),
                )
                .expect("BAL with pinned cache after FCU commit");
            assert_eq!(bal_out.state_trie_hash, canonical_on_parent.state_trie_hash);
            assert_eq!(bal_counters.stage_b_hits.load(Ordering::Acquire), 2);
            assert_eq!(bal_counters.stage_b_fallbacks.load(Ordering::Acquire), 0);
        }

        // 3. Reorg / mismatched parent root: `pinned_cache` is pinned to `parent_header.state_root`,
        //    but we merkleize on `other_header` (even with CURRENT `new_commit_gen`!).
        //    MUST reject 100% of hints (0 hits, 2 fallbacks) and produce `canonical_on_other`!
        {
            let (tx, rx) = channel();
            tx.send(next_updates.clone()).expect("send");
            drop(tx);
            let q = AtomicUsize::new(1);
            let mut max_q = 0;
            let warming_done = WarmingSignal::new(true);
            let counters = SubtrieTestCounters::default();
            let (out, _, _, _, _) = blockchain
                .handle_merkleization_inner(
                    rx,
                    &other_header,
                    None,
                    &q,
                    &mut max_q,
                    false,
                    &warming_done,
                    true,
                    &pinned_cache,
                    new_commit_gen,
                    Some(&counters),
                    None,
                )
                .expect("streaming with mismatched pinned root");
            assert_eq!(out.state_trie_hash, canonical_on_other.state_trie_hash);
            assert_eq!(counters.cached_parent_hits.load(Ordering::Acquire), 0);
            assert_eq!(counters.state_trie_fallbacks.load(Ordering::Acquire), 2);
        }

        // 4. Mismatched attached `FlatStateView` provenance (P2 #3): a `CachingDatabase` backed
        //    by pinned `parent_header.state_root` with an attached `FlatStateView` from
        //    `other_header` MUST degrade to `Unverified` and reject 100% of hints!
        {
            let wrong_flat_cache = Arc::new(FlatStateCache::new(
                FlatStateCacheBudget {
                    slot_bytes: 1 << 20,
                    account_bytes: 1 << 20,
                },
                false,
            ));
            let wrong_flat_view = wrong_flat_cache
                .attach_with_generation_and_root(
                    other_header.hash(),
                    other_header.state_root,
                    Fork::Prague,
                    true,
                    || true,
                )
                .0
                .expect("attach wrong flat view");
            let mismatched_cache = CachingDatabase::new(pinned_vm.db.store.clone(), false);
            mismatched_cache.attach_flat_state(wrong_flat_view);
            assert_eq!(
                ethrex_vm::backends::LevmDatabase::state_root_provenance(&mismatched_cache),
                StateRootProvenance::Unverified
            );
            let (tx, rx) = channel();
            tx.send(next_updates.clone()).expect("send");
            drop(tx);
            let q = AtomicUsize::new(1);
            let mut max_q = 0;
            let warming_done = WarmingSignal::new(true);
            let counters = SubtrieTestCounters::default();
            let (out, _, _, _, _) = blockchain
                .handle_merkleization_inner(
                    rx,
                    &parent_header,
                    None,
                    &q,
                    &mut max_q,
                    false,
                    &warming_done,
                    true,
                    &mismatched_cache,
                    new_commit_gen,
                    Some(&counters),
                    None,
                )
                .expect("streaming with mismatched attached flat view");
            assert_eq!(out.state_trie_hash, canonical_on_parent.state_trie_hash);
            assert_eq!(counters.cached_parent_hits.load(Ordering::Acquire), 0);
            assert_eq!(counters.state_trie_fallbacks.load(Ordering::Acquire), 2);
        }

        // 5. Unpinned DB with stale `old_commit_gen`: MUST still fall back (0 hits, 2 fallbacks)!
        {
            let (tx, rx) = channel();
            tx.send(next_updates).expect("send");
            drop(tx);
            let q = AtomicUsize::new(1);
            let mut max_q = 0;
            let warming_done = WarmingSignal::new(true);
            let counters = SubtrieTestCounters::default();
            let (out, _, _, _, _) = blockchain
                .handle_merkleization_inner(
                    rx,
                    &parent_header,
                    None,
                    &q,
                    &mut max_q,
                    false,
                    &warming_done,
                    true,
                    &unpinned_cache,
                    old_commit_gen,
                    Some(&counters),
                    None,
                )
                .expect("streaming with unpinned cache after FCU commit");
            assert_eq!(out.state_trie_hash, canonical_on_parent.state_trie_hash);
            assert_eq!(counters.cached_parent_hits.load(Ordering::Acquire), 0);
            assert_eq!(counters.state_trie_fallbacks.load(Ordering::Acquire), 2);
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
        let parent_header = BlockHeader {
            parent_hash: genesis_header.hash(),
            number: 1,
            state_root: seed_batch.state_trie_hash,
            gas_limit: genesis_header.gas_limit,
            timestamp: genesis_header.timestamp + 12,
            ..Default::default()
        };
        assert_ne!(parent_header.hash(), genesis_header.hash());
        let parent_block = Block::new(parent_header.clone(), Default::default());
        store
            .store_block_updates_with_parent_state_root(
                UpdateBatch {
                    account_updates: seed_batch.state_updates,
                    storage_updates: seed_batch.storage_updates,
                    wiped_storages: seed_batch.wiped_storages,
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
            .attach_with_generation_and_root(
                parent_header.hash(),
                parent_header.state_root,
                Fork::Prague,
                true,
                || true,
            )
            .0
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
                None,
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
                None,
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
        let seeded_header = BlockHeader {
            parent_hash: genesis_header.hash(),
            number: 1,
            state_root: seeded.state_trie_hash,
            gas_limit: genesis_header.gas_limit,
            timestamp: genesis_header.timestamp + 12,
            ..Default::default()
        };
        assert_ne!(seeded_header.hash(), genesis_header.hash());
        store
            .store_block_updates_with_parent_state_root(
                UpdateBatch {
                    account_updates: seeded.state_updates,
                    storage_updates: seeded.storage_updates,
                    wiped_storages: seeded.wiped_storages,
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
        let seeded_flush = BlockHeader {
            parent_hash: seeded_header.hash(),
            number: 2,
            state_root: seeded_header.state_root,
            gas_limit: seeded_header.gas_limit,
            timestamp: seeded_header.timestamp + 12,
            ..Default::default()
        };
        assert_ne!(seeded_flush.hash(), seeded_header.hash());
        store
            .store_block_updates_with_parent_state_root(
                UpdateBatch {
                    account_updates: vec![],
                    storage_updates: vec![],
                    wiped_storages: vec![],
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

    #[test]
    fn batch_message_produces_same_buffer_as_single_messages() {
        let store = Store::new("store.db", EngineType::InMemory).expect("store");
        let trie_ctx = store
            .open_trie_read_context(*EMPTY_TRIE_HASH)
            .expect("trie_ctx");

        let prefix = H256::from_low_u64_be(0xAA);
        let storage_root = *EMPTY_TRIE_HASH;
        let slots: Vec<(H256, U256)> = (0u64..10)
            .map(|i| (H256::from_low_u64_be(i + 1), U256::from(i + 100)))
            .collect();

        let mut shard_single = ShardState::new(0, trie_ctx.clone(), false);
        for &(key, value) in &slots {
            shard_single
                .push_sharded_slot(prefix, storage_root, key, value, true, None)
                .expect("push single");
        }

        let mut shard_batch = ShardState::new(0, trie_ctx, false);
        let counters = SubtrieTestCounters::default();
        let (routed, did_prefetch) = shard_batch
            .handle_message(
                WorkerRequest::MerklizeStorageBatch {
                    prefix,
                    storage_root,
                    slots,
                },
                &MerkleScheduler::new(
                    store.open_trie_read_context(*EMPTY_TRIE_HASH).expect("ctx"),
                    MerkleWorkerBudgets::for_host(6, 6),
                    false,
                    false,
                ),
                SchedulerPhase::ExecPostWarm,
                Some(&counters),
            )
            .expect("handle batch");

        assert_eq!(routed, 10);
        assert!(!did_prefetch);

        let buf_s = shard_single
            .storage_buffer
            .get(&prefix)
            .expect("single buf");
        let buf_b = shard_batch.storage_buffer.get(&prefix).expect("batch buf");
        assert_eq!(buf_s.final_slots.len(), buf_b.final_slots.len());
        for (k, v) in &buf_s.final_slots {
            assert_eq!(buf_b.final_slots.get(k), Some(v));
        }
        assert_eq!(buf_s.unprefetched_keys.len(), buf_b.unprefetched_keys.len());
    }

    #[test]
    fn empty_sharded_storage_batch_is_a_no_op() {
        let store = Store::new("store.db", EngineType::InMemory).expect("store");
        let trie_ctx = store
            .open_trie_read_context(*EMPTY_TRIE_HASH)
            .expect("trie context");
        let scheduler = MerkleScheduler::new(
            trie_ctx.clone(),
            MerkleWorkerBudgets::for_host(1, 1),
            false,
            true,
        );
        let mut shard = ShardState::new(0, trie_ctx, false);

        let work = shard
            .handle_message(
                WorkerRequest::MerklizeStorageBatch {
                    prefix: H256::from_low_u64_be(1),
                    storage_root: *EMPTY_TRIE_HASH,
                    slots: Vec::new(),
                },
                &scheduler,
                SchedulerPhase::ExecPostWarm,
                None,
            )
            .expect("handle empty batch");

        assert_eq!(work, (0, false));
        assert!(shard.storage_buffer.is_empty());
        assert!(shard.storage_tries.is_empty());
        assert!(shard.any_sharded.is_empty());
        assert!(shard.ready_sharded.is_empty());
    }

    #[test]
    fn sharded_batch_leaves_inline_prefetch_remainder_queued() {
        let store = Store::new("store.db", EngineType::InMemory).expect("store");
        let trie_ctx = store
            .open_trie_read_context(*EMPTY_TRIE_HASH)
            .expect("trie context");
        let scheduler = MerkleScheduler::new(
            trie_ctx.clone(),
            MerkleWorkerBudgets::for_host(1, 1),
            false,
            true,
        );
        let mut shard = ShardState::new(0, trie_ctx, false);
        let prefix = H256::from_low_u64_be(1);
        let slots: Vec<_> = (0..(2 * STREAM_STORAGE_FLUSH_BATCH + 1) as u64)
            .map(|key| (H256::from_low_u64_be(key), U256::one()))
            .collect();
        let slot_count = slots.len();

        let work = shard
            .handle_message(
                WorkerRequest::MerklizeStorageBatch {
                    prefix,
                    storage_root: *EMPTY_TRIE_HASH,
                    slots,
                },
                &scheduler,
                SchedulerPhase::ExecWarming,
                None,
            )
            .expect("handle oversized batch");
        assert_eq!(work, (slot_count, true));
        assert_eq!(
            shard.storage_buffer[&prefix].unprefetched_keys.len(),
            STREAM_STORAGE_FLUSH_BATCH + 1,
        );
        assert_eq!(shard.any_sharded.len(), 1);
        assert_eq!(shard.ready_sharded.len(), 1);

        shard
            .run_background_flush_step(&scheduler, SchedulerPhase::ExecWarming, None)
            .expect("prefetch one warming chunk");
        assert_eq!(shard.storage_buffer[&prefix].unprefetched_keys.len(), 1);
        assert_eq!(shard.any_sharded.len(), 1);
        assert!(shard.ready_sharded.is_empty());

        shard
            .run_background_flush_step(&scheduler, SchedulerPhase::ExecPostWarm, None)
            .expect("prefetch post-warm remainder");
        assert!(shard.storage_buffer[&prefix].unprefetched_keys.is_empty());
        assert!(shard.any_sharded.is_empty());
    }

    #[test]
    fn batch_message_with_duplicates_keeps_last_write() {
        let store = Store::new("store.db", EngineType::InMemory).expect("store");
        let trie_ctx = store
            .open_trie_read_context(*EMPTY_TRIE_HASH)
            .expect("trie_ctx");
        let scheduler = MerkleScheduler::new(
            trie_ctx.clone(),
            MerkleWorkerBudgets::for_host(6, 6),
            false,
            false,
        );

        let prefix = H256::from_low_u64_be(0xBB);
        let key = H256::from_low_u64_be(42);
        let slots = vec![
            (key, U256::from(1u64)),
            (key, U256::from(2u64)),
            (key, U256::from(3u64)),
        ];

        let mut shard = ShardState::new(0, trie_ctx, false);
        let counters = SubtrieTestCounters::default();
        shard
            .handle_message(
                WorkerRequest::MerklizeStorageBatch {
                    prefix,
                    storage_root: *EMPTY_TRIE_HASH,
                    slots,
                },
                &scheduler,
                SchedulerPhase::ExecPostWarm,
                Some(&counters),
            )
            .expect("handle batch dup");

        let buf = shard.storage_buffer.get(&prefix).expect("buf");
        assert_eq!(buf.final_slots.len(), 1);
        assert_eq!(*buf.final_slots.get(&key).expect("key"), U256::from(3u64));
        assert_eq!(buf.unprefetched_keys.len(), 1);
    }

    #[test]
    fn deferred_inline_prefetch_enqueues_instead_of_blocking() {
        let store = Store::new("store.db", EngineType::InMemory).expect("store");
        let trie_ctx = store
            .open_trie_read_context(*EMPTY_TRIE_HASH)
            .expect("trie_ctx");
        let mut shard = ShardState::new(0, trie_ctx, false);

        let prefix = H256::from_low_u64_be(0xCC);
        for i in 0..STREAM_STORAGE_FLUSH_BATCH {
            let prefetched = shard
                .push_sharded_slot(
                    prefix,
                    *EMPTY_TRIE_HASH,
                    H256::from_low_u64_be(i as u64),
                    U256::from(i as u64 + 1),
                    false,
                    None,
                )
                .expect("push deferred");
            assert!(!prefetched, "deferred prefetch must never return true");
        }

        assert!(
            !shard.any_sharded.is_empty(),
            "deferred buffer must be in any_sharded"
        );
        assert!(
            !shard.ready_sharded.is_empty(),
            "deferred buffer must be in ready_sharded"
        );
        let buf = shard.storage_buffer.get(&prefix).expect("buf exists");
        assert_eq!(
            buf.unprefetched_keys.len(),
            STREAM_STORAGE_FLUSH_BATCH,
            "all keys should remain unprefetched when deferred"
        );
    }

    #[test]
    fn inline_prefetch_allowed_clears_unprefetched_keys() {
        let store = Store::new("store.db", EngineType::InMemory).expect("store");
        let trie_ctx = store
            .open_trie_read_context(*EMPTY_TRIE_HASH)
            .expect("trie_ctx");
        let mut shard = ShardState::new(0, trie_ctx, false);

        let prefix = H256::from_low_u64_be(0xDD);
        let mut did_inline = false;
        for i in 0..STREAM_STORAGE_FLUSH_BATCH {
            let prefetched = shard
                .push_sharded_slot(
                    prefix,
                    *EMPTY_TRIE_HASH,
                    H256::from_low_u64_be(i as u64),
                    U256::from(i as u64 + 1),
                    true,
                    None,
                )
                .expect("push allowed");
            did_inline |= prefetched;
        }

        assert!(did_inline, "inline prefetch should fire when allowed");
        let buf = shard.storage_buffer.get(&prefix).expect("buf exists");
        assert_eq!(
            buf.unprefetched_keys.len(),
            0,
            "unprefetched_keys should be drained after inline prefetch"
        );
    }

    #[test]
    fn flush_readiness_peer_prefetch_when_routing_not_finished() {
        let store = Store::new("store.db", EngineType::InMemory).expect("store");
        let trie_ctx = store
            .open_trie_read_context(*EMPTY_TRIE_HASH)
            .expect("trie_ctx");
        let mut shard = ShardState::new(0, trie_ctx, false);

        shard.own_routing_finished = true;

        let prefix = H256::from_low_u64_be(0xEE);
        shard
            .push_sharded_slot(
                prefix,
                *EMPTY_TRIE_HASH,
                H256::from_low_u64_be(1),
                U256::from(1u64),
                true,
                None,
            )
            .expect("push");
        assert!(!shard.any_sharded.is_empty());

        let (still_flush, deferred_flush) =
            shard.flush_readiness(SchedulerPhase::ExecPostWarm, false);
        assert!(
            still_flush,
            "peer shard with buffers should report flush readiness when routing not finished"
        );
        assert!(!deferred_flush);

        let (still_flush_done, _) = shard.flush_readiness(SchedulerPhase::ExecPostWarm, true);
        assert!(
            !still_flush_done,
            "peer shard should not report flush when all routing finished"
        );
    }

    #[test]
    fn flush_readiness_peer_prefetch_respects_warming_phase() {
        let store = Store::new("store.db", EngineType::InMemory).expect("store");
        let trie_ctx = store
            .open_trie_read_context(*EMPTY_TRIE_HASH)
            .expect("trie_ctx");
        let mut shard = ShardState::new(0, trie_ctx, false);

        shard.own_routing_finished = true;

        let prefix = H256::from_low_u64_be(0xFF);
        shard
            .push_sharded_slot(
                prefix,
                *EMPTY_TRIE_HASH,
                H256::from_low_u64_be(1),
                U256::from(1u64),
                true,
                None,
            )
            .expect("push");

        let (still_flush, deferred_flush) =
            shard.flush_readiness(SchedulerPhase::ExecWarming, false);
        assert!(
            !still_flush,
            "sub-threshold buffer should be deferred during ExecWarming"
        );
        assert!(
            deferred_flush,
            "sub-threshold buffer should report deferred during ExecWarming"
        );
    }

    #[tokio::test]
    async fn merkle_scheduler_prefetches_peer_storage_before_final_routing_wakeup() {
        let address = Address::from_low_u64_be(1);
        let prefix = keccak(address);
        let owner = prefix.as_fixed_bytes()[0] >> 4;
        let peer = (owner + 1) & 15;
        let singleton_peer = (owner + 2) & 15;
        let mut peer_keys = (1u64..)
            .map(H256::from_low_u64_be)
            .filter(|key| keccak(*key).as_fixed_bytes()[0] >> 4 == peer);
        let removed_key = peer_keys.next().expect("key in peer shard");
        let unchanged_key = peer_keys.next().expect("another key in peer shard");
        let singleton_key = (1u64..)
            .map(H256::from_low_u64_be)
            .find(|key| keccak(*key).as_fixed_bytes()[0] >> 4 == singleton_peer)
            .expect("singleton key in a different peer shard");
        let peer_slot_count = STREAM_LOCAL_STORAGE_SHARD_THRESHOLD;
        let updates: SeededHashMap<_, _> = peer_keys
            .take(peer_slot_count - 1)
            .map(|key| (key, U256::from(3)))
            .chain([(removed_key, U256::zero()), (singleton_key, U256::from(4))])
            .collect();

        let mut genesis = Genesis::default();
        genesis.alloc.insert(
            address,
            ethrex_common::types::GenesisAccount {
                code: Bytes::new(),
                storage: [
                    (U256::from_big_endian(removed_key.as_bytes()), U256::one()),
                    (
                        U256::from_big_endian(unchanged_key.as_bytes()),
                        U256::from(2),
                    ),
                ]
                .into_iter()
                .collect(),
                balance: U256::one(),
                nonce: 1,
            },
        );
        let mut store = Store::new("store.db", EngineType::InMemory).expect("store");
        store
            .add_initial_state(genesis)
            .await
            .expect("seed parent state");
        let parent_root = store
            .get_block_header(0)
            .expect("header lookup")
            .expect("genesis")
            .state_root;
        let trie_ctx = store
            .open_trie_read_context(parent_root)
            .expect("trie context");
        let mut canonical_trie = trie_ctx.open_state_trie().expect("canonical state trie");
        let canonical = store
            .apply_account_updates_from_trie_batch(
                &mut canonical_trie,
                &[AccountUpdate {
                    address,
                    added_storage: updates.clone(),
                    ..Default::default()
                }],
            )
            .expect("canonical update");
        let canonical_account = canonical_trie
            .get(prefix.as_bytes())
            .expect("account lookup")
            .expect("canonical account");
        let expected_storage_root = AccountState::decode(&canonical_account)
            .expect("decode account")
            .storage_root;

        let scheduler = MerkleScheduler::new(
            trie_ctx.clone(),
            MerkleWorkerBudgets::for_host(1, 1),
            true,
            true,
        );
        let counters = SubtrieTestCounters::default();
        let wait_for = |condition: &dyn Fn(&SchedulerState) -> bool, description: &str| {
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                let state = scheduler.state.lock().expect("scheduler state");
                assert!(state.error.is_none(), "scheduler failed: {:?}", state.error);
                if condition(&state) {
                    break;
                }
                drop(state);
                assert!(
                    Instant::now() < deadline,
                    "timed out waiting for {description}"
                );
                std::thread::yield_now();
            }
        };
        std::thread::scope(|scope| {
            struct AbortGuard<'a>(&'a MerkleScheduler);
            impl Drop for AbortGuard<'_> {
                fn drop(&mut self) {
                    self.0.abort();
                }
            }
            let _guard = AbortGuard(&scheduler);
            scope.spawn(|| run_merkle_worker_loop(&scheduler, 0, Some(&counters)));

            for shard in (0..16).filter(|&shard| shard != owner) {
                scheduler.push_request_unnotified(shard, WorkerRequest::FinishRouting);
                scheduler.push_request_unnotified(shard, WorkerRequest::CollectState);
            }
            scheduler.notify_urgent_mask(!(1 << owner));
            wait_for(
                &|state| {
                    state.sleeping_workers == 1
                        && scheduler.unrouted_shards.load(Ordering::Acquire) == 1
                },
                "all peer shards to finish routing",
            );

            scheduler.push_request_unnotified(
                owner,
                WorkerRequest::ProcessAccount {
                    prefix,
                    parent_state: None,
                    info: None,
                    storage: ProcessAccountStorage::Owned(updates),
                    removed: false,
                    removed_storage: false,
                    has_code: false,
                },
            );
            scheduler.notify_urgent_mask(1 << owner);
            wait_for(
                &|state| {
                    state.sleeping_workers == 1
                        && counters.sharded_idle_flushes.load(Ordering::Acquire) == 2
                },
                "the batched and singleton peer shards to prefetch",
            );
            assert!(!scheduler.all_routing_finished());
            assert_eq!(
                counters.sharded_threshold_flushes.load(Ordering::Acquire),
                0
            );
            {
                let shard = scheduler.shards[peer as usize].lock().expect("peer shard");
                assert!(shard.own_routing_finished);
                assert!(!shard.sharded_collection_started);
                let buffer = &shard.storage_buffer[&prefix];
                assert_eq!(buffer.final_slots.len(), peer_slot_count);
                assert!(buffer.unprefetched_keys.is_empty());
                assert_eq!(shard.storage_tries[&prefix].dirty_slots, 0);
            }

            // Only wake the owner. Its final FinishRouting must wake the parked peer shards.
            scheduler.enter_drain();
            scheduler.push_request_unnotified(owner, WorkerRequest::FinishRouting);
            scheduler.push_request_unnotified(owner, WorkerRequest::CollectState);
            scheduler.notify_urgent_mask(1 << owner);
            wait_for(
                &|state| state.completed_mask == u16::MAX,
                "all shards to collect",
            );
        });

        let mut root = BranchNode::default();
        let mut storage_roots = Vec::new();
        for mut msg in scheduler.take_collected().expect("all 16 shards collected") {
            let index = msg.index as usize;
            root.choices[index] = std::mem::take(&mut msg.subroot.choices[index]);
            storage_roots.extend(msg.storage_roots.into_iter_flat());
        }
        let root = collapse_root_node(&trie_ctx, None, root)
            .expect("collapse state root")
            .expect("non-empty state");
        let state_root = NodeRef::from(root)
            .compute_hash(&NativeCrypto)
            .finalize(&NativeCrypto);
        assert_eq!(state_root, canonical.state_trie_hash);
        assert_eq!(storage_roots, [(prefix, expected_storage_root)]);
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
        let done = Arc::new(AtomicBool::new(false));
        let batch = SpeculativeTrieBatch::new(store, done.clone());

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
            assert_eq!(state.seen_slots.len(), 2);
            assert_eq!(state.pending_slots.len(), 2);
            assert_eq!(state.seen_accounts.len(), 1);
            assert_eq!(state.pending_accounts.len(), 1);
        }

        let wait_drained = |batch: &SpeculativeTrieBatch| {
            let deadline = Instant::now() + Duration::from_secs(5);
            while Instant::now() < deadline {
                let drained = {
                    let state = batch.state.lock().unwrap();
                    state.pending_slots.is_empty() && state.pending_accounts.is_empty()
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
            assert_eq!(state.seen_slots.len(), 2 + SPECULATIVE_TRIE_CHUNK_SLOTS);
        }

        // Per-block cap bounds `seen_slots` / `seen_accounts` before prefix expansion.
        let overflow_slots: Vec<(Address, H256)> = (0..(MAX_SPECULATIVE_TRIE_SLOTS + 64))
            .map(|i| (addr, H256::from_low_u64_be(10_000 + i as u64)))
            .collect();
        let overflow_accounts: Vec<Address> = (0..(MAX_SPECULATIVE_TRIE_ACCOUNTS + 64))
            .map(|i| Address::from_low_u64_be(20_000 + i as u64))
            .collect();
        batch.record(overflow_slots, overflow_accounts);
        {
            let state = batch.state.lock().unwrap();
            assert_eq!(state.seen_slots.len(), MAX_SPECULATIVE_TRIE_SLOTS);
            assert_eq!(state.seen_accounts.len(), MAX_SPECULATIVE_TRIE_ACCOUNTS);
        }

        // Once cancelled (`trie_warm_done = true`), further records are ignored immediately.
        let done_batch = SpeculativeTrieBatch::new(
            Store::new("", ethrex_storage::EngineType::InMemory).unwrap(),
            Arc::new(AtomicBool::new(true)),
        );
        done_batch.record(vec![(addr, slot_a)], vec![addr]);
        {
            let state = done_batch.state.lock().unwrap();
            assert!(state.seen_slots.is_empty());
            assert!(state.seen_accounts.is_empty());
        }
        done.store(true, Ordering::Release);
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
        store.add_block(block.clone()).await.unwrap();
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

    /// A pass by hash taken back when its forkchoice update's write fails SHALL be put
    /// back as it was, while the worker that would run it still runs.
    #[test]
    fn a_pass_by_hash_is_restored_as_it_was() {
        let store = Store::new("", EngineType::InMemory).unwrap();
        let blockchain = Blockchain::default_with_store(store);
        let head = H256::repeat_byte(0x42);
        let generation = {
            let mut state = blockchain.fcu_maintenance.state.lock().unwrap();
            state.generation += 1;
            state.running = true;
            state.pending = Some((state.generation, FcuMaintenanceWork::DeferredHash(head)));
            state.generation
        };
        let (taken_generation, taken) =
            blockchain.invalidate_fcu_pool_maintenance_returning_pending();
        assert_eq!(taken_generation, generation + 1);
        let taken = taken.unwrap();
        assert!(matches!(taken, FcuMaintenanceWork::DeferredHash(hash) if hash == head));

        blockchain.restore_fcu_pool_maintenance_if_unchanged(taken_generation, taken);
        let state = blockchain.fcu_maintenance.state.lock().unwrap();
        assert!(matches!(
            state.pending,
            Some((restored, FcuMaintenanceWork::DeferredHash(hash)))
                if restored == taken_generation && hash == head
        ));
    }

    #[test]
    fn drop_queue_falls_back_inline_on_spawn_failure() {
        let queue = DropQueue::new_with_spawner(4, 2, 1024, |_inner| {
            Err(std::io::Error::other("simulated thread spawn failure"))
        });
        assert!(queue.is_closed());

        struct DropFlag(Arc<AtomicBool>);
        impl Drop for DropFlag {
            fn drop(&mut self) {
                self.0.store(true, Ordering::SeqCst);
            }
        }

        let light = Arc::new(AtomicBool::new(false));
        let heavy = Arc::new(AtomicBool::new(false));
        let estimator_called = Arc::new(AtomicBool::new(false));
        queue.defer_with_bytes(DropFlag(Arc::clone(&light)), 64);
        queue.defer_heavy_with(DropFlag(Arc::clone(&heavy)), |_, _| {
            estimator_called.store(true, Ordering::SeqCst);
            Some(64)
        });
        assert!(light.load(Ordering::SeqCst));
        assert!(heavy.load(Ordering::SeqCst));
        assert!(
            !estimator_called.load(Ordering::SeqCst),
            "closed queue must skip sizing walk on heavy fallback"
        );
        assert_eq!(queue.heavy_in_flight(), 0);
        assert_eq!(queue.bytes_in_flight(), 0);
    }

    #[test]
    fn drop_queue_heavy_and_byte_caps_enforced_and_held_through_drop() {
        use std::sync::mpsc::{SyncSender, sync_channel};
        let queue = DropQueue::new(8, 1, 1024);
        let submitter_tid = std::thread::current().id();
        let (entered_tx, entered_rx) = sync_channel::<()>(1);
        let (release_tx, release_rx) = sync_channel::<()>(1);
        let first_done = Arc::new(AtomicBool::new(false));
        let second_inline = Arc::new(AtomicBool::new(false));
        let oversized_inline = Arc::new(AtomicBool::new(false));

        struct BlockingDrop {
            submitter_tid: std::thread::ThreadId,
            entered_tx: SyncSender<()>,
            release_rx: std::sync::mpsc::Receiver<()>,
            done: Arc<AtomicBool>,
        }
        impl Drop for BlockingDrop {
            fn drop(&mut self) {
                assert_ne!(
                    std::thread::current().id(),
                    self.submitter_tid,
                    "blocking test payload unexpectedly fell back inline"
                );
                let _ = self.entered_tx.send(());
                let _ = self.release_rx.recv_timeout(Duration::from_secs(5));
                self.done.store(true, Ordering::SeqCst);
            }
        }

        struct InlineDrop(Arc<AtomicBool>);
        impl Drop for InlineDrop {
            fn drop(&mut self) {
                self.0.store(true, Ordering::SeqCst);
            }
        }

        // Oversized payload (> bytes_cap) must drop synchronously even on a light path.
        queue.defer_with_bytes(InlineDrop(Arc::clone(&oversized_inline)), 2048);
        assert!(oversized_inline.load(Ordering::SeqCst));
        assert_eq!(queue.bytes_in_flight(), 0);

        let first_charge =
            ethrex_vm::backends::alloc_size_bound(core::mem::size_of::<BlockingDrop>()) + 600;
        queue.defer_heavy_with_bytes(
            BlockingDrop {
                submitter_tid,
                entered_tx,
                release_rx,
                done: Arc::clone(&first_done),
            },
            600,
        );
        entered_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("worker did not enter BlockingDrop::drop in time");
        assert_eq!(
            queue.heavy_in_flight(),
            1,
            "heavy permit must stay held while payload Drop::drop is executing"
        );
        assert_eq!(
            queue.bytes_in_flight(),
            first_charge,
            "byte reservation must include boxed payload layout and stay held through Drop::drop"
        );

        // Second heavy item exceeds heavy_cap=1 and must drop synchronously without leaking bytes.
        queue.defer_heavy_with_bytes(InlineDrop(Arc::clone(&second_inline)), 100);
        assert!(
            second_inline.load(Ordering::SeqCst),
            "over-cap heavy drop must fall back synchronously"
        );
        assert_eq!(queue.heavy_in_flight(), 1);
        assert_eq!(queue.bytes_in_flight(), first_charge);

        // Light item that would exceed remaining bytes_cap must drop inline.
        let light_over_bytes = Arc::new(AtomicBool::new(false));
        queue.defer_with_bytes(InlineDrop(Arc::clone(&light_over_bytes)), 500);
        assert!(light_over_bytes.load(Ordering::SeqCst));
        assert_eq!(queue.bytes_in_flight(), first_charge);

        // Byte-rejected heavy drop must release its heavy permit BEFORE running inline Drop::drop.
        let permit_observed_during_inline = Arc::new(AtomicUsize::new(usize::MAX));
        struct ObservePermitOnDrop {
            inner: Arc<DropQueueInner>,
            observed: Arc<AtomicUsize>,
        }
        impl Drop for ObservePermitOnDrop {
            fn drop(&mut self) {
                self.observed.store(
                    self.inner
                        .state
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .heavy_in_flight,
                    Ordering::SeqCst,
                );
            }
        }
        let permit_check_queue = DropQueue::new(4, 1, 256);
        permit_check_queue.defer_heavy_with_bytes(
            ObservePermitOnDrop {
                inner: Arc::clone(&permit_check_queue.inner),
                observed: Arc::clone(&permit_observed_during_inline),
            },
            1024,
        );
        assert_eq!(
            permit_observed_during_inline.load(Ordering::SeqCst),
            0,
            "byte-rejected heavy drop must release its heavy permit before inline destruction"
        );

        // Unblock the worker and wait for both permit and byte reservation to return to 0.
        release_tx
            .send(())
            .expect("release channel receiver dropped");
        let deadline = Instant::now() + Duration::from_secs(5);
        while queue.heavy_in_flight() != 0 || queue.bytes_in_flight() != 0 {
            assert!(
                Instant::now() < deadline,
                "timed out waiting for drop permit and byte budget release"
            );
            std::thread::yield_now();
        }
        assert!(first_done.load(Ordering::SeqCst));
    }

    #[test]
    fn drop_queue_full_and_disconnected_channels_drop_inline_and_refund_permits() {
        // Queue with cap=1 and no worker thread so the first item fills the queue.
        let queue = DropQueue::new_with_spawner(1, 4, 4096, |_inner| Ok(()));

        struct DropFlag(Arc<AtomicBool>);
        impl Drop for DropFlag {
            fn drop(&mut self) {
                self.0.store(true, Ordering::SeqCst);
            }
        }

        // Fill the single queue slot with a lightweight item.
        let queued = Arc::new(AtomicBool::new(false));
        let light_charge =
            ethrex_vm::backends::alloc_size_bound(core::mem::size_of::<DropFlag>()) + 128;
        queue.defer_with_bytes(DropFlag(Arc::clone(&queued)), 128);
        assert!(!queued.load(Ordering::SeqCst));
        assert_eq!(queue.bytes_in_flight(), light_charge);

        // Queue is now full even though heavy permits and bytes remain: must skip sizing walk,
        // drop inline, and leave permits/bytes unchanged.
        let full_rejected = Arc::new(AtomicBool::new(false));
        let full_estimator_called = Arc::new(AtomicBool::new(false));
        queue.defer_heavy_with(DropFlag(Arc::clone(&full_rejected)), |_, _| {
            full_estimator_called.store(true, Ordering::SeqCst);
            Some(256)
        });
        assert!(full_rejected.load(Ordering::SeqCst));
        assert!(
            !full_estimator_called.load(Ordering::SeqCst),
            "full queue must short-circuit before running heavy estimator"
        );
        assert_eq!(queue.heavy_in_flight(), 0);
        assert_eq!(queue.bytes_in_flight(), light_charge);

        // Closing the queue (simulating worker exit / un-disposable panic) must reject future
        // drops before running the estimator.
        {
            let mut state = queue.inner.state.lock().unwrap_or_else(|e| e.into_inner());
            state.closed = true;
            state.queue.clear();
            state.bytes_in_flight = 0;
        }
        assert!(queued.load(Ordering::SeqCst));
        assert_eq!(queue.bytes_in_flight(), 0);
        let closed_rejected = Arc::new(AtomicBool::new(false));
        let closed_estimator_called = Arc::new(AtomicBool::new(false));
        queue.defer_heavy_with(DropFlag(Arc::clone(&closed_rejected)), |_, _| {
            closed_estimator_called.store(true, Ordering::SeqCst);
            Some(256)
        });
        assert!(closed_rejected.load(Ordering::SeqCst));
        assert!(!closed_estimator_called.load(Ordering::SeqCst));
        assert_eq!(queue.heavy_in_flight(), 0);
        assert_eq!(queue.bytes_in_flight(), 0);
    }

    #[test]
    fn drop_queue_contains_panicking_destructor_and_continues_processing() {
        use std::sync::mpsc::{SyncSender, sync_channel};
        let queue = DropQueue::new(8, 2, 4096);
        let submitter_tid = std::thread::current().id();
        let (tid_tx, tid_rx) = sync_channel::<std::thread::ThreadId>(4);

        struct ReportTid(SyncSender<std::thread::ThreadId>);
        impl Drop for ReportTid {
            fn drop(&mut self) {
                let _ = self.0.send(std::thread::current().id());
            }
        }

        struct PanickingDrop;
        impl Drop for PanickingDrop {
            fn drop(&mut self) {
                panic!("simulated panicking destructor");
            }
        }

        // First establish the worker thread's identity.
        queue.defer_with_bytes(ReportTid(tid_tx.clone()), 64);
        let worker_tid = tid_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("drop worker did not run initial probe");
        assert_ne!(worker_tid, submitter_tid);

        // Submit a panicking destructor that moves owned state into its panic payload, and verify
        // that both heavy and byte permits stay held until the panic payload itself is disposed.
        let payload_heavy_observed = Arc::new(AtomicUsize::new(0));
        let payload_bytes_observed = Arc::new(AtomicUsize::new(0));
        struct PanicPayloadObserver {
            inner: Arc<DropQueueInner>,
            observed_heavy: Arc<AtomicUsize>,
            observed_bytes: Arc<AtomicUsize>,
        }
        impl Drop for PanicPayloadObserver {
            fn drop(&mut self) {
                let state = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
                self.observed_heavy
                    .store(state.heavy_in_flight, Ordering::SeqCst);
                self.observed_bytes
                    .store(state.bytes_in_flight, Ordering::SeqCst);
            }
        }
        struct PanicMovingPayload(Option<PanicPayloadObserver>);
        impl Drop for PanicMovingPayload {
            fn drop(&mut self) {
                if let Some(observer) = self.0.take() {
                    std::panic::panic_any(observer);
                }
            }
        }
        queue.defer_heavy_with_bytes(
            PanicMovingPayload(Some(PanicPayloadObserver {
                inner: Arc::clone(&queue.inner),
                observed_heavy: Arc::clone(&payload_heavy_observed),
                observed_bytes: Arc::clone(&payload_bytes_observed),
            })),
            512,
        );
        queue.defer_heavy_with_bytes(ReportTid(tid_tx.clone()), 256);
        let after_panic_tid = tid_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("drop worker must stay alive and process subsequent items after a panic");
        assert_eq!(
            after_panic_tid, worker_tid,
            "post-panic item must run on the surviving drop worker thread, not inline"
        );
        assert!(
            payload_heavy_observed.load(Ordering::SeqCst) >= 1,
            "heavy permit must stay held while disposing caught panic payload"
        );
        assert!(
            payload_bytes_observed.load(Ordering::SeqCst) >= 512,
            "byte permit must stay held while disposing caught panic payload"
        );

        // Submit one more item AFTER receiving `after_panic_tid` so a receiver-drain drop on
        // worker exit could not possibly satisfy this check.
        queue.defer_with_bytes(ReportTid(tid_tx), 64);
        let third_tid = tid_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("drop worker receive loop must still be alive after post-panic item");
        assert_eq!(third_tid, worker_tid);

        let deadline = Instant::now() + Duration::from_secs(5);
        while queue.heavy_in_flight() != 0 || queue.bytes_in_flight() != 0 {
            assert!(Instant::now() < deadline);
            std::thread::yield_now();
        }

        // Inline fallback on a full queue uses the same unwind policy as all other inline
        // fallbacks while leaving both heavy permit and byte reservation unchanged.
        let full_queue = DropQueue::new_with_spawner(1, 2, 4096, |_inner| Ok(()));
        let expected_remaining =
            ethrex_vm::backends::alloc_size_bound(core::mem::size_of::<usize>()) + 64;
        full_queue.defer_with_bytes(42usize, 64);
        let full_unwind = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            full_queue.defer_heavy_with_bytes(PanickingDrop, 512);
        }));
        assert!(full_unwind.is_err());
        assert_eq!(full_queue.heavy_in_flight(), 0);
        assert_eq!(full_queue.bytes_in_flight(), expected_remaining);
    }

    #[test]
    fn deferred_teardown_releases_snapshots_while_drop_worker_blocked() {
        use ethrex_trie::{Nibbles, TrieDB, TrieError};
        use ethrex_vm::backends::LevmDatabase;
        use std::sync::mpsc::{SyncSender, sync_channel};

        struct SentinelDb {
            dropped: Arc<AtomicBool>,
        }
        impl Drop for SentinelDb {
            fn drop(&mut self) {
                self.dropped.store(true, Ordering::SeqCst);
            }
        }
        impl LevmDatabase for SentinelDb {
            fn get_account_state(
                &self,
                _address: Address,
            ) -> Result<AccountState, ethrex_vm::backends::errors::DatabaseError> {
                Ok(AccountState::default())
            }
            fn get_storage_value(
                &self,
                _address: Address,
                _key: H256,
            ) -> Result<U256, ethrex_vm::backends::errors::DatabaseError> {
                Ok(U256::zero())
            }
            fn get_block_hash(
                &self,
                _block_number: u64,
            ) -> Result<H256, ethrex_vm::backends::errors::DatabaseError> {
                Ok(H256::zero())
            }
            fn get_chain_config(
                &self,
            ) -> Result<ethrex_common::types::ChainConfig, ethrex_vm::backends::errors::DatabaseError>
            {
                Ok(ethrex_common::types::ChainConfig::default())
            }
            fn get_account_code(
                &self,
                _code_hash: H256,
            ) -> Result<ethrex_common::types::Code, ethrex_vm::backends::errors::DatabaseError>
            {
                Ok(ethrex_common::types::Code::default())
            }
            fn get_code_metadata(
                &self,
                _code_hash: H256,
            ) -> Result<
                ethrex_common::types::CodeMetadata,
                ethrex_vm::backends::errors::DatabaseError,
            > {
                Ok(ethrex_common::types::CodeMetadata { length: 0 })
            }
        }

        struct SentinelTrieDb {
            dropped: Arc<AtomicBool>,
        }
        impl Drop for SentinelTrieDb {
            fn drop(&mut self) {
                self.dropped.store(true, Ordering::SeqCst);
            }
        }
        impl TrieDB for SentinelTrieDb {
            fn get(&self, _key: Nibbles) -> Result<Option<Vec<u8>>, TrieError> {
                Ok(None)
            }
            fn put_batch(&self, _key_values: Vec<(Nibbles, Vec<u8>)>) -> Result<(), TrieError> {
                Ok(())
            }
        }

        struct Blocker {
            submitter_tid: std::thread::ThreadId,
            entered_tx: SyncSender<()>,
            release_rx: std::sync::mpsc::Receiver<()>,
        }
        impl Drop for Blocker {
            fn drop(&mut self) {
                assert_ne!(std::thread::current().id(), self.submitter_tid);
                let _ = self.entered_tx.send(());
                let _ = self.release_rx.recv_timeout(Duration::from_secs(5));
            }
        }

        let queue = DropQueue::new(8, 2, MAX_PENDING_DROP_BYTES);
        let submitter_tid = std::thread::current().id();
        let (entered_tx, entered_rx) = sync_channel::<()>(1);
        let (release_tx, release_rx) = sync_channel::<()>(1);
        queue.defer_with_bytes(
            Blocker {
                submitter_tid,
                entered_tx,
                release_rx,
            },
            64,
        );
        entered_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("drop worker did not block in time");

        let db_dropped = Arc::new(AtomicBool::new(false));
        let trie_db_dropped = Arc::new(AtomicBool::new(false));
        let base_db = Arc::new(SentinelDb {
            dropped: Arc::clone(&db_dropped),
        });
        let mut vm = Evm::new_from_db_for_l1(base_db, ethrex_crypto::native_crypto_arc());
        let original_store = vm.db.store.clone();
        let block_cache = Arc::new(CachingDatabase::new(original_store.clone(), false));
        let caching_store: Arc<dyn LevmDatabase> = Arc::new(block_cache.direct_flat_view());
        vm.db.store = caching_store;

        let mut trie = Trie::new(Box::new(SentinelTrieDb {
            dropped: Arc::clone(&trie_db_dropped),
        }));
        trie.insert(vec![0xaa, 0xbb], vec![0x11; 40])
            .expect("in-memory trie insert failed");

        // Exercise the exact production teardown helpers while the drop worker is blocked.
        teardown_pipeline_caches(vm, original_store, block_cache, None, &queue);
        queue.defer_trie(trie);

        assert!(
            db_dropped.load(Ordering::SeqCst),
            "backing VM/CachingDatabase store must drop synchronously while drop worker is blocked"
        );
        assert!(
            trie_db_dropped.load(Ordering::SeqCst),
            "backing TrieDB must drop synchronously while drop worker is blocked"
        );
        assert_eq!(queue.heavy_in_flight(), 1);

        release_tx
            .send(())
            .expect("release channel receiver dropped");
        let deadline = Instant::now() + Duration::from_secs(5);
        while queue.heavy_in_flight() != 0 || queue.bytes_in_flight() != 0 {
            assert!(Instant::now() < deadline);
            std::thread::yield_now();
        }
    }

    #[test]
    fn try_defer_merkle_garbage_caches_bytes_off_lock_and_defer_root_with_bytes_enforces_caps() {
        // Single-leaf trie is recognized as a strictly-O(1) trivial inline drop.
        let mut leaf_trie = Trie::new_temp();
        leaf_trie
            .insert_untracked(vec![0x01; 32], vec![0xAA; 16])
            .expect("leaf insert");
        let leaf_drop = PendingWorkerDrop::from_trie(leaf_trie);
        assert!(leaf_drop.is_trivial_inline_drop());

        // Multi-node trie is non-trivial, requires a walk once, and caches its byte charge.
        let mut multi_trie = Trie::new_temp();
        for i in 0u8..16 {
            multi_trie
                .insert_untracked(vec![i; 32], vec![i; 24])
                .expect("insert");
        }
        let expected_bytes = multi_trie
            .root
            .estimated_in_memory_bytes_bounded(usize::MAX)
            .expect("multi trie bytes");
        let mut drop_item = PendingWorkerDrop::from_trie(multi_trie);
        assert!(!drop_item.is_trivial_inline_drop());
        assert!(matches!(
            drop_item.fast_estimated_bytes(),
            PendingDropFastBytes::NeedsWalk
        ));
        assert_eq!(
            drop_item.estimate_and_cache_bytes_bounded(usize::MAX),
            Some(expected_bytes)
        );
        assert!(matches!(
            drop_item.fast_estimated_bytes(),
            PendingDropFastBytes::Exact(b) if b == expected_bytes
        ));

        // When admitted to a paused queue, `try_defer_merkle_garbage` charges exact bytes and
        // rejects without leaking `estimators_in_flight` when full or over-budget.
        let box_overhead =
            ethrex_vm::backends::alloc_size_bound(core::mem::size_of::<PendingWorkerDrop>());
        let paused = DropQueue::new_with_spawner(1, 2, box_overhead + expected_bytes, |_| Ok(()));
        assert!(paused.try_defer_merkle_garbage(drop_item).is_ok());
        assert_eq!(paused.bytes_in_flight(), box_overhead + expected_bytes);

        let mut second_trie = Trie::new_temp();
        for i in 0u8..4 {
            second_trie
                .insert_untracked(vec![i + 32; 32], vec![i; 16])
                .expect("insert");
        }
        let second_item = PendingWorkerDrop::from_trie(second_trie);
        let (rejected, reason) = paused
            .try_defer_merkle_garbage(second_item)
            .expect_err("full queue must reject");
        assert_eq!(reason, DropRejectReason::QueueFullOrClosed);
        assert_eq!(paused.bytes_in_flight(), box_overhead + expected_bytes);
        drop(rejected);

        // Exercise the off-lock estimator reservation + release path: submit an uncached
        // multi-node item to a queue with a free slot (`cap = 2`, `estimator_cap = 1`) whose
        // byte budget is 1 byte too small, verify rejection releases `estimators_in_flight`, and
        // confirm a subsequent uncached item that fits can still reserve the estimator and admit.
        let mut oversized_trie = Trie::new_temp();
        for i in 0u8..12 {
            oversized_trie
                .insert_untracked(vec![i; 32], vec![i; 24])
                .expect("insert");
        }
        let oversized_bytes = oversized_trie
            .root
            .estimated_in_memory_bytes_bounded(usize::MAX)
            .expect("oversized bytes");
        let tight_queue =
            DropQueue::new_with_spawner(2, 1, box_overhead + oversized_bytes - 1, |_| Ok(()));
        let (over_rejected, over_reason) = tight_queue
            .try_defer_merkle_garbage(PendingWorkerDrop::from_trie(oversized_trie))
            .expect_err("over-budget uncached trie must reject after off-lock estimation");
        assert_eq!(over_reason, DropRejectReason::OverBudget);
        assert_eq!(tight_queue.bytes_in_flight(), 0);
        drop(over_rejected);

        let mut small_multi = Trie::new_temp();
        for i in 0u8..3 {
            small_multi
                .insert_untracked(vec![i + 64; 32], vec![i; 16])
                .expect("insert");
        }
        let small_bytes = small_multi
            .root
            .estimated_in_memory_bytes_bounded(usize::MAX)
            .expect("small multi bytes");
        assert!(
            tight_queue
                .try_defer_merkle_garbage(PendingWorkerDrop::from_trie(small_multi))
                .is_ok(),
            "released estimator reservation must allow a subsequent uncached trie to admit"
        );
        assert_eq!(tight_queue.bytes_in_flight(), box_overhead + small_bytes);

        // Verify retained capacity of an emptied `stack` (after `advance()` pops the last node
        // while tombstones remain) is charged on the fast path.
        let mut stack_item = PendingWorkerDrop::TrieNodes {
            root: NodeRef::default(),
            stack: Vec::with_capacity(8),
            tombstones: std::iter::once(H256::from_low_u64_be(1)).collect(),
            size_cache: CachedDropSize::Unknown,
        };
        let expected_stack_cap_bytes = 8 * core::mem::size_of::<NodeRef>() + 48;
        assert!(matches!(
            stack_item.fast_estimated_bytes(),
            PendingDropFastBytes::Exact(b) if b == expected_stack_cap_bytes
        ));
        assert!(stack_item.advance(1));

        // `defer_root_with_bytes` charges exact precomputed bytes and falls back inline when
        // over cap without altering queue accounting.
        let mut root_trie = Trie::new_temp();
        for i in 0u8..8 {
            root_trie
                .insert_untracked(vec![i; 32], vec![i; 16])
                .expect("insert");
        }
        let root_ref = std::mem::take(&mut root_trie.root);
        let root_bytes = root_ref
            .estimated_in_memory_bytes_bounded(usize::MAX)
            .expect("root bytes");
        let root_queue = DropQueue::new_with_spawner(2, 2, root_bytes, |_| Ok(()));
        root_queue.defer_root_with_bytes(root_ref, root_bytes);
        assert_eq!(root_queue.bytes_in_flight(), root_bytes);
        // Second root exceeds remaining byte budget and drops inline cleanly.
        let mut extra_trie = Trie::new_temp();
        extra_trie
            .insert_untracked(vec![0xFF; 32], vec![1; 16])
            .expect("insert");
        let extra_root = std::mem::take(&mut extra_trie.root);
        root_queue.defer_root_with_bytes(extra_root, 1);
        assert_eq!(root_queue.bytes_in_flight(), root_bytes);
    }

    #[test]
    fn correlation_sampling_prioritizes_tails_backlog_queue_heavy_and_periodic() {
        assert_eq!(
            correlation_sample_reason(1, 10_000_000, 12.0, Some(0.2), Some(0), 0.0),
            None
        );
        assert_eq!(
            correlation_sample_reason(1, 10_000_000, 12.0, Some(0.2), None, 0.0),
            None
        );
        assert_eq!(
            correlation_sample_reason(16, 10_000_000, 12.0, Some(0.2), Some(0), 0.0),
            Some("periodic")
        );
        assert_eq!(
            correlation_sample_reason(1, 35_000_000, 12.0, Some(0.2), Some(0), 0.0),
            Some("heavy_gas")
        );
        assert_eq!(
            correlation_sample_reason(1, 10_000_000, 12.0, Some(5.0), Some(0), 0.0),
            Some("queue_wait")
        );
        assert_eq!(
            correlation_sample_reason(1, 10_000_000, 12.0, Some(0.2), Some(1), 0.0),
            Some("persist_backlog")
        );
        assert_eq!(
            correlation_sample_reason(1, 10_000_000, 12.0, Some(0.2), None, 0.5),
            Some("persist_backlog")
        );
        assert_eq!(
            correlation_sample_reason(1, 40_000_000, 50.0, Some(10.0), Some(2), 1.0),
            Some("tail")
        );
    }

    #[test]
    fn pipeline_timings_partitions_total_ms_and_uses_worker_start_and_end_timestamps() {
        let base = Instant::now();
        let setup_start = base;
        let start = base + Duration::from_millis(10);
        let validated = start + Duration::from_millis(2);
        let exec_merkle_start = validated;
        // 4ms of pre-start BAL prefetch / thread spawn before the merkle worker starts,
        // and VM execution starts at +4ms too.
        let exec_start = exec_merkle_start + Duration::from_millis(4);
        let merkle_start = exec_merkle_start + Duration::from_millis(4);
        // VM returns at +18ms; post-VM receipt/BAL checks finish at +20ms.
        let vm_exec_end = exec_merkle_start + Duration::from_millis(18);
        let exec_end = exec_merkle_start + Duration::from_millis(20);
        // Merkle finishes 5ms after exec (14ms pure VM overlap, 21ms actual merkle).
        let merkle_end = exec_end + Duration::from_millis(5);
        // Warmer started 10ms after exec_merkle_start and ran 13ms -> finished 3ms LATE.
        let warmer_end = exec_end + Duration::from_millis(3);
        let stored = merkle_end + Duration::from_millis(7);

        let t = PipelineTimings::from_instants(
            30_000_000,
            setup_start,
            Some((Duration::from_millis(13), warmer_end)),
            [
                start,
                validated,
                exec_merkle_start,
                exec_start,
                vm_exec_end,
                merkle_start,
                exec_end,
                merkle_end,
                stored,
            ],
        );
        assert!((t.setup_ms - 10.0).abs() < 0.01);
        assert!((t.validate_ms - 2.0).abs() < 0.01);
        assert!((t.exec_ms - 20.0).abs() < 0.01);
        assert!((t.merkle_start_delay_ms - 4.0).abs() < 0.01);
        assert!((t.merkle_concurrent_ms - 14.0).abs() < 0.01);
        assert!((t.merkle_drain_ms - 5.0).abs() < 0.01);
        assert!((t.store_ms - 7.0).abs() < 0.01);
        assert!((t.warmer_ms - 13.0).abs() < 0.01);
        // Warmer finished 3ms AFTER exec_end even though warmer_ms (13) < exec_ms (20).
        assert!((t.warmer_early_ms - (-3.0)).abs() < 0.01);
        // setup (10) + validate (2) + exec (20) + drain (5) + store (7) == 44 ms
        assert!((t.total_ms - 44.0).abs() < 0.01);

        // When merkle finishes *before* VM returns, merkle_drain_ms must be 0, overlap is
        // 100%, post-exec cleanup/store goes to store_ms, and an early warmer reports +ms.
        let early_merkle_end = exec_merkle_start + Duration::from_millis(15);
        let early_warmer_end = exec_end - Duration::from_millis(4);
        let stored_after_exec = exec_end + Duration::from_millis(6);
        let t2 = PipelineTimings::from_instants(
            30_000_000,
            setup_start,
            Some((Duration::from_millis(12), early_warmer_end)),
            [
                start,
                validated,
                exec_merkle_start,
                exec_start,
                vm_exec_end,
                merkle_start,
                exec_end,
                early_merkle_end,
                stored_after_exec,
            ],
        );
        assert!((t2.merkle_concurrent_ms - 11.0).abs() < 0.01);
        assert!((t2.merkle_drain_ms - 0.0).abs() < 0.01);
        assert!((t2.overlap_pct - 100.0).abs() < 0.01);
        assert!((t2.store_ms - 6.0).abs() < 0.01);
        assert!((t2.warmer_early_ms - 4.0).abs() < 0.01);
        assert!((t2.total_ms - 38.0).abs() < 0.01);
        assert!(
            ((t2.setup_ms + t2.validate_ms + t2.exec_ms + t2.merkle_drain_ms + t2.store_ms)
                - t2.total_ms)
                .abs()
                < 0.01
        );

        // If the merkleizer runs and finishes *before* VM execution starts, overlap must be 0%.
        let pre_vm_merkle_start = exec_merkle_start + Duration::from_millis(1);
        let pre_vm_merkle_end = exec_merkle_start + Duration::from_millis(3);
        let delayed_exec_start = exec_merkle_start + Duration::from_millis(5);
        let t3 = PipelineTimings::from_instants(
            30_000_000,
            setup_start,
            None,
            [
                start,
                validated,
                exec_merkle_start,
                delayed_exec_start,
                vm_exec_end,
                pre_vm_merkle_start,
                exec_end,
                pre_vm_merkle_end,
                stored_after_exec,
            ],
        );
        assert!((t3.merkle_concurrent_ms - 0.0).abs() < 0.01);
        assert!((t3.overlap_pct - 0.0).abs() < 0.01);

        // If the merkleizer runs strictly *after* VM execution returns (during post-VM
        // gas/receipt/BAL checks before `exec_end`), VM overlap must also be 0%.
        let post_vm_merkle_start = vm_exec_end + Duration::from_millis(1);
        let post_vm_merkle_end = exec_end;
        let t4 = PipelineTimings::from_instants(
            30_000_000,
            setup_start,
            None,
            [
                start,
                validated,
                exec_merkle_start,
                exec_start,
                vm_exec_end,
                post_vm_merkle_start,
                exec_end,
                post_vm_merkle_end,
                stored_after_exec,
            ],
        );
        assert!((t4.merkle_concurrent_ms - 0.0).abs() < 0.01);
        assert!((t4.overlap_pct - 0.0).abs() < 0.01);
    }

    #[tokio::test]
    async fn telemetry_active_and_store_persist_telemetry_gate_consistently() {
        let store_off = Store::new("", EngineType::InMemory).unwrap();
        let bc_off = Blockchain::new(
            store_off.clone(),
            BlockchainOptions {
                perf_logs_enabled: false,
                mempool_prewarm_enabled: false,
                ..Default::default()
            },
        );
        assert_eq!(bc_off.telemetry_active(), BLOCK_METRICS_ENABLED);
        assert_eq!(
            store_off.persist_stats().is_telemetry_enabled(),
            BLOCK_METRICS_ENABLED
        );

        // When telemetry is disabled (no `metrics` feature and `perf_logs_enabled = false`),
        // a real block import through `add_block_pipeline` must leave persist stats at zero.
        #[cfg(not(feature = "metrics"))]
        {
            use crate::payload::{BuildPayloadArgs, create_payload};
            use ethrex_common::types::{DEFAULT_BUILDER_GAS_CEIL, Genesis};

            let genesis_path = std::path::Path::new(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../../fixtures/genesis/execution-api.json"
            ));
            let genesis = Genesis::try_from(genesis_path).expect("load genesis");
            let mut real_store = Store::new("disabled-import", EngineType::InMemory).unwrap();
            real_store.add_initial_state(genesis).await.unwrap();
            let real_bc = Blockchain::new(
                real_store.clone(),
                BlockchainOptions {
                    perf_logs_enabled: false,
                    mempool_prewarm_enabled: false,
                    ..Default::default()
                },
            );
            assert!(!real_bc.telemetry_active());
            assert!(!real_store.persist_stats().is_telemetry_enabled());
            let genesis_header = real_store.get_block_header(0).unwrap().unwrap();
            let template = create_payload(
                &BuildPayloadArgs {
                    parent: genesis_header.hash(),
                    timestamp: genesis_header.timestamp + 12,
                    fee_recipient: Default::default(),
                    random: H256::zero(),
                    withdrawals: Some(Vec::new()),
                    beacon_root: Some(H256::zero()),
                    slot_number: None,
                    version: 1,
                    elasticity_multiplier: ELASTICITY_MULTIPLIER,
                    gas_ceil: DEFAULT_BUILDER_GAS_CEIL,
                },
                &real_store,
                bytes::Bytes::new(),
            )
            .unwrap();
            let built = real_bc.build_payload(template).unwrap();
            real_bc.add_block_pipeline(built.payload, None).unwrap();
            real_store.wait_for_persistence_idle().await.unwrap();
            let snap = real_store.persist_stats().try_snapshot().unwrap();
            assert_eq!(snap.backlog, 0);
            assert_eq!(snap.completed_blocks, 0);
            assert_eq!(snap.last_block_persist, Duration::ZERO);
            assert_eq!(snap.last_block_queue_wait, Duration::ZERO);
        }

        let store_on = Store::new("", EngineType::InMemory).unwrap();
        let bc_on = Blockchain::new(
            store_on.clone(),
            BlockchainOptions {
                perf_logs_enabled: true,
                mempool_prewarm_enabled: false,
                ..Default::default()
            },
        );
        assert!(bc_on.telemetry_active());
        assert!(store_on.persist_stats().is_telemetry_enabled());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn deferred_log_worker_drops_on_busy_or_full_preserves_banner_and_drains_deterministically()
     {
        let base = Instant::now();
        let timings = PipelineTimings::from_instants(0, base, None, [base; 9]);
        let make_perf = |block_number| DeferredPerfLogs {
            gas_used: 21_000,
            gas_limit: 30_000_000,
            block_number,
            block_hash: H256::repeat_byte(block_number as u8),
            transactions_count: 1,
            merkle_queue_length: 0,
            timings,
            correlation: None,
        };
        async fn wait_started(queue: &DeferredLogQueue) {
            let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
            while !queue.started.load(Ordering::Acquire) {
                let notified = queue.idle_notify.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                if queue.started.load(Ordering::Acquire) {
                    break;
                }
                tokio::time::timeout_at(deadline, notified)
                    .await
                    .expect("worker did not finish startup within 5s");
            }
        }

        // 1. Fork/reorg sequence ordering + full/busy drops: queue block 101 *before*
        // Amsterdam activation block 100 (lower height on another fork). Because ordering uses
        // monotonic enqueue sequence rather than block height, the banner MUST NOT jump ahead
        // of block 101 or block 100's own performance log.
        let gate = Arc::new((Mutex::new(false), Condvar::new()));
        let first_entered = Arc::new((Mutex::new(false), Condvar::new()));
        let events = Arc::new(Mutex::new(Vec::<(&'static str, u64)>::new()));
        let emitted_banners = Arc::new(Mutex::new(Vec::<(u64, H256)>::new()));
        let dropped_reports = Arc::new(Mutex::new(Vec::<u64>::new()));

        let gate_bg = Arc::clone(&gate);
        let entered_bg = Arc::clone(&first_entered);
        let events_perf_bg = Arc::clone(&events);
        let events_banner_bg = Arc::clone(&events);
        let banners_bg = Arc::clone(&emitted_banners);
        let dropped_bg = Arc::clone(&dropped_reports);

        let worker = DeferredLogWorker::spawn_with_emitters(
            2,
            Duration::from_secs(2),
            move |perf| {
                events_perf_bg
                    .lock()
                    .unwrap()
                    .push(("perf", perf.block_number));
                if perf.block_number == 1 {
                    {
                        let mut entered = entered_bg.0.lock().unwrap();
                        *entered = true;
                        entered_bg.1.notify_all();
                    }
                    let mut open = gate_bg.0.lock().unwrap();
                    let deadline = Instant::now() + Duration::from_secs(5);
                    while !*open {
                        let remaining = deadline.saturating_duration_since(Instant::now());
                        assert!(!remaining.is_zero(), "test gate timed out");
                        open = gate_bg.1.wait_timeout(open, remaining).unwrap().0;
                    }
                }
            },
            move |n, h| {
                events_banner_bg.lock().unwrap().push(("banner", n));
                banners_bg.lock().unwrap().push((n, h));
            },
            move |count| {
                dropped_bg.lock().unwrap().push(count);
            },
            None,
            None,
        )
        .expect("spawn deferred log worker");
        let drain_handle = worker.drain_handle();
        wait_started(&worker.queue).await;

        assert!(worker.try_enqueue(DeferredBlockLogs {
            perf_logs: Some(make_perf(1)),
            first_amsterdam_block: None,
        }));
        {
            let mut entered = first_entered.0.lock().unwrap();
            let deadline = Instant::now() + Duration::from_secs(5);
            while !*entered {
                let remaining = deadline.saturating_duration_since(Instant::now());
                assert!(
                    !remaining.is_zero(),
                    "worker did not start block 1 within 5s"
                );
                entered = first_entered.1.wait_timeout(entered, remaining).unwrap().0;
            }
        }

        let banner_hash_100 = H256::repeat_byte(0xAA);
        assert!(worker.try_enqueue(DeferredBlockLogs {
            perf_logs: Some(make_perf(101)),
            first_amsterdam_block: None,
        }));
        assert!(worker.try_enqueue(DeferredBlockLogs {
            perf_logs: Some(make_perf(100)),
            first_amsterdam_block: Some((100, banner_hash_100)),
        }));
        assert!(!worker.try_enqueue(DeferredBlockLogs {
            perf_logs: Some(make_perf(102)),
            first_amsterdam_block: None,
        }));
        assert_eq!(worker.queue.dropped.load(Ordering::Relaxed), 1);

        {
            let _held = worker.queue.inner.lock().unwrap();
            assert!(!worker.try_enqueue(DeferredBlockLogs {
                perf_logs: Some(make_perf(103)),
                first_amsterdam_block: None,
            }));
        }
        assert_eq!(worker.queue.dropped.load(Ordering::Relaxed), 2);

        {
            let mut open = gate.0.lock().unwrap();
            *open = true;
            gate.1.notify_all();
        }
        assert!(drain_handle.drain_bounded(Duration::from_secs(5)).await);
        // A final busy-lock drop when the worker is already idle (with no later record or
        // banner) MUST still wake the worker and report the drop before drain completes.
        {
            let _held = worker.queue.inner.lock().unwrap();
            assert!(!worker.try_enqueue(DeferredBlockLogs {
                perf_logs: Some(make_perf(104)),
                first_amsterdam_block: None,
            }));
        }
        assert!(drain_handle.drain_bounded(Duration::from_secs(5)).await);
        drop(worker);

        assert_eq!(
            *events.lock().unwrap(),
            vec![("perf", 1), ("perf", 101), ("perf", 100), ("banner", 100)]
        );
        assert_eq!(
            *emitted_banners.lock().unwrap(),
            vec![(100, banner_hash_100)]
        );
        assert_eq!(dropped_reports.lock().unwrap().iter().sum::<u64>(), 3);

        // 2. Full-ring banner survival with lower fork height: block 201 is queued, block 200
        // (carrying the Amsterdam banner) is dropped by the full ring, yet its banner is
        // emitted *after* block 201 (by enqueue sequence, not height).
        let gate2 = Arc::new((Mutex::new(false), Condvar::new()));
        let entered2 = Arc::new((Mutex::new(false), Condvar::new()));
        let events2 = Arc::new(Mutex::new(Vec::<(&'static str, u64)>::new()));
        let g2_bg = Arc::clone(&gate2);
        let e2_bg = Arc::clone(&entered2);
        let ev2_perf = Arc::clone(&events2);
        let ev2_banner = Arc::clone(&events2);
        let worker2 = DeferredLogWorker::spawn_with_emitters(
            1,
            Duration::from_secs(2),
            move |perf| {
                ev2_perf.lock().unwrap().push(("perf", perf.block_number));
                if perf.block_number == 202 {
                    {
                        let mut entered = e2_bg.0.lock().unwrap();
                        *entered = true;
                        e2_bg.1.notify_all();
                    }
                    let mut open = g2_bg.0.lock().unwrap();
                    let deadline = Instant::now() + Duration::from_secs(5);
                    while !*open {
                        let remaining = deadline.saturating_duration_since(Instant::now());
                        assert!(!remaining.is_zero(), "test gate 2 timed out");
                        open = g2_bg.1.wait_timeout(open, remaining).unwrap().0;
                    }
                }
            },
            move |n, _| {
                ev2_banner.lock().unwrap().push(("banner", n));
            },
            |_| {},
            None,
            None,
        )
        .expect("spawn deferred log worker 2");
        let drain2 = worker2.drain_handle();
        wait_started(&worker2.queue).await;
        assert!(worker2.try_enqueue(DeferredBlockLogs {
            perf_logs: Some(make_perf(202)),
            first_amsterdam_block: None,
        }));
        {
            let mut entered = entered2.0.lock().unwrap();
            let deadline = Instant::now() + Duration::from_secs(5);
            while !*entered {
                let remaining = deadline.saturating_duration_since(Instant::now());
                assert!(!remaining.is_zero(), "worker 2 did not start block 202");
                entered = entered2.1.wait_timeout(entered, remaining).unwrap().0;
            }
        }
        assert!(worker2.try_enqueue(DeferredBlockLogs {
            perf_logs: Some(make_perf(201)),
            first_amsterdam_block: None,
        }));
        let banner_hash_200 = H256::repeat_byte(0xCC);
        assert!(!worker2.try_enqueue(DeferredBlockLogs {
            perf_logs: Some(make_perf(200)),
            first_amsterdam_block: Some((200, banner_hash_200)),
        }));
        assert_eq!(worker2.queue.dropped.load(Ordering::Relaxed), 1);
        {
            let mut open = gate2.0.lock().unwrap();
            *open = true;
            gate2.1.notify_all();
        }
        assert!(drain2.drain_bounded(Duration::from_secs(5)).await);
        drop(worker2);
        assert_eq!(
            *events2.lock().unwrap(),
            vec![("perf", 202), ("perf", 201), ("banner", 200)]
        );

        // 3. Interleaving test: pause the worker *after* dropping `inner` and *before* calling
        // `std::thread::park()`, latch a banner during that window, then release the worker.
        // Wait directly on `delivered_rx` *before* calling `drain_bounded` so a broken enqueue
        // wakeup fails this test immediately instead of being masked by drain.
        let before_park_entered = Arc::new((Mutex::new(false), Condvar::new()));
        let before_park_release = Arc::new((Mutex::new(false), Condvar::new()));
        let hook_fired = Arc::new(AtomicBool::new(false));
        let (delivered_tx, delivered_rx) = std::sync::mpsc::sync_channel::<(u64, H256)>(1);

        let bp_entered = Arc::clone(&before_park_entered);
        let bp_release = Arc::clone(&before_park_release);
        let bp_fired = Arc::clone(&hook_fired);

        let race_worker = DeferredLogWorker::spawn_with_emitters(
            2,
            Duration::from_secs(2),
            |_| {},
            move |n, h| {
                let _ = delivered_tx.send((n, h));
            },
            |_| {},
            Some(Box::new(move || {
                if !bp_fired.swap(true, Ordering::AcqRel) {
                    {
                        let mut entered = bp_entered.0.lock().unwrap();
                        *entered = true;
                        bp_entered.1.notify_all();
                    }
                    let mut release = bp_release.0.lock().unwrap();
                    let deadline = Instant::now() + Duration::from_secs(5);
                    while !*release {
                        let remaining = deadline.saturating_duration_since(Instant::now());
                        assert!(!remaining.is_zero(), "before_park release timed out");
                        release = bp_release.1.wait_timeout(release, remaining).unwrap().0;
                    }
                }
            })),
            None,
        )
        .expect("spawn pre-park race worker");
        let race_drain = race_worker.drain_handle();
        {
            let mut entered = before_park_entered.0.lock().unwrap();
            let deadline = Instant::now() + Duration::from_secs(5);
            while !*entered {
                let remaining = deadline.saturating_duration_since(Instant::now());
                assert!(
                    !remaining.is_zero(),
                    "worker did not reach before_park hook"
                );
                entered = before_park_entered
                    .1
                    .wait_timeout(entered, remaining)
                    .unwrap()
                    .0;
            }
        }
        let race_hash = H256::repeat_byte(0xBB);
        assert!(race_worker.try_enqueue(DeferredBlockLogs {
            perf_logs: None,
            first_amsterdam_block: Some((7, race_hash)),
        }));
        {
            let mut release = before_park_release.0.lock().unwrap();
            *release = true;
            before_park_release.1.notify_all();
        }
        assert_eq!(
            delivered_rx
                .recv_timeout(Duration::from_secs(5))
                .expect("enqueue unpark must wake worker before drain is called"),
            (7, race_hash)
        );
        assert!(race_drain.drain_bounded(Duration::from_secs(5)).await);
        drop(race_worker);

        // 4. Stalled sink + held queue mutex: `drain_bounded` MUST return `false` by its
        // deadline even while `inner` is held, and `Drop` MUST detach promptly instead of
        // hanging `block_executor`.
        let stall_gate = Arc::new((Mutex::new(false), Condvar::new()));
        let stall_entered = Arc::new((Mutex::new(false), Condvar::new()));
        let sg_bg = Arc::clone(&stall_gate);
        let se_bg = Arc::clone(&stall_entered);
        let stalled_worker = DeferredLogWorker::spawn_with_emitters(
            2,
            Duration::from_millis(50),
            move |_| {
                {
                    let mut entered = se_bg.0.lock().unwrap();
                    *entered = true;
                    se_bg.1.notify_all();
                }
                let mut open = sg_bg.0.lock().unwrap();
                let deadline = Instant::now() + Duration::from_secs(5);
                while !*open {
                    let remaining = deadline.saturating_duration_since(Instant::now());
                    if remaining.is_zero() {
                        break;
                    }
                    open = sg_bg.1.wait_timeout(open, remaining).unwrap().0;
                }
            },
            |_, _| {},
            |_| {},
            None,
            None,
        )
        .expect("spawn stalled worker");
        let stalled_drain = stalled_worker.drain_handle();
        wait_started(&stalled_worker.queue).await;
        assert!(stalled_worker.try_enqueue(DeferredBlockLogs {
            perf_logs: Some(make_perf(99)),
            first_amsterdam_block: None,
        }));
        {
            let mut entered = stall_entered.0.lock().unwrap();
            let deadline = Instant::now() + Duration::from_secs(5);
            while !*entered {
                let remaining = deadline.saturating_duration_since(Instant::now());
                assert!(!remaining.is_zero(), "stalled worker did not enter emitter");
                entered = stall_entered.1.wait_timeout(entered, remaining).unwrap().0;
            }
        }
        // Hold `inner` on another OS thread across the drain deadline to prove `drain_bounded`
        // never attempts to lock `inner`.
        let (lock_acquired_tx, lock_acquired_rx) = std::sync::mpsc::sync_channel::<()>(1);
        let (lock_release_tx, lock_release_rx) = std::sync::mpsc::sync_channel::<()>(1);
        let held_queue = Arc::clone(&stalled_worker.queue);
        let lock_holder = std::thread::spawn(move || {
            let _held_inner = held_queue.inner.lock().unwrap();
            let _ = lock_acquired_tx.send(());
            let _ = lock_release_rx.recv();
        });
        lock_acquired_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("helper thread must acquire inner mutex");
        let drain_start = Instant::now();
        assert!(!stalled_drain.drain_bounded(Duration::from_millis(40)).await);
        assert!(
            drain_start.elapsed() < Duration::from_secs(1),
            "drain_bounded exceeded deadline while inner mutex was held"
        );
        let _ = lock_release_tx.send(());
        lock_holder.join().unwrap();
        let drop_start = Instant::now();
        drop(stalled_worker);
        assert!(
            drop_start.elapsed() < Duration::from_secs(1),
            "Drop hung on a stalled log sink instead of detaching"
        );
        // Unblock the detached test thread cleanly before test exit.
        {
            let mut open = stall_gate.0.lock().unwrap();
            *open = true;
            stall_gate.1.notify_all();
        }

        // 5. Stalled sink *without* a prior `drain_bounded` timeout (`abandoned == false`):
        // proves `Drop`'s own bounded `drop_join_timeout` path detaches cleanly rather than
        // hanging `block_executor` teardown.
        let stall_gate2 = Arc::new((Mutex::new(false), Condvar::new()));
        let stall_entered2 = Arc::new((Mutex::new(false), Condvar::new()));
        let sg2_bg = Arc::clone(&stall_gate2);
        let se2_bg = Arc::clone(&stall_entered2);
        let direct_drop_worker = DeferredLogWorker::spawn_with_emitters(
            2,
            Duration::from_millis(40),
            move |_| {
                {
                    let mut entered = se2_bg.0.lock().unwrap();
                    *entered = true;
                    se2_bg.1.notify_all();
                }
                let mut open = sg2_bg.0.lock().unwrap();
                let deadline = Instant::now() + Duration::from_secs(5);
                while !*open {
                    let remaining = deadline.saturating_duration_since(Instant::now());
                    if remaining.is_zero() {
                        break;
                    }
                    open = sg2_bg.1.wait_timeout(open, remaining).unwrap().0;
                }
            },
            |_, _| {},
            |_| {},
            None,
            None,
        )
        .expect("spawn direct-drop stalled worker");
        wait_started(&direct_drop_worker.queue).await;
        assert!(direct_drop_worker.try_enqueue(DeferredBlockLogs {
            perf_logs: Some(make_perf(100)),
            first_amsterdam_block: None,
        }));
        {
            let mut entered = stall_entered2.0.lock().unwrap();
            let deadline = Instant::now() + Duration::from_secs(5);
            while !*entered {
                let remaining = deadline.saturating_duration_since(Instant::now());
                assert!(
                    !remaining.is_zero(),
                    "direct-drop stalled worker did not enter emitter"
                );
                entered = stall_entered2.1.wait_timeout(entered, remaining).unwrap().0;
            }
        }
        assert!(
            !direct_drop_worker.queue.abandoned.load(Ordering::Acquire),
            "abandoned must be false to test Drop's bounded wait path directly"
        );
        let direct_drop_start = Instant::now();
        drop(direct_drop_worker);
        assert!(
            direct_drop_start.elapsed() < Duration::from_secs(1),
            "Drop without prior drain_bounded hung on a stalled log sink"
        );
        {
            let mut open = stall_gate2.0.lock().unwrap();
            *open = true;
            stall_gate2.1.notify_all();
        }

        // 5b. Stalled post-closure TLS destructor: install a thread-local guard on the worker
        // thread whose `Drop` blocks after the worker closure exits. Because `DeferredLogWorker`
        // synchronizes strictly on `exit_state` and never calls untimed `JoinHandle::join()`,
        // `drop(tls_worker)` MUST return promptly without blocking on the TLS destructor.
        let tls_gate = Arc::new((Mutex::new(false), Condvar::new()));
        let tls_entered = Arc::new((Mutex::new(false), Condvar::new()));
        struct StalledTlsGuard {
            entered: Arc<(Mutex<bool>, Condvar)>,
            gate: Arc<(Mutex<bool>, Condvar)>,
        }
        impl Drop for StalledTlsGuard {
            fn drop(&mut self) {
                {
                    let mut entered = self.entered.0.lock().unwrap();
                    *entered = true;
                    self.entered.1.notify_all();
                }
                let mut open = self.gate.0.lock().unwrap();
                let deadline = Instant::now() + Duration::from_secs(5);
                while !*open {
                    let remaining = deadline.saturating_duration_since(Instant::now());
                    if remaining.is_zero() {
                        break;
                    }
                    open = self.gate.1.wait_timeout(open, remaining).unwrap().0;
                }
            }
        }
        thread_local! {
            static STALLED_TLS: std::cell::RefCell<Option<StalledTlsGuard>> =
                const { std::cell::RefCell::new(None) };
        }
        let tls_entered_bg = Arc::clone(&tls_entered);
        let tls_gate_bg = Arc::clone(&tls_gate);
        let tls_worker = DeferredLogWorker::spawn_with_emitters(
            2,
            Duration::from_millis(50),
            move |_| {
                STALLED_TLS.with(|slot| {
                    *slot.borrow_mut() = Some(StalledTlsGuard {
                        entered: Arc::clone(&tls_entered_bg),
                        gate: Arc::clone(&tls_gate_bg),
                    });
                });
            },
            |_, _| {},
            |_| {},
            None,
            None,
        )
        .expect("spawn stalled-tls worker");
        let tls_drain = tls_worker.drain_handle();
        wait_started(&tls_worker.queue).await;
        assert!(tls_worker.try_enqueue(DeferredBlockLogs {
            perf_logs: Some(make_perf(101)),
            first_amsterdam_block: None,
        }));
        assert!(tls_drain.drain_bounded(Duration::from_secs(5)).await);
        let tls_drop_start = Instant::now();
        drop(tls_worker);
        assert!(
            tls_drop_start.elapsed() < Duration::from_secs(1),
            "Drop blocked on post-closure TLS destructor"
        );
        // Confirm the TLS destructor actually ran on the worker thread, then release it cleanly.
        {
            let mut entered = tls_entered.0.lock().unwrap();
            let deadline = Instant::now() + Duration::from_secs(5);
            while !*entered {
                let remaining = deadline.saturating_duration_since(Instant::now());
                assert!(!remaining.is_zero(), "TLS destructor did not run");
                entered = tls_entered.1.wait_timeout(entered, remaining).unwrap().0;
            }
        }
        {
            let mut open = tls_gate.0.lock().unwrap();
            *open = true;
            tls_gate.1.notify_all();
        }

        // 6. Exact idle-transition busy-lock drop interleaving (on multi-thread runtime):
        // After block 1 finishes, `on_idle_lock_hook` pauses the worker *inside* the `inner`
        // mutex right after it observed `ring.is_empty() && !has_banner && dropped == 0`.
        // The producer calls `try_enqueue(block 2)` directly against the worker's held `inner`
        // lock, `drain_bounded` runs concurrently on the second Tokio worker thread, and the
        // drop emitter itself is gated behind `drop_emit_gate` so we verify deterministically
        // that `drain_task` stays pending until the drop emitter is explicitly released.
        let idle_hook_entered = Arc::new((Mutex::new(false), Condvar::new()));
        let idle_hook_release = Arc::new((Mutex::new(false), Condvar::new()));
        let drop_emit_entered = Arc::new((Mutex::new(false), Condvar::new()));
        let drop_emit_gate = Arc::new((Mutex::new(false), Condvar::new()));
        let perf1_emitted = Arc::new(AtomicBool::new(false));
        let idle_hook_fired = Arc::new(AtomicBool::new(false));
        let race_drop_counts = Arc::new(Mutex::new(Vec::<u64>::new()));

        let ih_entered = Arc::clone(&idle_hook_entered);
        let ih_release = Arc::clone(&idle_hook_release);
        let de_entered = Arc::clone(&drop_emit_entered);
        let de_gate = Arc::clone(&drop_emit_gate);
        let p1_bg = Arc::clone(&perf1_emitted);
        let p1_hook = Arc::clone(&perf1_emitted);
        let ih_fired = Arc::clone(&idle_hook_fired);
        let rdc_bg = Arc::clone(&race_drop_counts);

        let race_drop_worker = DeferredLogWorker::spawn_with_emitters(
            2,
            Duration::from_secs(2),
            move |_| {
                p1_bg.store(true, Ordering::Release);
            },
            |_, _| {},
            move |count| {
                {
                    let mut entered = de_entered.0.lock().unwrap();
                    *entered = true;
                    de_entered.1.notify_all();
                }
                let mut open = de_gate.0.lock().unwrap();
                let deadline = Instant::now() + Duration::from_secs(5);
                while !*open {
                    let remaining = deadline.saturating_duration_since(Instant::now());
                    assert!(!remaining.is_zero(), "drop_emit_gate timed out");
                    open = de_gate.1.wait_timeout(open, remaining).unwrap().0;
                }
                rdc_bg.lock().unwrap().push(count);
            },
            None,
            Some(Box::new(move || {
                if p1_hook.load(Ordering::Acquire) && !ih_fired.swap(true, Ordering::AcqRel) {
                    {
                        let mut entered = ih_entered.0.lock().unwrap();
                        *entered = true;
                        ih_entered.1.notify_all();
                    }
                    let mut release = ih_release.0.lock().unwrap();
                    let deadline = Instant::now() + Duration::from_secs(5);
                    while !*release {
                        let remaining = deadline.saturating_duration_since(Instant::now());
                        assert!(!remaining.is_zero(), "idle_lock_hook release timed out");
                        release = ih_release.1.wait_timeout(release, remaining).unwrap().0;
                    }
                }
            })),
        )
        .expect("spawn idle-transition drop race worker");
        let race_drop_drain = race_drop_worker.drain_handle();
        wait_started(&race_drop_worker.queue).await;
        assert!(race_drop_worker.try_enqueue(DeferredBlockLogs {
            perf_logs: Some(make_perf(1)),
            first_amsterdam_block: None,
        }));
        {
            let mut entered = idle_hook_entered.0.lock().unwrap();
            let deadline = Instant::now() + Duration::from_secs(5);
            while !*entered {
                let remaining = deadline.saturating_duration_since(Instant::now());
                assert!(
                    !remaining.is_zero(),
                    "worker did not reach on_idle_lock_hook after block 1"
                );
                entered = idle_hook_entered
                    .1
                    .wait_timeout(entered, remaining)
                    .unwrap()
                    .0;
            }
        }
        assert!(!race_drop_worker.try_enqueue(DeferredBlockLogs {
            perf_logs: Some(make_perf(2)),
            first_amsterdam_block: None,
        }));
        let drain_fut = race_drop_drain.drain_bounded(Duration::from_secs(5));
        tokio::pin!(drain_fut);
        // Poll `drain_fut` directly *before* releasing `on_idle_lock_hook` so its waiter is
        // registered on `idle_notify` when the worker's idle transition notifies.
        let noop_waker = std::task::Waker::noop();
        let mut noop_cx = std::task::Context::from_waker(noop_waker);
        assert!(
            std::future::Future::poll(drain_fut.as_mut(), &mut noop_cx).is_pending(),
            "drain_bounded returned Ready while idle-transition busy-lock drop was pending"
        );
        {
            let mut release = idle_hook_release.0.lock().unwrap();
            *release = true;
            idle_hook_release.1.notify_all();
        }
        // Wait until the worker wakes and pauses *inside* `emit_dropped(1)`.
        {
            let mut entered = drop_emit_entered.0.lock().unwrap();
            let deadline = Instant::now() + Duration::from_secs(5);
            while !*entered {
                let remaining = deadline.saturating_duration_since(Instant::now());
                assert!(!remaining.is_zero(), "worker did not enter drop emitter");
                entered = drop_emit_entered
                    .1
                    .wait_timeout(entered, remaining)
                    .unwrap()
                    .0;
            }
        }
        // Poll `drain_fut` directly while `emit_dropped` is gated: MUST remain `Pending`.
        assert!(
            std::future::Future::poll(drain_fut.as_mut(), &mut noop_cx).is_pending(),
            "drain_bounded returned Ready before the drop emitter finished"
        );
        {
            let mut open = drop_emit_gate.0.lock().unwrap();
            *open = true;
            drop_emit_gate.1.notify_all();
        }
        assert!(
            tokio::time::timeout(Duration::from_secs(5), drain_fut)
                .await
                .expect("drain_bounded did not complete after releasing drop emitter")
        );
        assert_eq!(
            race_drop_counts.lock().unwrap().iter().sum::<u64>(),
            1,
            "drop emitter count must equal 1"
        );
        drop(race_drop_worker);
    }

    /// Verifies Firedancer-style budget-gated `MerkleScheduler` signaling invariants:
    /// - Zero `worker_cv` wakeups when `sleeping_workers == 0` or `active >= phase_budget`.
    /// - Zero redundant wakeups while `pending_wakes` already saturates spare budget/demand.
    /// - Exact `notify_one` counts on partial budget promotion (`ExecWarming -> ExecPostWarm`)
    ///   and single `notify_all` when waking all remaining sleepers (`ExecPostWarm -> Drain`).
    /// - Separate `completion_cv` so worker notifications never wake the coordinator, and
    ///   post-completion `abort()` emits zero redundant broadcasts.
    #[test]
    fn merkle_scheduler_budget_gated_wakeup_counts() {
        let store = Store::new("store.db", EngineType::InMemory).expect("store");
        let trie_ctx = store
            .open_trie_read_context(*EMPTY_TRIE_HASH)
            .expect("open trie_ctx");
        let budgets = MerkleWorkerBudgets::for_host(6, 6);
        assert_eq!(
            budgets,
            MerkleWorkerBudgets {
                exec_warming: 1,
                exec_post_warm: 3,
                drain: 6,
            }
        );

        // 1. Zero wakeups when no workers are parked (`sleeping_workers == 0`).
        {
            let sched = MerkleScheduler::new(trie_ctx.clone(), budgets, false, false);
            sched.notify_urgent_mask(0xFFFF);
            sched.notify_warming_done();
            sched.enter_drain();
            for _ in 0..16 {
                sched.finish_shard_routing();
            }
            assert_eq!(
                sched.test_worker_notify_one_calls.load(Ordering::Acquire),
                0
            );
            assert_eq!(
                sched.test_worker_notify_all_calls.load(Ordering::Acquire),
                0
            );
            assert_eq!(
                sched
                    .test_completion_notify_all_calls
                    .load(Ordering::Acquire),
                0
            );
        }

        // 2. Unit-check `plan_worker_wakes` + `pending_wakes` deduplication under lock.
        {
            let sched = MerkleScheduler::new(trie_ctx.clone(), budgets, false, false);
            let mut st = sched.state.lock().unwrap();
            st.sleeping_workers = 5;
            st.urgent_mask = 0xFFFF;
            // ExecWarming budget = 1: wakes exactly 1, second call deduplicated by `pending_wakes`.
            assert_eq!(sched.plan_worker_wakes(&mut st), WorkerWakePlan::One(1));
            assert_eq!(st.pending_wakes, 1);
            assert_eq!(sched.plan_worker_wakes(&mut st), WorkerWakePlan::None);
            // Promote to ExecPostWarm (budget = 3): wakes exactly 2 more (not `All`).
            st.phase = SchedulerPhase::ExecPostWarm;
            assert_eq!(sched.plan_worker_wakes(&mut st), WorkerWakePlan::One(2));
            assert_eq!(st.pending_wakes, 3);
            assert_eq!(sched.plan_worker_wakes(&mut st), WorkerWakePlan::None);
            // Promote to Drain (budget = 6) with 2 unnotified sleepers left: wakes all 2 in 1 `All`.
            st.phase = SchedulerPhase::Drain;
            assert_eq!(sched.plan_worker_wakes(&mut st), WorkerWakePlan::All);
            assert_eq!(st.pending_wakes, 5);
            assert_eq!(sched.plan_worker_wakes(&mut st), WorkerWakePlan::None);
        }

        // 3. Live 6-worker + coordinator test verifying exact wake counts across every phase
        //    transition and strict `worker_cv` / `completion_cv` separation.
        let sched = Arc::new(MerkleScheduler::new(trie_ctx, budgets, false, false));
        let release_gate = Arc::new((std::sync::Mutex::new(false), std::sync::Condvar::new()));
        let active_at_gate = Arc::new(AtomicUsize::new(0));

        let wait_for = |pred: &dyn Fn() -> bool, msg: &str| {
            let deadline = Instant::now() + Duration::from_secs(5);
            while !pred() {
                assert!(Instant::now() < deadline, "timed out waiting for: {msg}");
                std::thread::sleep(Duration::from_millis(1));
            }
        };

        let mut workers = Vec::new();
        for worker_idx in 0..6u8 {
            let sched_w = Arc::clone(&sched);
            let gate_w = Arc::clone(&release_gate);
            let active_w = Arc::clone(&active_at_gate);
            workers.push(std::thread::spawn(move || {
                let mut next = sched_w.claim_next_shard(worker_idx, None);
                while let Some((shard_idx, _phase)) = next {
                    active_w.fetch_add(1, Ordering::AcqRel);
                    {
                        let mut open = gate_w.0.lock().unwrap();
                        while !*open {
                            open = gate_w.1.wait(open).unwrap();
                        }
                    }
                    active_w.fetch_sub(1, Ordering::AcqRel);
                    next = sched_w.release_and_claim_next_shard(
                        shard_idx,
                        StepOutcome::completed(),
                        worker_idx,
                        None,
                    );
                }
            }));
        }

        // Park coordinator on `completion_cv` before any worker notifications.
        let coord_done = Arc::new(AtomicBool::new(false));
        let coord_handle = {
            let sched_c = Arc::clone(&sched);
            let done_c = Arc::clone(&coord_done);
            std::thread::spawn(move || {
                sched_c.wait_until_done();
                done_c.store(true, Ordering::Release);
            })
        };

        wait_for(
            &|| {
                let st = sched.state.lock().unwrap();
                st.sleeping_workers == 6 && st.completion_waiters == 1
            },
            "all 6 workers and coordinator parked",
        );

        // ExecWarming (budget = 1): notify 8 urgent shards -> wakes EXACTLY 1 worker.
        sched.notify_urgent_mask(0x00FF);
        wait_for(
            &|| active_at_gate.load(Ordering::Acquire) == 1,
            "1 worker active in ExecWarming",
        );
        assert_eq!(
            sched.test_worker_notify_one_calls.load(Ordering::Acquire),
            1
        );
        assert_eq!(
            sched.test_worker_notify_all_calls.load(Ordering::Acquire),
            0
        );
        assert_eq!(
            sched
                .test_completion_notify_all_calls
                .load(Ordering::Acquire),
            0
        );

        // At budget (1/1): 50 urgent bursts MUST emit ZERO additional wakeups!
        for _ in 0..50 {
            sched.notify_urgent_mask(0xFFFF);
        }
        assert_eq!(
            sched.test_worker_notify_one_calls.load(Ordering::Acquire),
            1
        );
        assert_eq!(
            sched.test_worker_notify_all_calls.load(Ordering::Acquire),
            0
        );

        // Promote ExecWarming (1) -> ExecPostWarm (3): wakes EXACTLY 2 more workers via `notify_one`.
        sched.notify_warming_done();
        wait_for(
            &|| active_at_gate.load(Ordering::Acquire) == 3,
            "3 workers active in ExecPostWarm",
        );
        assert_eq!(
            sched.test_worker_notify_one_calls.load(Ordering::Acquire),
            3
        );
        assert_eq!(
            sched.test_worker_notify_all_calls.load(Ordering::Acquire),
            0
        );

        // At ExecPostWarm budget (3/3): 50 urgent bursts MUST emit ZERO additional wakeups!
        for _ in 0..50 {
            sched.notify_urgent_mask(0xFFFF);
        }
        assert_eq!(
            sched.test_worker_notify_one_calls.load(Ordering::Acquire),
            3
        );
        assert_eq!(
            sched.test_worker_notify_all_calls.load(Ordering::Acquire),
            0
        );
        assert!(!coord_done.load(Ordering::Acquire));

        // Promote ExecPostWarm (3) -> Drain (6): wakes all 3 remaining sleepers via 1 `notify_all`.
        sched.enter_drain();
        wait_for(
            &|| active_at_gate.load(Ordering::Acquire) == 6,
            "all 6 workers active in Drain",
        );
        assert_eq!(
            sched.test_worker_notify_one_calls.load(Ordering::Acquire),
            3
        );
        assert_eq!(
            sched.test_worker_notify_all_calls.load(Ordering::Acquire),
            1
        );
        assert_eq!(
            sched
                .test_completion_notify_all_calls
                .load(Ordering::Acquire),
            0
        );

        // Open gate so all 16 shards complete via `release_and_claim_next_shard`.
        {
            let mut open = release_gate.0.lock().unwrap();
            *open = true;
            release_gate.1.notify_all();
        }
        wait_for(
            &|| coord_done.load(Ordering::Acquire),
            "coordinator woken after all 16 shards complete",
        );
        for w in workers {
            w.join().expect("worker join");
        }
        coord_handle.join().expect("coordinator join");
        assert!(coord_done.load(Ordering::Acquire));
        assert_eq!(
            sched
                .test_completion_notify_all_calls
                .load(Ordering::Acquire),
            1,
            "completion_cv must fire exactly once when all 16 shards finish"
        );

        // Post-completion `abort()` (as run by `SchedulerAbortGuard::drop`) must emit ZERO broadcasts.
        let one_before = sched.test_worker_notify_one_calls.load(Ordering::Acquire);
        let all_before = sched.test_worker_notify_all_calls.load(Ordering::Acquire);
        let comp_before = sched
            .test_completion_notify_all_calls
            .load(Ordering::Acquire);
        sched.abort();
        assert_eq!(
            sched.test_worker_notify_one_calls.load(Ordering::Acquire),
            one_before
        );
        assert_eq!(
            sched.test_worker_notify_all_calls.load(Ordering::Acquire),
            all_before
        );
        assert_eq!(
            sched
                .test_completion_notify_all_calls
                .load(Ordering::Acquire),
            comp_before
        );

        // 4. Deterministic parked-waiter verification for BOTH `abort()` and `fail()`:
        //    ensure every worker AND the coordinator are genuinely blocked on `worker_cv` /
        //    `completion_cv` BEFORE triggering terminal shutdown.
        for trigger_fail in [false, true] {
            let term_sched = Arc::new(MerkleScheduler::new(
                store
                    .open_trie_read_context(*EMPTY_TRIE_HASH)
                    .expect("open trie_ctx"),
                budgets,
                false,
                false,
            ));
            let mut term_workers = Vec::new();
            let exited_workers = Arc::new(AtomicUsize::new(0));
            for worker_idx in 0..6u8 {
                let s = Arc::clone(&term_sched);
                let ex = Arc::clone(&exited_workers);
                term_workers.push(std::thread::spawn(move || {
                    assert!(s.claim_next_shard(worker_idx, None).is_none());
                    ex.fetch_add(1, Ordering::AcqRel);
                }));
            }
            let term_coord_done = Arc::new(AtomicBool::new(false));
            let term_coord = {
                let s = Arc::clone(&term_sched);
                let done = Arc::clone(&term_coord_done);
                std::thread::spawn(move || {
                    s.wait_until_done();
                    done.store(true, Ordering::Release);
                })
            };
            wait_for(
                &|| {
                    let st = term_sched.state.lock().unwrap();
                    st.sleeping_workers == 6 && st.completion_waiters == 1
                },
                "parked workers and coordinator before terminal signal",
            );
            if trigger_fail {
                term_sched.fail(None, StoreError::Custom("injected test error".to_string()));
            } else {
                term_sched.abort();
            }
            wait_for(
                &|| {
                    term_coord_done.load(Ordering::Acquire)
                        && exited_workers.load(Ordering::Acquire) == 6
                },
                "all parked workers and coordinator woken by terminal signal",
            );
            for w in term_workers {
                w.join().expect("term worker join");
            }
            term_coord.join().expect("term coord join");
            assert_eq!(
                term_sched
                    .test_worker_notify_all_calls
                    .load(Ordering::Acquire),
                1
            );
            assert_eq!(
                term_sched
                    .test_completion_notify_all_calls
                    .load(Ordering::Acquire),
                1
            );
            if trigger_fail {
                assert!(matches!(
                    term_sched.take_error(),
                    Some(StoreError::Custom(ref m)) if m == "injected test error"
                ));
            }
        }
    }

    /// Exhaustive multi-thread stress test for budget-gated `MerkleScheduler` signaling across
    /// 1-, 2-, 6-, and 16-thread pools: heavy urgent bursts, rapid concurrent phase promotions,
    /// deferred flush transitions, zero-work blocks, mid-flight aborts, and mid-flight worker
    /// panics — verifying zero lost wakeups and zero deadlocks.
    #[test]
    fn merkle_scheduler_stress_zero_lost_wakeups_and_deadlocks() {
        let store = Store::new("store.db", EngineType::InMemory).expect("store");
        let trie_ctx = store
            .open_trie_read_context(*EMPTY_TRIE_HASH)
            .expect("open trie_ctx");

        for num_threads in [1usize, 2, 6, 16] {
            let budgets = MerkleWorkerBudgets::for_host(num_threads, num_threads);
            let pool = Blockchain::build_merkle_pool_with_threads(num_threads);

            // A. Heavy urgent bursts + rapid phase promotions + deferred flush handoff.
            for round in 0..40usize {
                let sched = Arc::new(MerkleScheduler::new(
                    trie_ctx.clone(),
                    budgets,
                    false,
                    false,
                ));
                let counters = Arc::new(SubtrieTestCounters::default());
                let remaining_steps: Arc<[AtomicUsize; 16]> = Arc::new(std::array::from_fn(|i| {
                    AtomicUsize::new(2 + ((round + i) % 5))
                }));
                let routing_done_by_shard: Arc<[AtomicBool; 16]> =
                    Arc::new(std::array::from_fn(|_| AtomicBool::new(false)));

                pool.in_place_scope(|s| {
                    for worker_idx in 0..budgets.drain {
                        let sched_w = Arc::clone(&sched);
                        let counters_w = Arc::clone(&counters);
                        let steps_w = Arc::clone(&remaining_steps);
                        let routed_w = Arc::clone(&routing_done_by_shard);
                        s.spawn(move |_| {
                            let mut next =
                                sched_w.claim_next_shard(worker_idx as u8, Some(&counters_w));
                            while let Some((shard_idx, phase)) = next {
                                let idx = shard_idx as usize;
                                let outcome = if phase == SchedulerPhase::Drain
                                    && sched_w.all_routing_finished()
                                    && steps_w[idx].load(Ordering::Acquire) == 0
                                {
                                    StepOutcome::completed()
                                } else {
                                    let prev = {
                                        let mut cur = steps_w[idx].load(Ordering::Acquire);
                                        loop {
                                            let Some(next_val) = cur.checked_sub(1) else {
                                                break 0;
                                            };
                                            match steps_w[idx].compare_exchange_weak(
                                                cur,
                                                next_val,
                                                Ordering::AcqRel,
                                                Ordering::Acquire,
                                            ) {
                                                Ok(v) => break v,
                                                Err(actual) => cur = actual,
                                            }
                                        }
                                    };
                                    if phase == SchedulerPhase::Drain
                                        && prev <= 1
                                        && !routed_w[idx].swap(true, Ordering::AcqRel)
                                    {
                                        sched_w.finish_shard_routing();
                                    }
                                    match (round + idx + prev) % 4 {
                                        0 => StepOutcome {
                                            still_urgent: prev > 1,
                                            still_flush: false,
                                            deferred_flush: phase == SchedulerPhase::ExecWarming,
                                            completed: false,
                                        },
                                        1 => StepOutcome {
                                            still_urgent: false,
                                            still_flush: prev > 1,
                                            deferred_flush: false,
                                            completed: false,
                                        },
                                        2 => StepOutcome {
                                            still_urgent: prev > 1,
                                            still_flush: prev > 1,
                                            deferred_flush: false,
                                            completed: false,
                                        },
                                        _ => StepOutcome {
                                            still_urgent: phase == SchedulerPhase::Drain
                                                && prev <= 1,
                                            still_flush: false,
                                            deferred_flush: prev > 1,
                                            completed: false,
                                        },
                                    }
                                };
                                next = sched_w.release_and_claim_next_shard(
                                    shard_idx,
                                    outcome,
                                    worker_idx as u8,
                                    Some(&counters_w),
                                );
                            }
                        });
                    }

                    // Concurrent warmer thread firing `notify_warming_done` while coordinator
                    // hammers urgent masks and transitions into drain.
                    let sched_warm = Arc::clone(&sched);
                    let warm_thread = std::thread::spawn(move || {
                        if round % 3 == 0 {
                            std::thread::yield_now();
                        }
                        sched_warm.notify_warming_done();
                    });

                    for burst in 0..24u16 {
                        let mask = 1u16 << ((burst as usize + round) & 15)
                            | (1u16 << (((burst as usize) * 3 + round) & 15));
                        sched.notify_urgent_mask(mask);
                        if burst == 10 {
                            sched.enter_drain();
                        }
                    }
                    sched.enter_drain();
                    sched.notify_urgent_mask(0xFFFF);
                    let watchdog_done =
                        Arc::new((std::sync::Mutex::new(false), std::sync::Condvar::new()));
                    let timed_out = Arc::new(AtomicBool::new(false));
                    let watchdog = {
                        let sched_wd = Arc::clone(&sched);
                        let done_wd = Arc::clone(&watchdog_done);
                        let to_wd = Arc::clone(&timed_out);
                        std::thread::spawn(move || {
                            let guard = done_wd.0.lock().unwrap();
                            let (guard, wait_res) = done_wd
                                .1
                                .wait_timeout_while(guard, Duration::from_secs(10), |done| !*done)
                                .unwrap();
                            if !*guard && wait_res.timed_out() {
                                to_wd.store(true, Ordering::Release);
                                sched_wd.abort();
                            }
                        })
                    };
                    sched.wait_until_done();
                    {
                        let mut done = watchdog_done.0.lock().unwrap();
                        *done = true;
                        watchdog_done.1.notify_all();
                    }
                    watchdog.join().expect("watchdog join");
                    warm_thread.join().expect("warm thread");
                    assert!(
                        !timed_out.load(Ordering::Acquire),
                        "scheduler deadlocked/lost wakeup (threads={num_threads}, round={round})"
                    );
                });

                let st = sched.state.lock().unwrap();
                assert_eq!(
                    st.completed_mask, 0xFFFF,
                    "all 16 shards must complete (threads={num_threads}, round={round})"
                );
                assert_eq!(st.sleeping_workers, 0);
                assert_eq!(st.completion_waiters, 0);
                assert!(
                    counters
                        .max_warming_concurrent_workers
                        .load(Ordering::Acquire)
                        <= budgets.exec_warming
                );
                assert!(
                    counters
                        .max_post_warm_concurrent_workers
                        .load(Ordering::Acquire)
                        <= budgets.exec_post_warm
                );
                assert!(counters.max_concurrent_workers.load(Ordering::Acquire) <= budgets.drain);
            }

            // B. Zero-work blocks on real `run_merkle_worker_loop`.
            for _ in 0..10 {
                let sched = MerkleScheduler::new(trie_ctx.clone(), budgets, false, false);
                pool.in_place_scope(|s| {
                    for worker_idx in 0..budgets.drain {
                        let sched_ref = &sched;
                        s.spawn(move |_| {
                            run_merkle_worker_loop(sched_ref, worker_idx as u8, None);
                        });
                    }
                    sched.enter_drain();
                    for i in 0..16u8 {
                        sched.push_request_unnotified(i, WorkerRequest::FinishRouting);
                        sched.push_request_unnotified(i, WorkerRequest::CollectState);
                    }
                    sched.notify_urgent_mask(0xFFFF);
                    sched.wait_until_done();
                });
                assert!(sched.take_error().is_none());
                assert_eq!(sched.take_collected().expect("collected").len(), 16);
            }

            // C. Mid-flight abort while coordinator is waiting on `completion_cv`.
            for round in 0..10usize {
                let sched = Arc::new(MerkleScheduler::new(
                    trie_ctx.clone(),
                    budgets,
                    false,
                    false,
                ));
                pool.in_place_scope(|s| {
                    for worker_idx in 0..budgets.drain {
                        let sched_w = Arc::clone(&sched);
                        s.spawn(move |_| {
                            run_merkle_worker_loop(&sched_w, worker_idx as u8, None);
                        });
                    }
                    let sched_abort = Arc::clone(&sched);
                    let aborter = std::thread::spawn(move || {
                        if round % 2 == 0 {
                            std::thread::yield_now();
                        }
                        sched_abort.abort();
                    });
                    sched.notify_urgent_mask(0x000F);
                    sched.wait_until_done();
                    aborter.join().expect("aborter");
                });
                assert!(sched.is_shutdown());
            }

            // D. Mid-flight worker panic with panicking payload Drop while coordinator waits.
            for round in 0..10usize {
                let sched = MerkleScheduler::new(trie_ctx.clone(), budgets, false, false);
                pool.in_place_scope(|s| {
                    for worker_idx in 0..budgets.drain {
                        let sched_ref = &sched;
                        s.spawn(move |_| {
                            run_merkle_worker_loop(sched_ref, worker_idx as u8, None);
                        });
                    }
                    let panic_shard = (round % 16) as u8;
                    sched.push_request_unnotified(
                        panic_shard,
                        WorkerRequest::TestPanicWithDroppingPayload,
                    );
                    sched.notify_urgent_mask(1u16 << panic_shard);
                    sched.wait_until_done();
                });
                assert!(matches!(
                    sched.take_error(),
                    Some(StoreError::Custom(ref m)) if m.contains("panicked")
                ));
            }
        }
    }

    #[tokio::test]
    async fn streaming_merkleization_with_decoded_handoff_matches_canonical_across_promotion_wipes_and_witness()
     {
        use ethrex_common::types::{Genesis, GenesisAccount};
        use ethrex_storage::{EngineType, PrewarmedTrieHandoff};

        let hot_contract = Address::from_low_u64_be(0xA001);
        let local_contract = Address::from_low_u64_be(0xA002);
        let wipe_contract = Address::from_low_u64_be(0xA003);
        let eoa = Address::from_low_u64_be(0xA004);

        let mut alloc = std::collections::BTreeMap::new();
        let mut hot_storage = std::collections::BTreeMap::new();
        for i in 1u64..=40 {
            hot_storage.insert(U256::from(i), U256::from(i * 10));
        }
        alloc.insert(
            hot_contract,
            GenesisAccount {
                code: bytes::Bytes::new(),
                storage: hot_storage,
                balance: U256::from(10_000u64),
                nonce: 1,
            },
        );
        let mut local_storage = std::collections::BTreeMap::new();
        for i in 1u64..=6 {
            local_storage.insert(U256::from(i), U256::from(i * 5));
        }
        alloc.insert(
            local_contract,
            GenesisAccount {
                code: bytes::Bytes::new(),
                storage: local_storage,
                balance: U256::from(5_000u64),
                nonce: 2,
            },
        );
        let mut wipe_storage = std::collections::BTreeMap::new();
        for i in 1u64..=4 {
            wipe_storage.insert(U256::from(i), U256::from(77));
        }
        alloc.insert(
            wipe_contract,
            GenesisAccount {
                code: bytes::Bytes::new(),
                storage: wipe_storage,
                balance: U256::from(9_000u64),
                nonce: 3,
            },
        );
        alloc.insert(
            eoa,
            GenesisAccount {
                code: bytes::Bytes::new(),
                storage: std::collections::BTreeMap::new(),
                balance: U256::from(1_000_000u64),
                nonce: 4,
            },
        );

        let genesis = Genesis {
            alloc,
            ..Default::default()
        };
        let mut store = Store::new("", EngineType::InMemory).expect("store");
        let parent_state_root = genesis.compute_state_root();
        store.add_initial_state(genesis).await.expect("init state");
        let parent_header = store.get_block_header(0).expect("hdr").expect("genesis");
        assert_eq!(parent_header.state_root, parent_state_root);

        let blockchain = Blockchain::default_with_store(store.clone());

        // Build multi-batch updates triggering:
        // 1) local -> sharded promotion on `hot_contract` (>= 16 slots across 2 batches) + zero-write tombstones
        // 2) small local account on `local_contract` (< 16 slots)
        // 3) wipe + recreate on `wipe_contract`
        // 4) EOA balance/nonce update
        let make_batches = || -> Vec<Vec<AccountUpdate>> {
            let mut b1 = Vec::new();
            let mut u_hot_1 = AccountUpdate::new(hot_contract);
            for i in 1u64..=6 {
                u_hot_1
                    .added_storage
                    .insert(H256::from_low_u64_be(i), U256::from(i * 100));
            }
            // Batch 1 dirties ONLY `hot_contract` (6 slots -> local) so waiting for
            // `local_idle_flushes >= 1` deterministically proves `hot_contract`'s local trie
            // flushed non-destructively BEFORE batch 2 triggers sharded promotion.
            b1.push(u_hot_1);

            let mut b2 = Vec::new();
            let mut u_local = AccountUpdate::new(local_contract);
            u_local
                .added_storage
                .insert(H256::from_low_u64_be(1), U256::zero()); // tombstone
            u_local
                .added_storage
                .insert(H256::from_low_u64_be(2), U256::from(999));
            u_local
                .added_storage
                .insert(H256::from_low_u64_be(99), U256::from(12345)); // new slot
            b2.push(u_local);
            let mut u_hot_2 = AccountUpdate::new(hot_contract);
            for i in 5u64..=30 {
                let val = if i % 5 == 0 {
                    U256::zero()
                } else {
                    U256::from(i * 777)
                };
                u_hot_2.added_storage.insert(H256::from_low_u64_be(i), val);
            }
            b2.push(u_hot_2);

            let mut u_wipe = AccountUpdate::new(wipe_contract);
            u_wipe.removed_storage = true;
            u_wipe.info = Some(AccountInfo {
                balance: U256::from(42u64),
                nonce: 10,
                ..Default::default()
            });
            u_wipe
                .added_storage
                .insert(H256::from_low_u64_be(1), U256::from(555));
            b2.push(u_wipe);

            let mut u_eoa = AccountUpdate::new(eoa);
            u_eoa.info = Some(AccountInfo {
                balance: U256::from(999_000u64),
                nonce: 5,
                ..Default::default()
            });
            b2.push(u_eoa);
            vec![b1, b2]
        };

        let run_merkle_staged = |handoff: Option<Arc<PrewarmedTrieHandoff>>,
                                 collect_witness: bool,
                                 wait_for_local_idle_flush: bool| {
            let (tx, rx) = channel();
            let mut batches = make_batches();
            let b1 = batches.remove(0);
            let b2 = batches.remove(0);
            let qlen = AtomicUsize::new(1);
            tx.send(b1).expect("send b1");
            let counters = Arc::new(SubtrieTestCounters::default());
            let hashed_hot = keccak(hot_contract);
            // Record one depth-1 storage node key+hash that exists in `handoff` for `hot_contract`
            // so we can verify non-destructive retention across local idle flush and destructive
            // move upon sharded promotion.
            let probed_hot_child = if wait_for_local_idle_flush {
                let h = handoff
                    .as_ref()
                    .expect("wait_for_local_idle_flush requires handoff");
                let ctx = store
                    .open_trie_read_context(parent_state_root)
                    .expect("ctx");
                let st = ctx.open_state_trie().expect("state trie");
                let rlp = st.get(hashed_hot.as_bytes()).expect("get").expect("acct");
                let sr = AccountState::decode(&rlp).expect("decode").storage_root;
                let root_node = h
                    .take_or_clone_node(Some(hashed_hot), &[], sr, false)
                    .expect("hot_contract storage root must be in handoff");
                let mut found = None;
                if let ethrex_trie::Node::Branch(b) = root_node {
                    for (nib, child) in b.choices.iter().enumerate() {
                        if let ethrex_trie::NodeRef::Hash(ethrex_trie::NodeHash::Hashed(ch)) = child
                        {
                            let p = vec![nib as u8];
                            if h.take_or_clone_node(Some(hashed_hot), &p, *ch, false)
                                .is_some()
                            {
                                found = Some((p, *ch));
                                break;
                            }
                        }
                    }
                }
                Some(found.expect("hot_contract must have a depth-1 hashed child in handoff"))
            } else {
                None
            };

            let counters_sender = Arc::clone(&counters);
            let handoff_sender = handoff.clone();
            let probed_sender = probed_hot_child.clone();
            let sender_thread = std::thread::spawn(move || {
                if wait_for_local_idle_flush {
                    let deadline = Instant::now() + Duration::from_secs(3);
                    while counters_sender.local_idle_flushes.load(Ordering::Acquire) < 1 {
                        assert!(
                            Instant::now() < deadline,
                            "timed out waiting for hot_contract local idle flush before promotion"
                        );
                        std::thread::yield_now();
                    }
                    // After `hot_contract`'s local idle flush ran, its depth-1 storage node MUST
                    // still be present in `handoff` (non-destructive local read!).
                    let h = handoff_sender.as_ref().expect("handoff");
                    let (p, ch) = probed_sender.as_ref().expect("probed child");
                    assert!(
                        h.take_or_clone_node(Some(hashed_hot), p, *ch, false)
                            .is_some(),
                        "local idle flush must NOT destructively remove storage nodes before possible promotion"
                    );
                }
                tx.send(b2).expect("send b2");
                drop(tx);
            });

            let mut max_q = 0usize;
            let warming_done = WarmingSignal::new(true);
            let vm_db = StoreVmDatabase::new(store.clone(), parent_header.clone()).expect("vmdb");
            let cache =
                CachingDatabase::new(Arc::new(Box::new(vm_db) as ethrex_vm::DynVmDatabase), false);
            let commit_gen = store.trie_commit_generation();
            let res = blockchain
                .handle_merkleization_inner_with_handoff(
                    rx,
                    &parent_header,
                    None,
                    handoff.clone(),
                    &qlen,
                    &mut max_q,
                    collect_witness,
                    &warming_done,
                    true,
                    &cache,
                    commit_gen,
                    Some(counters.as_ref()),
                    Some(MerkleWorkerBudgets::for_host(6, 6)),
                )
                .expect("merkleization");
            sender_thread.join().expect("sender thread");
            if wait_for_local_idle_flush {
                let h = handoff.as_ref().expect("handoff");
                let (p, ch) = probed_hot_child.as_ref().expect("probed child");
                assert!(
                    h.take_or_clone_node(Some(hashed_hot), p, *ch, false)
                        .is_none(),
                    "promoted sharded storage worker should destructively move the depth-1 node"
                );
            }
            res
        };

        let (base_list, _, mut base_sr, mut base_prior, _) = run_merkle_staged(None, false, false);

        // Prepare authenticated decoded handoff covering hot_contract, local_contract, wipe_contract, eoa.
        let handoff = Arc::new(PrewarmedTrieHandoff::for_host(parent_state_root, false));
        let mut dirty_slots = Vec::new();
        for i in 1u64..=30 {
            dirty_slots.push((hot_contract, H256::from_low_u64_be(i)));
        }
        for i in 1u64..=3 {
            dirty_slots.push((local_contract, H256::from_low_u64_be(i)));
        }
        dirty_slots.push((wipe_contract, H256::from_low_u64_be(1)));
        let prep = store
            .prepare_decoded_trie_handoff(
                parent_state_root,
                &handoff,
                &dirty_slots,
                &[hot_contract, local_contract, wipe_contract, eoa],
                None,
                None,
            )
            .expect("prepare");
        assert!(prep.completed);
        assert!(prep.admitted_nodes > 0);
        handoff.seal();

        // Exercise true local idle flush (non-destructive) followed by sharded promotion (destructive).
        let (hand_list, _, mut hand_sr, mut hand_prior, _) =
            run_merkle_staged(Some(Arc::clone(&handoff)), false, true);

        // Exact consensus & diff equivalence: state_trie_hash, state_updates, storage_updates, storage_roots.
        assert_eq!(hand_list.state_trie_hash, base_list.state_trie_hash);
        let mut base_state_nodes = base_list.state_updates;
        let mut hand_state_nodes = hand_list.state_updates;
        base_state_nodes.sort();
        hand_state_nodes.sort();
        assert_eq!(hand_state_nodes, base_state_nodes);

        let normalize_storage = |mut v: Vec<(H256, Vec<TrieNode>)>| {
            for (_, nodes) in &mut v {
                nodes.sort();
            }
            v.sort_by_key(|(h, _)| *h);
            v
        };
        assert_eq!(
            normalize_storage(hand_list.storage_updates),
            normalize_storage(base_list.storage_updates)
        );
        base_sr.sort();
        hand_sr.sort();
        assert_eq!(hand_sr, base_sr);
        base_prior.sort();
        hand_prior.sort();
        assert_eq!(hand_prior, base_prior);

        // Witness collection merkleizes through the handoff like any other block (the witness
        // replays the block against the parent state on its own trie context), and a
        // wrong-parent handoff is left alone; both produce the exact same canonical state root.
        let witness_handoff = Arc::new(PrewarmedTrieHandoff::for_host(parent_state_root, false));
        let _ = store
            .prepare_decoded_trie_handoff(
                parent_state_root,
                &witness_handoff,
                &dirty_slots,
                &[hot_contract, eoa],
                None,
                None,
            )
            .expect("prepare witness");
        let (wit_list, wit_updates, _, _, _) =
            run_merkle_staged(Some(Arc::clone(&witness_handoff)), true, false);
        assert_eq!(wit_list.state_trie_hash, base_list.state_trie_hash);
        assert!(wit_updates.is_some());
        assert!(witness_handoff.is_sealed());

        let wrong_root_handoff = Arc::new(PrewarmedTrieHandoff::for_host(
            H256::from_low_u64_be(0xbad1),
            false,
        ));
        let (wrong_list, _, _, _, _) = run_merkle_staged(Some(wrong_root_handoff), false, false);
        assert_eq!(wrong_list.state_trie_hash, base_list.state_trie_hash);
    }

    #[test]
    fn handoff_drop_queue_guarantees_enqueue_and_declines_when_stalled() {
        use std::sync::Barrier;

        let queue = HandoffDropQueue::new(2);
        let worker_entered = Arc::new(Barrier::new(2));
        let release_worker = Arc::new(Barrier::new(2));
        let dropped_on_worker = Arc::new(AtomicBool::new(false));
        let caller_tid = std::thread::current().id();

        struct StalledDrop {
            entered: Arc<Barrier>,
            release: Arc<Barrier>,
        }
        impl Drop for StalledDrop {
            fn drop(&mut self) {
                self.entered.wait();
                self.release.wait();
            }
        }
        struct TrackedDrop {
            caller_tid: std::thread::ThreadId,
            dropped_off_caller: Arc<AtomicBool>,
        }
        impl Drop for TrackedDrop {
            fn drop(&mut self) {
                if std::thread::current().id() != self.caller_tid {
                    self.dropped_off_caller.store(true, Ordering::SeqCst);
                }
            }
        }

        // Slot 1: stall the background handoff drop worker.
        let mut p1 = queue.try_reserve().expect("slot 1 available");
        p1.submit_item(HandoffDropItem::Test(Box::new(StalledDrop {
            entered: Arc::clone(&worker_entered),
            release: Arc::clone(&release_worker),
        })));
        worker_entered.wait();

        // Slot 2: published handoff owns its pre-reserved permit from creation time.
        #[cfg(feature = "rayon")]
        let published = queue
            .try_create_published(H256::from_low_u64_be(99), false)
            .expect("slot 2 available for PublishedTrieHandoff");
        #[cfg(not(feature = "rayon"))]
        let mut p2 = queue.try_reserve().expect("slot 2 available");

        // Queue is now full (1 in_flight + 1 reserved == cap 2): further producer reservations
        // MUST decline so no unpermitted handoff is ever published!
        assert!(
            queue.try_reserve().is_none(),
            "saturated handoff drop queue must decline new reservations"
        );
        #[cfg(feature = "rayon")]
        assert!(
            queue
                .try_create_published(H256::from_low_u64_be(100), false)
                .is_none(),
            "saturated queue must prevent publishing a new handoff without a drop permit"
        );

        // Even while the worker is stalled AND the queue is saturated, rejecting/dropping an
        // already-published handoff (e.g. mismatched parent/fork or witness path) seals and
        // offloads via its embedded permit without blocking or dropping inline!
        #[cfg(feature = "rayon")]
        {
            let h_arc = published.handoff();
            drop(published);
            assert!(h_arc.is_sealed());
            // Re-reserve slot 2 (since empty published handoff released its permit cleanly) and
            // enqueue a tracked non-empty item while worker is still stalled.
            let mut p2 = queue.try_reserve().expect("empty handoff released permit");
            p2.submit_item(HandoffDropItem::Test(Box::new(TrackedDrop {
                caller_tid,
                dropped_off_caller: Arc::clone(&dropped_on_worker),
            })));
        }
        #[cfg(not(feature = "rayon"))]
        p2.submit_item(HandoffDropItem::Test(Box::new(TrackedDrop {
            caller_tid,
            dropped_off_caller: Arc::clone(&dropped_on_worker),
        })));
        // Tracked item was NOT dropped inline on the caller thread!
        assert!(!dropped_on_worker.load(Ordering::SeqCst));

        // Release worker: item 2 drops on the background thread and frees capacity again.
        release_worker.wait();
        let deadline = Instant::now() + Duration::from_secs(2);
        while !dropped_on_worker.load(Ordering::SeqCst) {
            assert!(
                Instant::now() < deadline,
                "timed out waiting for background drop"
            );
            std::thread::yield_now();
        }
        // Capacity is restored once the worker finishes.
        let deadline = Instant::now() + Duration::from_secs(2);
        while queue.try_reserve().is_none() {
            assert!(
                Instant::now() < deadline,
                "timed out waiting for slot release"
            );
            std::thread::yield_now();
        }
    }

    #[test]
    fn account_trie_inbox_batch_prefetch_cold_gate_and_equivalence() {
        let store = Store::new("", EngineType::InMemory).expect("in-memory store");
        let budgets = MerkleWorkerBudgets::for_host(6, 6);
        let trie_ctx = store
            .open_trie_read_context(*EMPTY_TRIE_HASH)
            .expect("trie_ctx");
        let scheduler = MerkleScheduler::new(trie_ctx.clone(), budgets, false, true);

        // 1. Cold gate requires `ACCOUNT_TRIE_COLD_MIN_SHARDS` (4) distinct shards.
        assert!(!scheduler.account_trie_is_cold());
        scheduler.note_cold_account_trie_shard(0);
        scheduler.note_cold_account_trie_shard(0);
        scheduler.note_cold_account_trie_shard(3);
        scheduler.note_cold_account_trie_shard(7);
        assert!(
            !scheduler.account_trie_is_cold(),
            "fewer than ACCOUNT_TRIE_COLD_MIN_SHARDS distinct cold shards must not arm batching"
        );
        scheduler.note_cold_account_trie_shard(12);
        assert!(
            scheduler.account_trie_is_cold(),
            "four distinct cold shards must arm batched ACCOUNT_TRIE inbox prefetch"
        );

        // 2. Duplicate/single unseen prefixes below `ACCOUNT_TRIE_INBOX_PREFETCH_MIN_BATCH`
        // leave `inbox_prefetched_len == 0`, while >= 2 distinct unseen prefixes advance it
        // and preserve exact state-trie root equivalence across partial-quantum yields.
        let mut p1_bytes = [0u8; 32];
        p1_bytes[0] = 0x01;
        let p1 = H256::from(p1_bytes);
        let mut p2_bytes = [0u8; 32];
        p2_bytes[0] = 0x02;
        let p2 = H256::from(p2_bytes);
        let mut p3_bytes = [0u8; 32];
        p3_bytes[0] = 0x03;
        let p3 = H256::from(p3_bytes);

        let info1 = AccountInfo {
            code_hash: *EMPTY_KECCAK_HASH,
            balance: U256::from(100),
            nonce: 1,
        };
        let info2 = AccountInfo {
            code_hash: *EMPTY_KECCAK_HASH,
            balance: U256::from(200),
            nonce: 2,
        };
        let info3 = AccountInfo {
            code_hash: *EMPTY_KECCAK_HASH,
            balance: U256::from(300),
            nonce: 3,
        };

        // First push two updates for the SAME prefix: only 1 distinct prefix -> no batch mark.
        let mut shard = ShardState::new(0, trie_ctx.clone(), false);
        shard
            .inbox_carryover
            .push_back(WorkerRequest::ProcessAccount {
                prefix: p1,
                parent_state: Some(AccountState::default()),
                info: Some(info1.clone()),
                storage: ProcessAccountStorage::Empty,
                removed: false,
                removed_storage: false,
                has_code: false,
            });
        shard
            .inbox_carryover
            .push_back(WorkerRequest::ProcessAccount {
                prefix: p1,
                parent_state: None,
                info: Some(info2.clone()),
                storage: ProcessAccountStorage::Empty,
                removed: false,
                removed_storage: false,
                has_code: false,
            });
        shard.prefetch_inbox_account_paths(&scheduler);
        assert_eq!(shard.inbox_prefetched_len, 0);

        // Now enqueue two more distinct prefixes behind a slot-budgeted first account so the
        // first `step()` batches all 3 prefixes, processes part of the carryover, and preserves
        // `inbox_prefetched_len` for the remaining carryover entries.
        shard.inbox_carryover.clear();
        let mut big_slots = SeededHashMap::default();
        for s in 1u64..=50 {
            big_slots.insert(H256::from_low_u64_be(s), U256::from(s));
        }
        let mut big_slots2 = SeededHashMap::default();
        for s in 101u64..=130 {
            big_slots2.insert(H256::from_low_u64_be(s), U256::from(s));
        }
        scheduler.push_request_unnotified(
            0,
            WorkerRequest::ProcessAccount {
                prefix: p1,
                parent_state: Some(AccountState::default()),
                info: Some(info1.clone()),
                storage: ProcessAccountStorage::Owned(big_slots),
                removed: false,
                removed_storage: false,
                has_code: false,
            },
        );
        scheduler.push_request_unnotified(
            0,
            WorkerRequest::ProcessAccount {
                prefix: p2,
                parent_state: Some(AccountState::default()),
                info: Some(info2.clone()),
                storage: ProcessAccountStorage::Owned(big_slots2),
                removed: false,
                removed_storage: false,
                has_code: false,
            },
        );
        scheduler.push_request_unnotified(
            0,
            WorkerRequest::ProcessAccount {
                prefix: p3,
                parent_state: Some(AccountState::default()),
                info: Some(info3.clone()),
                storage: ProcessAccountStorage::Empty,
                removed: false,
                removed_storage: false,
                has_code: false,
            },
        );

        let step1 = shard
            .step(&scheduler, SchedulerPhase::ExecPostWarm, None)
            .expect("step1");
        assert!(step1.still_urgent);
        // `p1` (50 slots) ran; `p2` (30 slots) exceeded the 64-slot quantum and stayed in
        // carryover along with `p3`, with `inbox_prefetched_len == 2`.
        assert_eq!(shard.inbox_carryover.len(), 2);
        assert_eq!(shard.inbox_prefetched_len, 2);

        // Drain the remaining 2 carryover messages; `inbox_prefetched_len` returns to 0.
        let _step2 = shard
            .step(&scheduler, SchedulerPhase::ExecPostWarm, None)
            .expect("step2");
        assert!(shard.inbox_carryover.is_empty());
        assert_eq!(shard.inbox_prefetched_len, 0);

        // Verify all 3 accounts in `state_trie` match canonical inserts bit-for-bit.
        let mut expected_trie = Trie::new_temp();
        for (p, info) in [(p1, info1), (p2, info2), (p3, info3)] {
            let st = AccountState {
                nonce: info.nonce,
                balance: info.balance,
                storage_root: *EMPTY_TRIE_HASH,
                code_hash: info.code_hash,
            };
            expected_trie
                .insert(p.as_bytes().to_vec(), st.encode_to_vec())
                .expect("expected insert");
        }
        let actual_trie = shard.take_or_open_state_trie().expect("actual state trie");
        assert_eq!(
            actual_trie.hash_no_commit(&NativeCrypto),
            expected_trie.hash_no_commit(&NativeCrypto),
        );

        // 3. Populated parent state trie: compare cold-batched vs unbatched runs over real
        // persisted branch/leaf nodes (forcing `prefetch_sorted` to fetch and install DB nodes)
        // and verify bit-identical collected root hash and emitted trie nodes.
        let mut seed_addrs = Vec::new();
        let mut seed_prefixes = Vec::new();
        for nonce in 1u64..128 {
            let addr = Address::from_low_u64_be(0x5000 + nonce);
            let h = keccak(addr);
            if h.as_fixed_bytes()[0] >> 4 == 0 {
                seed_addrs.push(addr);
                seed_prefixes.push(h);
                if seed_addrs.len() == 6 {
                    break;
                }
            }
        }
        assert_eq!(seed_addrs.len(), 6);
        let seed_updates: Vec<AccountUpdate> = seed_addrs
            .iter()
            .enumerate()
            .map(|(idx, &address)| AccountUpdate {
                address,
                removed: false,
                info: Some(AccountInfo {
                    code_hash: *EMPTY_KECCAK_HASH,
                    balance: U256::from(1000 + idx as u64),
                    nonce: 1 + idx as u64,
                }),
                code: None,
                added_storage: Default::default(),
                removed_storage: false,
            })
            .collect();
        let mut seed_trie = store
            .open_state_trie(*EMPTY_TRIE_HASH)
            .expect("open seed state trie");
        let seed_batch = store
            .apply_account_updates_from_trie_batch(&mut seed_trie, &seed_updates)
            .expect("seed batch");
        let parent_root = seed_batch.state_trie_hash;
        assert_ne!(parent_root, *EMPTY_TRIE_HASH);
        let mut seed_header = BlockHeader {
            number: 1,
            state_root: parent_root,
            ..Default::default()
        };
        seed_header.parent_hash = H256::zero();
        store
            .store_block_updates_with_parent_state_root(
                UpdateBatch {
                    account_updates: seed_batch.state_updates,
                    storage_updates: seed_batch.storage_updates,
                    wiped_storages: seed_batch.wiped_storages,
                    blocks: vec![Block::new(seed_header, Default::default())],
                    receipts: vec![],
                    code_updates: seed_batch.code_updates,
                    commit_depth: Some(0),
                    wait_for_flush: true,
                },
                *EMPTY_TRIE_HASH,
            )
            .expect("persist seed state trie");
        let populated_ctx = store
            .open_trie_read_context(parent_root)
            .expect("populated trie_ctx");

        let run_populated = |cold_enabled: bool| -> (H256, Vec<TrieNode>) {
            let sched = MerkleScheduler::new(populated_ctx.clone(), budgets, false, true);
            if cold_enabled {
                for s in 0..4u8 {
                    sched.note_cold_account_trie_shard(s);
                }
            }
            let mut sh = ShardState::new(0, populated_ctx.clone(), false);
            for &idx in &[4usize, 1, 5, 0, 3] {
                sched.push_request_unnotified(
                    0,
                    WorkerRequest::ProcessAccount {
                        prefix: seed_prefixes[idx],
                        parent_state: None,
                        info: Some(AccountInfo {
                            code_hash: *EMPTY_KECCAK_HASH,
                            balance: U256::from(50_000 + idx as u64),
                            nonce: 10 + idx as u64,
                        }),
                        storage: ProcessAccountStorage::Empty,
                        removed: false,
                        removed_storage: false,
                        has_code: false,
                    },
                );
            }
            let _ = sh
                .step(&sched, SchedulerPhase::ExecPostWarm, None)
                .expect("populated step");
            assert!(sh.inbox_carryover.is_empty());
            let st = sh.take_or_open_state_trie().expect("populated state trie");
            let (subroot, nodes) = collect_trie(0, st).expect("collect populated trie");
            let root_hash = Node::Branch(subroot)
                .compute_hash(&NativeCrypto)
                .finalize(&NativeCrypto);
            (root_hash, nodes)
        };

        let (unbatched_root, unbatched_nodes) = run_populated(false);
        let (batched_root, batched_nodes) = run_populated(true);
        assert!(
            !unbatched_nodes.is_empty(),
            "populated parent trie updates must emit changed nodes during collect_trie"
        );
        assert_eq!(batched_root, unbatched_root);
        assert_eq!(batched_nodes, unbatched_nodes);
    }
}
