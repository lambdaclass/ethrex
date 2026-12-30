use std::{
    cmp::Ordering,
    collections::BTreeMap,
    future::Future,
    ops::Div,
    pin::Pin,
    sync::{
        Arc, LazyLock,
        atomic::{AtomicU64, Ordering as AtomicOrdering},
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use ethrex_common::{
    Address, Bloom, Bytes, H256, U256,
    constants::{
        BAL_ITEM_COST, DEFAULT_OMMERS_HASH, DEFAULT_REQUESTS_HASH, GAS_PER_BLOB,
        MAX_RLP_BLOCK_SIZE, TX_MAX_GAS_LIMIT_AMSTERDAM,
    },
    types::{
        AccountUpdate, BlobsBundle, Block, BlockBody, BlockHash, BlockHeader, BlockNumber,
        ChainConfig, Fork, INITIAL_BASE_FEE, InvalidBlockHeaderError, MempoolTransaction, Receipt,
        Transaction, TxType, Withdrawal, blob_base_fee,
        block_access_list::BlockAccessList,
        bloom_from_logs, calc_excess_blob_gas, calculate_base_fee_per_gas, child_gas_limits,
        compute_receipts_root, compute_transactions_root, compute_withdrawals_root,
        requests::{EncodedRequests, compute_requests_hash},
    },
};

use ethrex_common::seeded_hash::SeededHashMap;
use ethrex_common::validate_block_access_list_size;
use ethrex_crypto::NativeCrypto;
use ethrex_crypto::keccak::Keccak256;
use ethrex_vm::{Evm, EvmError, check_2d_gas_allowance, compute_burned_fees};

use ethrex_rlp::encode::RLPEncode;
use ethrex_storage::{Store, error::StoreError};

use ethrex_metrics::metrics;

#[cfg(feature = "metrics")]
use ethrex_metrics::blocks::METRICS_BLOCKS;
#[cfg(feature = "metrics")]
use ethrex_metrics::transactions::{METRICS_TX, MetricsTxType};
use tokio::sync::Semaphore;
use tokio_util::sync::CancellationToken;

use crate::{
    Blockchain, BlockchainType, MAX_PAYLOADS,
    constants::TX_GAS_COST,
    error::{ChainError, InvalidBlockError},
    mempool::PendingTxFilter,
    new_evm,
    vm::StoreVmDatabase,
};
use ethrex_vm::TX_BASE_COST_AMSTERDAM;

use thiserror::Error;
use tracing::{debug, warn};

/// Mainnet / L1 slot duration used as the upper bound for payload building.
pub const L1_SLOT_DURATION: Duration = Duration::from_secs(12);
/// Minimum cadence between consecutive speculative payload rebuild starts.
pub const SPECULATIVE_REBUILD_INTERVAL: Duration = Duration::from_secs(1);
/// Admission margin before the slot boundary: no new speculative rebuild is
/// admitted at or after `slot_deadline - SLOT_END_ADMISSION_MARGIN`.
pub const SLOT_END_ADMISSION_MARGIN: Duration = Duration::from_secs(1);
/// Timestamps older than this relative to wall-clock time are treated as
/// synthetic/historical test timestamps (e.g. Hive/unit tests) rather than
/// overdue live L1 slots.
const SYNTHETIC_TIMESTAMP_THRESHOLD: Duration = Duration::from_secs(600);

/// Monotonic per-registration identity so an evicted or stale worker can never
/// overwrite or remove a re-created entry that shares the same `payload_id`.
static NEXT_ENTRY_ID: AtomicU64 = AtomicU64::new(1);

/// Node-wide cap of at most 1 active speculative blocking payload build at a time.
/// Empty baseline builds bypass this semaphore on a separate admission path so
/// obsolete speculation cannot delay a new slot's baseline candidate.
static NODE_SPECULATIVE_BUILD_PERMITS: LazyLock<Arc<Semaphore>> =
    LazyLock::new(|| Arc::new(Semaphore::new(1)));

/// Node-wide cap on concurrent initial empty baseline payload builds (separate from
/// `NODE_SPECULATIVE_BUILD_PERMITS` so obsolete speculation never delays a new slot's
/// baseline, while stalled storage cannot accumulate unbounded baseline blocking threads).
pub const MAX_CONCURRENT_BASELINE_BUILDS: usize = 2;

struct PendingBaselineState {
    /// Active waiter `(waiter_id, deadline)` entries so dropping a waiter with a later
    /// deadline immediately restores the exact maximum/minimum deadline of the remaining
    /// active waiters.
    waiter_deadlines: Vec<(u64, tokio::time::Instant)>,
    closed: bool,
    cancel: CancellationToken,
    /// Optional Stage-2 fill cancellation token so a canonical head transition can
    /// immediately cancel stale optional mempool filling without failing Stage 1.
    stage2_cancel: Option<CancellationToken>,
    /// Notified whenever the live waiter set changes (join or drop) so Stage 2 can
    /// immediately tighten its hard timeout to the current earliest live waiter deadline.
    deadline_notify: Arc<tokio::sync::Notify>,
}

impl PendingBaselineState {
    fn max_active_deadline(&self) -> Option<tokio::time::Instant> {
        self.waiter_deadlines.iter().map(|(_, d)| *d).max()
    }

    fn min_active_deadline(&self) -> Option<tokio::time::Instant> {
        self.waiter_deadlines.iter().map(|(_, d)| *d).min()
    }
}

struct PendingBaseline {
    entry_id: u64,
    parent_hash: BlockHash,
    state: Arc<std::sync::Mutex<PendingBaselineState>>,
    rx: tokio::sync::watch::Receiver<Option<Result<(), String>>>,
}

impl PendingBaseline {
    /// Atomically joins this reservation only if it is still live (`!closed`, has active
    /// waiters, `!cancel.is_cancelled()`), recording the joining caller's own deadline.
    /// Serialized with [`BaselineWaiterGuard::drop`] and publication via `self.state`.
    fn try_join(&self, caller_deadline: tokio::time::Instant) -> Option<BaselineWaiterGuard> {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if guard.closed || guard.waiter_deadlines.is_empty() || guard.cancel.is_cancelled() {
            return None;
        }
        let waiter_id = NEXT_ENTRY_ID.fetch_add(1, AtomicOrdering::Relaxed);
        guard.waiter_deadlines.push((waiter_id, caller_deadline));
        let notify = Arc::clone(&guard.deadline_notify);
        drop(guard);
        notify.notify_waiters();
        Some(BaselineWaiterGuard {
            waiter_id,
            state: Arc::clone(&self.state),
        })
    }

    fn cancel(&self) {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.closed = true;
        guard.cancel.cancel();
    }

    fn cancel_stage2(&self) {
        let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(ref stage2) = guard.stage2_cancel {
            stage2.cancel();
        }
    }
}

/// Tracks a caller waiting on an in-flight initial baseline build. When the last waiter
/// drops before completion (e.g. FCU timeout or dropped RPC future), atomically marks
/// the reservation closed and cancels the shared token under `PendingBaseline::state`
/// so no concurrent caller can join a reservation whose last waiter is tearing it down
/// and publication is 100% linearizable with waiter abandonment.
struct BaselineWaiterGuard {
    waiter_id: u64,
    state: Arc<std::sync::Mutex<PendingBaselineState>>,
}

impl Drop for BaselineWaiterGuard {
    fn drop(&mut self) {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        guard
            .waiter_deadlines
            .retain(|(id, _)| *id != self.waiter_id);
        let notify = if guard.waiter_deadlines.is_empty() && !guard.closed {
            guard.closed = true;
            guard.cancel.cancel();
            None
        } else {
            Some(Arc::clone(&guard.deadline_notify))
        };
        drop(guard);
        if let Some(notify) = notify {
            notify.notify_waiters();
        }
    }
}

/// Tracks spawned payload-builder background workers, in-flight baseline reservations,
/// baseline concurrency permits, AND runtime-independent blocking closures (both baseline
/// and speculative) independently of `MAX_PAYLOADS` registry retention so graceful shutdown
/// can close admission, cancel both active and evicted workers, and wait for actual
/// blocking closure completion (even if a dedicated Auth-RPC runtime has already torn down
/// and dropped supervising async tasks) before flushing storage.
pub(crate) struct PayloadWorkerTracker {
    shutting_down: bool,
    workers: Vec<(u64, CancellationToken, tokio::task::JoinHandle<()>)>,
    /// Keyed by `(Arc::as_ptr(blockchain) as usize, payload_id)` so concurrent requests
    /// on the same `Blockchain` deduplicate while separate `Blockchain` instances (e.g.
    /// parallel tests sharing `NODE_PAYLOAD_WORKERS`) never cross-join each other's builds.
    pending_baselines: SeededHashMap<(usize, u64), PendingBaseline>,
    baseline_permits: Arc<Semaphore>,
    active_blocking: Arc<std::sync::atomic::AtomicUsize>,
    blocking_drained: Arc<tokio::sync::Notify>,
    #[cfg(test)]
    initial_fill_hook: Option<TestInitialFillHook>,
    #[cfg(test)]
    initial_fill_hard_timeout: Option<Duration>,
}

impl Default for PayloadWorkerTracker {
    fn default() -> Self {
        Self {
            shutting_down: false,
            workers: Vec::new(),
            pending_baselines: SeededHashMap::default(),
            baseline_permits: Arc::new(Semaphore::new(MAX_CONCURRENT_BASELINE_BUILDS)),
            active_blocking: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            blocking_drained: Arc::new(tokio::sync::Notify::new()),
            #[cfg(test)]
            initial_fill_hook: None,
            #[cfg(test)]
            initial_fill_hard_timeout: None,
        }
    }
}

/// RAII drop guard moved into EVERY baseline and speculative `spawn_blocking` closure so
/// `PayloadWorkerTracker::active_blocking` remains non-zero until the blocking thread
/// actually exits and drops its `Blockchain`/`Store` handles (including on panic or after
/// Auth-RPC runtime teardown drops the supervising async task).
struct ActiveBlockingBuildGuard {
    active_blocking: Arc<std::sync::atomic::AtomicUsize>,
    blocking_drained: Arc<tokio::sync::Notify>,
}

impl Drop for ActiveBlockingBuildGuard {
    fn drop(&mut self) {
        if self.active_blocking.fetch_sub(1, AtomicOrdering::AcqRel) == 1 {
            self.blocking_drained.notify_waiters();
        }
    }
}

static NODE_PAYLOAD_WORKERS: LazyLock<Arc<tokio::sync::Mutex<PayloadWorkerTracker>>> =
    LazyLock::new(|| Arc::new(tokio::sync::Mutex::new(PayloadWorkerTracker::default())));

/// Abstraction over monotonic and wall-clock time so deadline derivation and
/// cadence tests can run deterministically with a fake clock.
pub(crate) trait PayloadClock: Send + Sync + 'static {
    fn now_monotonic(&self) -> tokio::time::Instant;
    fn now_wall(&self) -> SystemTime;
    fn sleep_until(
        &self,
        deadline: tokio::time::Instant,
    ) -> Pin<Box<dyn Future<Output = ()> + Send + '_>>;
}

struct SystemPayloadClock;

impl PayloadClock for SystemPayloadClock {
    fn now_monotonic(&self) -> tokio::time::Instant {
        tokio::time::Instant::now()
    }

    fn now_wall(&self) -> SystemTime {
        SystemTime::now()
    }

    fn sleep_until(
        &self,
        deadline: tokio::time::Instant,
    ) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
        Box::pin(tokio::time::sleep_until(deadline))
    }
}

/// Maximum time `initiate_payload_build` waits for the initial candidate build.
/// Kept well below the 7s FCU wait timeout and further clamped by the RPC request's
/// remaining wait budget.
pub const INITIAL_BASELINE_BUILD_TIMEOUT: Duration = Duration::from_secs(3);

/// Soft time budget for populating the optional initial candidate from the mempool before
/// finalizing and publishing it. Ensures back-to-back `FCU(attrs) -> getPayload`
/// callers (e.g. reorg flows, devnets, late FCUs) immediately receive pending mempool
/// transactions while keeping FCU latency strictly bounded on heavy mainnet mempools.
pub const INITIAL_BASELINE_FILL_BUDGET: Duration = Duration::from_millis(250);

/// Hard async timeout for the optional Stage-2 populated initial fill. If mempool lock
/// contention, a single heavy transaction, or trie finalization exceeds this cap, the
/// optional fill is cooperatively cancelled and the already-finalized Stage-1 empty
/// baseline is published immediately so FCU never times out due to optional tx filling.
const INITIAL_BASELINE_FILL_HARD_TIMEOUT: Duration = Duration::from_millis(500);

/// Guaranteed slack reserved before `max_active_deadline` when capping Stage-2's hard
/// timeout so publishing the Stage-1 empty fallback and waking FCU waiters always fit.
const INITIAL_BASELINE_FINALIZE_RESERVE: Duration = Duration::from_millis(250);

/// Minimum remaining FCU deadline after Stage-1 empty baseline completes before attempting
/// the optional Stage-2 populated fill (leaving >= 500ms after `INITIAL_BASELINE_FILL_HARD_TIMEOUT`).
const INITIAL_BASELINE_MIN_REMAINING_FOR_FILL: Duration = Duration::from_secs(1);

/// Derives the monotonic slot deadline once at payload registration from
/// `payload_timestamp_secs` and `slot_duration` using overflow-free `u128`
/// millisecond arithmetic (safe for any `u64` timestamp including `u64::MAX`).
///
/// - Live timestamps (`|payload_ms - now_ms| <= 600s`): uses the consistent live-slot
///   boundary `payload_timestamp + slot_duration`, clamped to `[0, slot_duration]`, so
///   there is no discontinuity across `now == payload_timestamp`, late FCUs stay pinned
///   to the slot boundary, and overdue FCUs past `payload_timestamp + slot_duration`
///   receive zero speculative budget.
/// - Far-past or far-future synthetic/test timestamps (`|delta| > 600s`, including
///   `u64::MAX`): falls back explicitly to `now_mono + slot_duration`.
pub(crate) fn derive_slot_deadline(
    now_mono: tokio::time::Instant,
    now_wall: SystemTime,
    payload_timestamp_secs: u64,
    slot_duration: Duration,
) -> tokio::time::Instant {
    let now_ms: u128 = now_wall
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();
    let payload_ms: u128 = u128::from(payload_timestamp_secs).saturating_mul(1_000);
    let slot_ms: u128 = slot_duration.as_millis();
    let threshold_ms: u128 = SYNTHETIC_TIMESTAMP_THRESHOLD.as_millis();

    if payload_ms.abs_diff(now_ms) > threshold_ms {
        return now_mono + slot_duration;
    }

    let live_end_ms = payload_ms.saturating_add(slot_ms);
    let remaining_ms = live_end_ms.saturating_sub(now_ms).min(slot_ms) as u64;
    now_mono + Duration::from_millis(remaining_ms)
}

/// Returns `true` if the currently committed canonical head in `storage` differs
/// from `parent_hash` (via either FCU or full sync).
fn is_parent_superseded(storage: &Store, parent_hash: BlockHash) -> bool {
    let (_, cur_head) = storage.canonical_head_snapshot();
    cur_head.hash() != parent_hash
}

/// Outcome of filling transactions from the mempool inside [`Blockchain::fill_transactions_inner`].
enum FillTransactionsOutcome {
    /// Drained all eligible transactions (or hit block gas / blob / RLP size limit).
    Completed,
    /// Soft time budget expired during initial-candidate fill; finalize already-included
    /// transactions and let the background speculative loop immediately follow up.
    SoftBudgetReached,
    /// Hard cancellation or execution deadline fired; abort and discard the build.
    Cancelled,
}

/// Distinct outcome of a cooperatively cancellable speculative payload build.
#[derive(Debug)]
pub(crate) enum SpeculativeBuildOutcome {
    Built(Box<PayloadBuildResult>),
    Cancelled,
}

/// Outcome of the optional Stage-2 time-boxed populated initial candidate fill.
#[derive(Debug)]
pub(crate) enum InitialFillOutcome {
    /// Mempool was empty at `seq_before`; keep Stage 1's already-finalized empty baseline
    /// and skip a redundant speculative rebuild until `tx_seq` advances.
    MempoolEmpty { seq_before: u64 },
    /// Populated initial candidate built and finalized. `built_seq` is `Some(seq_before)`
    /// iff all eligible mempool transactions were drained without hitting the soft fill
    /// budget; `None` when partial fill stopped at the soft budget so speculation runs
    /// immediately at the same `tx_seq`.
    Populated {
        result: Box<PayloadBuildResult>,
        built_seq: Option<u64>,
    },
    /// Cooperative cancellation fired or fill budget was zero.
    Cancelled,
}

#[cfg(test)]
type TestInitialHook = Arc<
    dyn Fn(&Blockchain, Block, &CancellationToken) -> Result<SpeculativeBuildOutcome, ChainError>
        + Send
        + Sync,
>;
#[cfg(test)]
type TestInitialFillHook = Arc<
    dyn Fn(&Blockchain, Block, &CancellationToken) -> Result<InitialFillOutcome, ChainError>
        + Send
        + Sync,
>;
#[cfg(test)]
type TestSpeculativeHook = Arc<
    dyn Fn(
            &Blockchain,
            Block,
            &CancellationToken,
            Option<(&dyn PayloadClock, tokio::time::Instant)>,
        ) -> Result<SpeculativeBuildOutcome, ChainError>
        + Send
        + Sync,
>;

#[derive(Clone)]
pub(crate) struct PayloadBuildRuntime {
    pub(crate) clock: Arc<dyn PayloadClock>,
    pub(crate) speculative_permits: Arc<Semaphore>,
    pub(crate) worker_tracker: Arc<tokio::sync::Mutex<PayloadWorkerTracker>>,
    pub(crate) slot_duration: Duration,
    pub(crate) rebuild_interval: Duration,
    pub(crate) admission_margin: Duration,
    pub(crate) baseline_timeout: Duration,
    #[cfg(test)]
    pub(crate) initial_hook: Option<TestInitialHook>,
    #[cfg(test)]
    pub(crate) speculative_hook: Option<TestSpeculativeHook>,
}

impl PayloadBuildRuntime {
    pub(crate) fn production() -> Self {
        Self {
            clock: Arc::new(SystemPayloadClock),
            speculative_permits: Arc::clone(&NODE_SPECULATIVE_BUILD_PERMITS),
            worker_tracker: Arc::clone(&NODE_PAYLOAD_WORKERS),
            slot_duration: L1_SLOT_DURATION,
            rebuild_interval: SPECULATIVE_REBUILD_INTERVAL,
            admission_margin: SLOT_END_ADMISSION_MARGIN,
            baseline_timeout: INITIAL_BASELINE_BUILD_TIMEOUT,
            #[cfg(test)]
            initial_hook: None,
            #[cfg(test)]
            speculative_hook: None,
        }
    }
}

async fn finish_pending_baseline(
    worker_tracker: &tokio::sync::Mutex<PayloadWorkerTracker>,
    pending_key: (usize, u64),
    baseline_entry_id: u64,
    state: &std::sync::Mutex<PendingBaselineState>,
    tx: &tokio::sync::watch::Sender<Option<Result<(), String>>>,
    outcome: Result<(), String>,
) {
    let mut tracker_guard = worker_tracker.lock().await;
    if tracker_guard
        .pending_baselines
        .get(&pending_key)
        .is_some_and(|pending| pending.entry_id == baseline_entry_id)
    {
        tracker_guard.pending_baselines.remove(&pending_key);
    }
    {
        let mut st = state.lock().unwrap_or_else(|e| e.into_inner());
        st.closed = true;
    }
    let _ = tx.send(Some(outcome));
}

struct PendingPayloadBuildInner {
    payload_id: u64,
    baseline_deadline: tokio::time::Instant,
    rx: tokio::sync::watch::Receiver<Option<Result<(), String>>>,
    waiter_guard: BaselineWaiterGuard,
}

/// Handle returned by [`Blockchain::reserve_payload_build_with_deadline`] representing a
/// reserved (or already-registered) initial baseline build. Callers (such as Engine API FCU)
/// hold `fcu_lock` across reservation — preserving arrival order and deduplication — then
/// drop `fcu_lock` BEFORE awaiting [`PendingPayloadBuild::wait`].
pub struct PendingPayloadBuild {
    inner: Option<PendingPayloadBuildInner>,
}

impl PendingPayloadBuild {
    pub async fn wait(self) -> Result<(), ChainError> {
        let Some(PendingPayloadBuildInner {
            payload_id,
            baseline_deadline,
            mut rx,
            waiter_guard,
        }) = self.inner
        else {
            return Ok(());
        };
        let wait_outcome = tokio::time::timeout_at(baseline_deadline, async {
            loop {
                if let Some(res) = rx.borrow().clone() {
                    return Ok(res);
                }
                if rx.changed().await.is_err() {
                    return Err(());
                }
            }
        })
        .await;
        // Drop `waiter_guard` first (linearizing on `PendingBaseline::state`): if the
        // worker acquired `state` before our drop, it already completed publication AND
        // sent `Some(Ok(()))` on `rx` while holding `state`; if our drop won `state` first,
        // the worker observes `closed == true` and does NOT publish.
        drop(waiter_guard);

        match wait_outcome {
            Ok(Ok(Ok(()))) => Ok(()),
            Ok(Ok(Err(msg))) => Err(ChainError::Custom(msg)),
            Ok(Err(())) => {
                warn!(
                    payload_id,
                    "Initial empty baseline payload build exited unexpectedly"
                );
                Err(ChainError::Custom(
                    "Initial empty baseline payload build exited unexpectedly".to_owned(),
                ))
            }
            Err(_) => {
                if let Some(Ok(())) = rx.borrow().clone() {
                    return Ok(());
                }
                warn!(payload_id, "Initial empty baseline payload build timed out");
                Err(ChainError::Custom(
                    "Initial empty baseline payload build timed out".to_owned(),
                ))
            }
        }
    }
}

#[derive(Debug)]
pub struct PayloadBuildTask {
    entry_id: u64,
    /// Monotonic FCU/reservation arrival sequence so `payloads` stays in arrival order
    /// (for both Engine API registration ordering and FIFO eviction) even when concurrent
    /// baseline builds finish out of order.
    arrival_seq: u64,
    parent_hash: BlockHash,
    cancel: CancellationToken,
    /// Latest finalized candidate produced for this entry (initialized to a
    /// finalized empty baseline before `initiate_payload_build` returns).
    /// Once `frozen` is `true`, no speculative worker may overwrite `latest`.
    latest: Arc<PayloadBuildResult>,
    /// Set atomically by `get_payload` so concurrent/subsequent callers receive
    /// the exact same frozen candidate without waiting on speculative work.
    frozen: bool,
}

impl Drop for PayloadBuildTask {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

#[derive(Debug)]
pub enum PayloadOrTask {
    Payload(Arc<PayloadBuildResult>),
    Task(PayloadBuildTask),
}

impl PayloadBuildTask {
    /// Signals cancellation and returns the latest finalized candidate immediately.
    pub async fn finish(self) -> Result<PayloadBuildResult, ChainError> {
        self.cancel.cancel();
        Ok((*self.latest).clone())
    }
}

impl PayloadOrTask {
    /// Converts self into a `PayloadOrTask::Payload` by finishing the current build task.
    /// If self is already a `PayloadOrTask::Payload` this is a NoOp.
    pub async fn to_payload(self) -> Result<Self, ChainError> {
        Ok(match self {
            PayloadOrTask::Payload(_) => self,
            PayloadOrTask::Task(task) => PayloadOrTask::Payload(Arc::new(task.finish().await?)),
        })
    }
}

pub struct BuildPayloadArgs {
    pub parent: BlockHash,
    pub timestamp: u64,
    pub fee_recipient: Address,
    pub random: H256,
    pub withdrawals: Option<Vec<Withdrawal>>,
    pub beacon_root: Option<H256>,
    pub slot_number: Option<u64>,
    pub version: u8,
    pub elasticity_multiplier: u64,
    pub gas_ceil: u64,
}

#[derive(Debug, Error)]
pub enum BuildPayloadArgsError {
    #[error("Payload hashed has wrong size")]
    FailedToConvertPayload,
}

impl BuildPayloadArgs {
    /// Computes an 8-byte identifier by hashing the components of the payload arguments.
    pub fn id(&self) -> Result<u64, BuildPayloadArgsError> {
        let mut hasher = Keccak256::new();
        hasher.update(self.parent);
        hasher.update(self.timestamp.to_be_bytes());
        hasher.update(self.random);
        hasher.update(self.fee_recipient);
        if let Some(withdrawals) = &self.withdrawals {
            hasher.update(withdrawals.encode_to_vec());
        }
        if let Some(beacon_root) = self.beacon_root {
            hasher.update(beacon_root);
        }
        // execution-apis#796 / glamsterdam-devnet-4: hash slot_number and
        // gas_ceil so two FCUv4 calls that differ only in CL-supplied
        // targetGasLimit (or in slot_number) do not collide on payload_id.
        // Scoped to V4: for V1/V2/V3 gas_ceil is always the static
        // --builder.gas-limit (no collision to disambiguate), so hashing it
        // there would change those IDs without fixing anything.
        if self.version >= 4 {
            if let Some(slot_number) = self.slot_number {
                hasher.update(slot_number.to_be_bytes());
            }
            hasher.update(self.gas_ceil.to_be_bytes());
        }
        let res = &mut hasher.finalize()[..8];
        res[0] = self.version;
        Ok(u64::from_be_bytes(res.try_into().map_err(|_| {
            BuildPayloadArgsError::FailedToConvertPayload
        })?))
    }
}

/// Creates a new payload based on the payload arguments
// Basic payload block building, can and should be improved
pub fn create_payload(
    args: &BuildPayloadArgs,
    storage: &Store,
    extra_data: Bytes,
) -> Result<Block, ChainError> {
    storage.require_block_production()?;
    let parent_block = storage
        .get_block_header_by_hash(args.parent)?
        .ok_or_else(|| ChainError::ParentNotFound)?;
    let chain_config = storage.get_chain_config();
    let fork = chain_config.fork(args.timestamp);
    let number = parent_block.number.checked_add(1).ok_or_else(|| {
        ChainError::from(InvalidBlockError::InvalidHeader(
            InvalidBlockHeaderError::BlockNumberNotOneGreater,
        ))
    })?;
    // The block built here has a base fee, which a block before London cannot have.
    if !chain_config.is_london_activated(number) {
        return Err(InvalidBlockError::InvalidHeader(
            InvalidBlockHeaderError::BaseFeePerGasPresent,
        )
        .into());
    }
    // The parent has no valid child when its gas limit leaves none, when its base fee would
    // rise past `u64::MAX`, or when the elasticity multiplier leaves it without a gas target.
    let no_valid_child = || {
        ChainError::from(InvalidBlockError::InvalidHeader(
            InvalidBlockHeaderError::GasLimitTooFarFromParent,
        ))
    };
    // EIP-1559: the block that activates London has the initial base fee, whatever its parent
    // has, and its gas limit is bounded by the parent's times the elasticity multiplier.
    let is_first_london = chain_config.london_block == Some(number);
    let gas_limit_multiplier = if is_first_london {
        args.elasticity_multiplier
    } else {
        1
    };
    let gas_limits = child_gas_limits(parent_block.gas_limit, gas_limit_multiplier)
        .ok_or_else(no_valid_child)?;
    let gas_limit = args.gas_ceil.clamp(*gas_limits.start(), *gas_limits.end());
    let base_fee_per_gas = if is_first_london {
        INITIAL_BASE_FEE
    } else {
        // The parent is from London on too, so it has a base fee. Without it, there is no base
        // fee the block could have.
        let parent_base_fee = parent_block.base_fee_per_gas.ok_or_else(|| {
            ChainError::from(InvalidBlockError::InvalidHeader(
                InvalidBlockHeaderError::BaseFeePerGasIncorrect,
            ))
        })?;
        calculate_base_fee_per_gas(
            gas_limit,
            parent_block.gas_limit,
            parent_block.gas_used,
            parent_base_fee,
            args.elasticity_multiplier,
        )
        .ok_or_else(no_valid_child)?
    };
    let excess_blob_gas = chain_config
        .get_fork_blob_schedule(args.timestamp)
        .map(|schedule| {
            calc_excess_blob_gas(&parent_block, schedule, fork).ok_or_else(|| {
                ChainError::from(InvalidBlockError::InvalidHeader(
                    InvalidBlockHeaderError::ExcessBlobGasIncorrect,
                ))
            })
        })
        .transpose()?;

    let header = BlockHeader {
        parent_hash: args.parent,
        ommers_hash: *DEFAULT_OMMERS_HASH,
        coinbase: args.fee_recipient,
        state_root: parent_block.state_root,
        transactions_root: compute_transactions_root(&[], &NativeCrypto),
        receipts_root: compute_receipts_root(&[], &NativeCrypto),
        logs_bloom: Bloom::default(),
        difficulty: U256::zero(),
        number,
        gas_limit,
        gas_used: 0,
        timestamp: args.timestamp,
        extra_data,
        prev_randao: args.random,
        nonce: 0,
        base_fee_per_gas: Some(base_fee_per_gas),
        withdrawals_root: chain_config
            .is_shanghai_activated(args.timestamp)
            .then_some(compute_withdrawals_root(
                args.withdrawals.as_ref().unwrap_or(&Vec::new()),
                &NativeCrypto,
            )),
        blob_gas_used: chain_config
            .is_cancun_activated(args.timestamp)
            .then_some(0),
        excess_blob_gas,
        parent_beacon_block_root: args.beacon_root,
        requests_hash: chain_config
            .is_prague_activated(args.timestamp)
            .then_some(*DEFAULT_REQUESTS_HASH),
        slot_number: args.slot_number,
        ..Default::default()
    };

    let body = BlockBody {
        transactions: Vec::new(),
        ommers: Vec::new(),
        // Post-Shanghai the withdrawals field is part of the body schema: emit
        // an explicit (possibly empty) list, matching the header's
        // withdrawals_root above, instead of omitting the field. Omitting it
        // produces blocks that fail `validate_block_body` — the L2 block
        // producer passes `withdrawals: None`, which previously leaked through
        // as a body without the field under an empty-root header.
        withdrawals: chain_config
            .is_shanghai_activated(args.timestamp)
            .then(|| args.withdrawals.clone().unwrap_or_default()),
    };

    // Delay applying withdrawals until the payload is requested and built
    Ok(Block::new(header, body))
}

/// The gas limit closest to `builder_gas_ceil` that a child of a block with `parent_gas_limit`
/// can have, the first London block aside; see [`child_gas_limits`]. For a parent without a
/// valid child, which no gas limit suits, it is the parent's.
pub fn calc_gas_limit(parent_gas_limit: u64, builder_gas_ceil: u64) -> u64 {
    match child_gas_limits(parent_gas_limit, 1) {
        Some(limits) => builder_gas_ceil.clamp(*limits.start(), *limits.end()),
        None => parent_gas_limit,
    }
}

#[derive(Clone)]
pub struct PayloadBuildContext {
    pub payload: Block,
    pub remaining_gas: u64,
    /// Cumulative gas spent (post-refund) for receipt tracking.
    /// Per EIP-7778 this differs from `remaining_gas` which tracks pre-refund gas.
    pub cumulative_gas_spent: u64,
    /// EIP-8037 (Amsterdam+): cumulative regular (non-state) gas used.
    pub block_regular_gas_used: u64,
    /// EIP-8037 (Amsterdam+): cumulative state gas used.
    pub block_state_gas_used: u64,
    /// Whether Amsterdam fork is active for this block.
    pub is_amsterdam: bool,
    pub receipts: Vec<Receipt>,
    pub requests: Option<Vec<EncodedRequests>>,
    pub block_value: U256,
    /// `None` if the blob base fee is past `U256::MAX`, which no transaction can pay.
    base_fee_per_blob_gas: Option<U256>,
    pub blobs_bundle: BlobsBundle,
    pub store: Store,
    pub vm: Evm,
    pub account_updates: Vec<AccountUpdate>,
    pub payload_size: u64,
    /// Sum of block-encoded RLP lengths (`Transaction::length()`) of all committed
    /// transactions in `payload.body.transactions`. Updated ONLY after a transaction
    /// is accepted into the block so rejected transactions never leak into sizing.
    txs_rlp_payload_len: usize,
    /// Conservative upper bound on `payload.header.length()` after `finalize_payload`
    /// populates `gas_used`, `blob_gas_used`, `requests_hash`, `block_access_list_hash`,
    /// and `burned_fees`.
    max_finalized_header_len: usize,
    /// Constant RLP byte length of the fixed body fields (`ommers` + optional `withdrawals`).
    body_fixed_rlp_len: usize,
    /// Set if a post-execution VM rollback (`undo_last_tx`) fails, leaving uncommitted
    /// state mutations in `vm`. Any poisoned context MUST abort immediately and never
    /// select further transactions or finalize a block.
    vm_poisoned: bool,
    /// Block Access List for EIP-7928
    pub block_access_list: Option<BlockAccessList>,
    /// Set when building from an explicit transaction list (`testing_buildBlockV1`),
    /// which carries no blob sidecars. Lets the blob path derive blob gas from the
    /// tx's versioned hashes instead of a mempool bundle.
    pub explicit_build: bool,
}

/// Computes an exact upper bound on `header.length()` after `finalize_payload`
/// populates all finalized header fields (`gas_used`, `blob_gas_used`, `requests_hash`,
/// `block_access_list_hash`, `burned_fees`).
fn max_finalized_header_len(header: &BlockHeader, config: &ChainConfig) -> usize {
    let mut worst = header.clone();
    let fork = config.fork(worst.timestamp);
    // `gas_used` starts at 0 and can grow up to `gas_limit` (RLP u64 length is monotone).
    worst.gas_used = worst.gas_used.max(worst.gas_limit);
    // `blob_gas_used` starts at 0 for Cancun+ and can grow up to the fork's max blobs.
    if fork >= Fork::Cancun || worst.blob_gas_used.is_some() {
        let max_blob_gas = config
            .get_fork_blob_schedule(worst.timestamp)
            .map_or(0, |schedule| {
                u64::from(schedule.max).saturating_mul(u64::from(GAS_PER_BLOB))
            });
        worst.blob_gas_used = Some(worst.blob_gas_used.unwrap_or(0).max(max_blob_gas));
    }
    // `requests_hash` is populated in `finalize_payload` for Prague+ (fixed 33 RLP bytes).
    if fork >= Fork::Prague {
        worst.requests_hash = Some(H256::zero());
    }
    // `block_access_list_hash` is populated in `finalize_payload` for Amsterdam+ (fixed 33 RLP bytes).
    if fork >= Fork::Amsterdam {
        worst.block_access_list_hash = Some(H256::zero());
    }
    // `burned_fees` is populated in `finalize_payload` for LStar+ (up to 9 RLP bytes).
    if fork >= Fork::LStar {
        worst.burned_fees = Some(u64::MAX);
    }
    // Note: `state_root`, `transactions_root`, `receipts_root` are fixed-width H256 (33 RLP bytes),
    // and `logs_bloom` is fixed-width Bloom ([u8; 256], 259 RLP bytes), so their values cannot
    // change the encoded header length.
    worst.length()
}

impl PayloadBuildContext {
    pub fn new(
        payload: Block,
        storage: &Store,
        blockchain_type: &BlockchainType,
    ) -> Result<Self, EvmError> {
        Self::new_with_block_hash_cache(payload, storage, blockchain_type, BTreeMap::new())
    }

    /// Same as `new`, but pre-seeds the vm database's BLOCKHASH cache.
    /// Used by the t8n tool, where ancestor hashes come from the test's
    /// environment rather than from stored canonical headers.
    pub fn new_with_block_hash_cache(
        payload: Block,
        storage: &Store,
        blockchain_type: &BlockchainType,
        block_hash_cache: BTreeMap<BlockNumber, BlockHash>,
    ) -> Result<Self, EvmError> {
        storage
            .require_block_production()
            .map_err(|e| EvmError::DB(e.to_string()))?;
        let config = storage.get_chain_config();
        let base_fee_per_blob_gas = blob_base_fee(&payload.header, &config);

        let parent_header = storage
            .get_block_header_by_hash(payload.header.parent_hash)
            .map_err(|e| EvmError::DB(e.to_string()))?
            .ok_or_else(|| EvmError::DB("parent header not found".to_string()))?;
        let vm_db = StoreVmDatabase::new_with_unshared_state_view_and_block_hash_cache(
            storage.clone(),
            parent_header,
            block_hash_cache,
        )?;
        let mut vm = new_evm(blockchain_type, vm_db)?;

        // Enable BAL recording for Amsterdam and later forks (EIP-7928)
        if config.is_amsterdam_activated(payload.header.timestamp) {
            vm.enable_bal_recording();
            // Set index 0 for pre-execution phase (system contracts)
            vm.set_bal_index(0);
        }

        let is_amsterdam = config.is_amsterdam_activated(payload.header.timestamp);
        let blobs_bundle_version = if config.fork(payload.header.timestamp) >= Fork::Osaka {
            1
        } else {
            0
        };
        let txs_rlp_payload_len: usize = payload
            .body
            .transactions
            .iter()
            .map(RLPEncode::length)
            .sum();
        let max_finalized_header_len = max_finalized_header_len(&payload.header, &config);
        let body_fixed_rlp_len = payload.body.ommers.length()
            + payload
                .body
                .withdrawals
                .as_ref()
                .map_or(0, RLPEncode::length);
        let payload_size = {
            let txs_list_len = ethrex_rlp::encode::list_length(txs_rlp_payload_len);
            let block_payload_len = max_finalized_header_len
                .saturating_add(txs_list_len)
                .saturating_add(body_fixed_rlp_len);
            ethrex_rlp::encode::list_length(block_payload_len) as u64
        };
        Ok(PayloadBuildContext {
            remaining_gas: payload.header.gas_limit,
            cumulative_gas_spent: 0,
            block_regular_gas_used: 0,
            block_state_gas_used: 0,
            is_amsterdam,
            receipts: vec![],
            requests: config
                .is_prague_activated(payload.header.timestamp)
                .then_some(Vec::new()),
            block_value: U256::zero(),
            base_fee_per_blob_gas,
            payload,
            blobs_bundle: BlobsBundle {
                version: blobs_bundle_version,
                ..BlobsBundle::default()
            },
            store: storage.clone(),
            vm,
            account_updates: Vec::new(),
            payload_size,
            txs_rlp_payload_len,
            max_finalized_header_len,
            body_fixed_rlp_len,
            vm_poisoned: false,
            block_access_list: None,
            explicit_build: false,
        })
    }

    /// Conservative upper bound on the finalized RLP-encoded block length if a transaction
    /// with block-encoded RLP length `additional_tx_rlp_len` (`tx.length()`) is appended
    /// to `payload.body.transactions`.
    pub fn projected_rlp_block_size(&self, additional_tx_rlp_len: usize) -> u64 {
        let txs_payload_len = self
            .txs_rlp_payload_len
            .saturating_add(additional_tx_rlp_len);
        let txs_list_len = ethrex_rlp::encode::list_length(txs_payload_len);
        let block_payload_len = self
            .max_finalized_header_len
            .saturating_add(txs_list_len)
            .saturating_add(self.body_fixed_rlp_len);
        ethrex_rlp::encode::list_length(block_payload_len) as u64
    }

    /// EIP-7928: the withdrawals and the request system calls that end the block take the
    /// access list index after its last transaction, n + 1, and the list has every withdrawal
    /// recipient, as on block import. A builder calls this after the transactions, before
    /// `apply_withdrawals` and `extract_requests`, in that order.
    pub fn set_post_transaction_bal_index(&mut self) {
        if !self.is_amsterdam {
            return;
        }
        let post_tx_index =
            u32::try_from(self.payload.body.transactions.len() + 1).unwrap_or(u32::MAX);
        self.vm.set_bal_index(post_tx_index);
        if let Some(recorder) = self.vm.db.bal_recorder_mut()
            && let Some(withdrawals) = &self.payload.body.withdrawals
        {
            recorder.extend_touched_addresses(withdrawals.iter().map(|w| w.address));
        }
    }

    /// Whether the block access list recorded so far has more items than EIP-7928 allows in
    /// the block. `finalize_payload` fails on one that does.
    pub fn exceeds_block_access_list_limit(&self) -> bool {
        self.exceeds_block_access_list_limit_with(0)
    }

    /// Same as [`Self::exceeds_block_access_list_limit`], once the list has `items` more.
    pub fn exceeds_block_access_list_limit_with(&self, items: u64) -> bool {
        let max_items = self.payload.header.gas_limit / BAL_ITEM_COST;
        self.is_amsterdam && self.block_access_list_items().saturating_add(items) > max_items
    }

    /// The items of the block access list recorded so far, none before Amsterdam.
    pub fn block_access_list_items(&self) -> u64 {
        let recorder = self.vm.db.bal_recorder.as_ref();
        recorder.map_or(0, |recorder| recorder.item_count())
    }

    /// Returns `true` if a post-execution VM rollback failed on this context.
    pub fn is_vm_poisoned(&self) -> bool {
        self.vm_poisoned
    }

    pub fn gas_used(&self) -> u64 {
        if self.is_amsterdam {
            // EIP-8037: block gas = max(sum_regular, sum_state)
            self.block_regular_gas_used.max(self.block_state_gas_used)
        } else {
            self.payload.header.gas_limit - self.remaining_gas
        }
    }
}

impl PayloadBuildContext {
    fn parent_hash(&self) -> BlockHash {
        self.payload.header.parent_hash
    }

    pub fn block_number(&self) -> BlockNumber {
        self.payload.header.number
    }

    fn chain_config(&self) -> ChainConfig {
        self.store.get_chain_config()
    }

    fn base_fee_per_gas(&self) -> Option<u64> {
        self.payload.header.base_fee_per_gas
    }
}

/// A transaction skipped by `build_payload_t8n`, with the reason string
/// reported in the t8n `rejected` output.
#[derive(Debug, Clone)]
pub struct T8nRejectedTransaction {
    pub index: usize,
    pub hash: H256,
    pub error: String,
}

#[derive(Debug, Clone)]
pub struct PayloadBuildResult {
    pub blobs_bundle: BlobsBundle,
    pub block_value: U256,
    pub receipts: Vec<Receipt>,
    pub requests: Vec<EncodedRequests>,
    pub account_updates: Vec<AccountUpdate>,
    pub payload: Block,
    /// Block Access List for EIP-7928
    pub block_access_list: Option<BlockAccessList>,
}

impl From<PayloadBuildContext> for PayloadBuildResult {
    fn from(value: PayloadBuildContext) -> Self {
        let PayloadBuildContext {
            blobs_bundle,
            block_value,
            requests,
            receipts,
            account_updates,
            payload,
            block_access_list,
            ..
        } = value;

        Self {
            blobs_bundle,
            block_value,
            requests: requests.unwrap_or_default(),
            receipts,
            account_updates,
            payload,
            block_access_list,
        }
    }
}

impl Blockchain {
    /// Fetches the latest finalized payload for `payload_id`.
    ///
    /// Because `initiate_payload_build` publishes a finalized empty baseline before
    /// returning `payload_id`, `get_payload` ALWAYS atomically freezes the latest
    /// finalized candidate, signals cancellation to any running speculative rebuild
    /// loop, releases the registry mutex, and clones/returns the frozen result
    /// immediately without awaiting speculative work. Concurrent callers receive
    /// the exact same frozen candidate.
    pub async fn get_payload(&self, payload_id: u64) -> Result<PayloadBuildResult, ChainError> {
        self.storage.require_block_production()?;
        let shared = {
            let mut guard = self.payloads.lock().await;
            let idx = guard
                .iter()
                .position(|(id, _)| *id == payload_id)
                .ok_or(ChainError::UnknownPayload)?;
            match &mut guard[idx].1 {
                PayloadOrTask::Payload(payload) => Arc::clone(payload),
                PayloadOrTask::Task(task) => {
                    task.cancel.cancel();
                    task.frozen = true;
                    Arc::clone(&task.latest)
                }
            }
        };
        Ok((*shared).clone())
    }

    /// Reconciles active speculative payload-building loops AND in-flight optional Stage-2
    /// initial fills against the CURRENT committed canonical head snapshot read INSIDE the
    /// `worker_tracker` -> `payloads` mutexes (covering extensions, equal-height reorgs, and
    /// sync-driven head advances without stale-hash sweep races).
    ///
    /// Completed candidates and payload IDs are retained under normal `MAX_PAYLOADS`
    /// retention so a subsequent `engine_getPayload` for an older ID still succeeds.
    pub async fn cancel_superseded_payload_builds(&self) {
        self.cancel_superseded_payload_builds_with_tracker(&NODE_PAYLOAD_WORKERS)
            .await;
    }

    pub(crate) async fn cancel_superseded_payload_builds_with_tracker(
        &self,
        tracker: &tokio::sync::Mutex<PayloadWorkerTracker>,
    ) {
        let tracker_guard = tracker.lock().await;
        let payloads = self.payloads.lock().await;
        let (_, canonical_head) = self.storage.canonical_head_snapshot();
        let canonical_head_hash = canonical_head.hash();
        let instance_key = (self as *const Blockchain) as usize;
        for (&(inst, _), pending) in &tracker_guard.pending_baselines {
            if inst == instance_key && pending.parent_hash != canonical_head_hash {
                pending.cancel_stage2();
            }
        }
        for (_, entry) in payloads.iter() {
            if let PayloadOrTask::Task(task) = entry
                && task.parent_hash != canonical_head_hash
            {
                task.cancel.cancel();
            }
        }
    }

    /// Immediately closes payload-builder admission and signals cancellation to all
    /// registered, baseline, and evicted payload build workers without blocking on drain.
    /// Called at the start of node shutdown (before Auth-RPC runtime teardown) so active
    /// builders begin unwinding right away in parallel with RPC teardown.
    pub async fn begin_payload_build_shutdown(&self) {
        self.begin_payload_build_shutdown_with_tracker(&NODE_PAYLOAD_WORKERS)
            .await;
    }

    pub(crate) async fn begin_payload_build_shutdown_with_tracker(
        &self,
        tracker: &tokio::sync::Mutex<PayloadWorkerTracker>,
    ) {
        {
            let payloads = self.payloads.lock().await;
            for (_, entry) in payloads.iter() {
                if let PayloadOrTask::Task(task) = entry {
                    task.cancel.cancel();
                }
            }
        }
        let mut guard = tracker.lock().await;
        guard.shutting_down = true;
        for (_, cancel, _) in &guard.workers {
            cancel.cancel();
        }
        for pending in guard.pending_baselines.values() {
            pending.cancel();
        }
    }

    /// Closes payload-builder admission, cancels all active, baseline, and evicted
    /// background payload build workers, and drains BOTH their async supervisor handles
    /// and all runtime-independent active blocking closures (bounded by `timeout`) outside
    /// the `payloads` registry lock before storage shutdown flushes the DB.
    ///
    /// Returns `true` only when ALL tracked workers AND all active blocking closures have
    /// exited before `timeout`. Any workers that outlast `timeout` remain tracked in the
    /// worker registry rather than being detached.
    pub async fn cancel_and_drain_payload_builds(&self, timeout: Duration) -> bool {
        self.cancel_and_drain_payload_builds_with_tracker(&NODE_PAYLOAD_WORKERS, timeout)
            .await
    }

    pub(crate) async fn cancel_and_drain_payload_builds_with_tracker(
        &self,
        tracker: &tokio::sync::Mutex<PayloadWorkerTracker>,
        timeout: Duration,
    ) -> bool {
        {
            let payloads = self.payloads.lock().await;
            for (_, entry) in payloads.iter() {
                if let PayloadOrTask::Task(task) = entry {
                    task.cancel.cancel();
                }
            }
        }
        let (mut workers, active_blocking, blocking_drained) = {
            let mut guard = tracker.lock().await;
            guard.shutting_down = true;
            for (_, cancel, _) in &guard.workers {
                cancel.cancel();
            }
            for pending in guard.pending_baselines.values() {
                pending.cancel();
            }
            (
                std::mem::take(&mut guard.workers),
                Arc::clone(&guard.active_blocking),
                Arc::clone(&guard.blocking_drained),
            )
        };
        let deadline = tokio::time::Instant::now() + timeout;
        let mut remaining = Vec::new();
        let mut timed_out = false;
        while let Some((entry_id, cancel, mut handle)) = workers.pop() {
            if timed_out {
                if !handle.is_finished() {
                    remaining.push((entry_id, cancel, handle));
                }
                continue;
            }
            tokio::select! {
                biased;
                _ = &mut handle => {}
                _ = tokio::time::sleep_until(deadline) => {
                    timed_out = true;
                    if !handle.is_finished() {
                        remaining.push((entry_id, cancel, handle));
                    }
                }
            }
        }
        if !remaining.is_empty() {
            let still_running = remaining.len();
            let mut guard = tracker.lock().await;
            guard.workers.extend(remaining);
            warn!(
                ?timeout,
                still_running,
                "Timed out waiting for payload-building workers to drain during shutdown; keeping unfinished workers tracked"
            );
            return false;
        }
        // Even if all async supervisor handles finished (for example because the dedicated
        // Auth-RPC runtime tore down and dropped its tasks), wait for every admitted blocking
        // closure to exit and release its `Blockchain`/`Store` handles before returning `true`.
        loop {
            let mut notified = std::pin::pin!(blocking_drained.notified());
            notified.as_mut().enable();
            if active_blocking.load(AtomicOrdering::Acquire) == 0 {
                return true;
            }
            tokio::select! {
                biased;
                _ = &mut notified => {}
                _ = tokio::time::sleep_until(deadline) => {
                    let active = active_blocking.load(AtomicOrdering::Acquire);
                    if active == 0 {
                        return true;
                    }
                    warn!(
                        ?timeout,
                        active_blocking = active,
                        "Timed out waiting for active payload-building blocking closures to exit during shutdown"
                    );
                    return false;
                }
            }
        }
    }

    /// Starts a payload build process. The built payload can be retrieved by calling `get_payload`.
    ///
    /// Deduplicates by `payload_id`, tracks and bounds the finalized empty baseline build
    /// BEFORE returning `Ok(())` (bypassing `speculative_permits` so `get_payload` can always
    /// answer immediately, and returning `Err` on baseline failure, timeout, panic, or shutdown
    /// so FCU never emits an unusable `payloadId`), then spawns a background worker that
    /// immediately attempts a transaction-bearing build and runs coalesced, cooperatively
    /// cancellable speculative rebuilds at `SPECULATIVE_REBUILD_INTERVAL` up to
    /// `slot_deadline - SLOT_END_ADMISSION_MARGIN` (at most one active speculative build node-wide).
    pub async fn initiate_payload_build(
        self: Arc<Blockchain>,
        payload: Block,
        payload_id: u64,
    ) -> Result<(), ChainError> {
        self.initiate_payload_build_with_runtime(
            payload,
            payload_id,
            PayloadBuildRuntime::production(),
        )
        .await
    }

    /// Reserves and starts (or joins) the initial empty baseline build for `payload_id`
    /// under `worker_tracker` -> `self.payloads` without awaiting blocking completion.
    ///
    /// Engine API FCU holds `fcu_lock` across this call (so registration order and
    /// deduplication follow FCU arrival order), then drops `fcu_lock` BEFORE calling
    /// [`PendingPayloadBuild::wait`] so a stalled blocking baseline never blocks later FCUs.
    pub async fn reserve_payload_build_with_deadline(
        self: Arc<Blockchain>,
        payload: Block,
        payload_id: u64,
        baseline_deadline: tokio::time::Instant,
    ) -> Result<PendingPayloadBuild, ChainError> {
        self.reserve_payload_build_with_runtime_and_deadline(
            payload,
            payload_id,
            PayloadBuildRuntime::production(),
            baseline_deadline,
        )
        .await
    }

    /// Like [`initiate_payload_build`], bounding the initial empty baseline build by an
    /// absolute monotonic `baseline_deadline` (checked before admission/spawning so an
    /// already-expired request budget never submits blocking work).
    pub async fn initiate_payload_build_with_deadline(
        self: Arc<Blockchain>,
        payload: Block,
        payload_id: u64,
        baseline_deadline: tokio::time::Instant,
    ) -> Result<(), ChainError> {
        self.reserve_payload_build_with_deadline(payload, payload_id, baseline_deadline)
            .await?
            .wait()
            .await
    }

    pub(crate) async fn initiate_payload_build_with_runtime(
        self: Arc<Blockchain>,
        payload: Block,
        payload_id: u64,
        runtime: PayloadBuildRuntime,
    ) -> Result<(), ChainError> {
        let baseline_deadline = tokio::time::Instant::now() + runtime.baseline_timeout;
        self.initiate_payload_build_with_runtime_and_deadline(
            payload,
            payload_id,
            runtime,
            baseline_deadline,
        )
        .await
    }

    pub(crate) async fn initiate_payload_build_with_runtime_and_deadline(
        self: Arc<Blockchain>,
        payload: Block,
        payload_id: u64,
        runtime: PayloadBuildRuntime,
        baseline_deadline: tokio::time::Instant,
    ) -> Result<(), ChainError> {
        self.reserve_payload_build_with_runtime_and_deadline(
            payload,
            payload_id,
            runtime,
            baseline_deadline,
        )
        .await?
        .wait()
        .await
    }

    pub(crate) async fn reserve_payload_build_with_runtime_and_deadline(
        self: Arc<Blockchain>,
        payload: Block,
        payload_id: u64,
        runtime: PayloadBuildRuntime,
        baseline_deadline: tokio::time::Instant,
    ) -> Result<PendingPayloadBuild, ChainError> {
        self.storage.require_block_production()?;
        // EIP-8070: a node that builds payloads SHOULD permanently act as an eager
        // provider, so it holds complete blob data for every blob tx it may include.
        // Inert unless blob sampling is enabled.
        self.mempool.latch_eager_provider();

        // Check the absolute request deadline BEFORE reserving or spawning any work so an
        // already-expired FCU wait budget never submits a baseline build.
        if tokio::time::Instant::now() >= baseline_deadline {
            return Err(ChainError::Custom(
                "Initial empty baseline payload build deadline already expired".to_owned(),
            ));
        }

        let parent_hash = payload.header.parent_hash;
        let now_mono = runtime.clock.now_monotonic();
        let now_wall = runtime.clock.now_wall();
        let slot_deadline = derive_slot_deadline(
            now_mono,
            now_wall,
            payload.header.timestamp,
            runtime.slot_duration,
        );
        let admission_cutoff = slot_deadline
            .checked_sub(runtime.admission_margin)
            .map_or(now_mono, |c| c.max(now_mono));

        // Atomically deduplicate against BOTH already-registered payloads AND in-flight
        // baseline reservations under `worker_tracker` -> `self.payloads` BEFORE spawning.
        // Concurrent requests for the same `payload_id` share one baseline execution;
        // distinct IDs are bounded by `baseline_permits` (separate from speculative permits)
        // and capped at `MAX_PAYLOADS` pending reservations so stalled storage cannot pile
        // up unbounded blocking baseline builds.
        let worker_tracker = Arc::clone(&runtime.worker_tracker);
        let pending_key = (Arc::as_ptr(&self) as usize, payload_id);
        let (rx, waiter_guard) = {
            let mut tracker_guard =
                match tokio::time::timeout_at(baseline_deadline, worker_tracker.lock()).await {
                    Ok(guard) => guard,
                    Err(_) => {
                        return Err(ChainError::Custom(
                            "Initial empty baseline payload build timed out".to_owned(),
                        ));
                    }
                };
            if tracker_guard.shutting_down {
                return Err(ChainError::Custom(
                    "Payload builder is shutting down".to_owned(),
                ));
            }
            tracker_guard
                .workers
                .retain(|(_, _, handle)| !handle.is_finished());

            {
                let payloads =
                    match tokio::time::timeout_at(baseline_deadline, self.payloads.lock()).await {
                        Ok(guard) => guard,
                        Err(_) => {
                            return Err(ChainError::Custom(
                                "Initial empty baseline payload build timed out".to_owned(),
                            ));
                        }
                    };
                if payloads.iter().any(|(id, _)| *id == payload_id) {
                    return Ok(PendingPayloadBuild { inner: None });
                }
            }

            if tokio::time::Instant::now() >= baseline_deadline {
                return Err(ChainError::Custom(
                    "Initial empty baseline payload build deadline already expired".to_owned(),
                ));
            }

            let joined = tracker_guard
                .pending_baselines
                .get(&pending_key)
                .and_then(|pending| {
                    pending
                        .try_join(baseline_deadline)
                        .map(|guard| (pending.rx.clone(), guard))
                });

            if let Some((rx, guard)) = joined {
                (rx, guard)
            } else {
                let pending_for_instance = tracker_guard
                    .pending_baselines
                    .keys()
                    .filter(|(inst, _)| *inst == pending_key.0)
                    .count();
                if !tracker_guard.pending_baselines.contains_key(&pending_key)
                    && pending_for_instance >= MAX_PAYLOADS
                {
                    return Err(ChainError::Custom(
                        "Too many pending initial baseline payload builds".to_owned(),
                    ));
                }

                let baseline_entry_id = NEXT_ENTRY_ID.fetch_add(1, AtomicOrdering::Relaxed);
                let initial_waiter_id = NEXT_ENTRY_ID.fetch_add(1, AtomicOrdering::Relaxed);
                let baseline_cancel = CancellationToken::new();
                let state = Arc::new(std::sync::Mutex::new(PendingBaselineState {
                    waiter_deadlines: vec![(initial_waiter_id, baseline_deadline)],
                    closed: false,
                    cancel: baseline_cancel.clone(),
                    stage2_cancel: None,
                    deadline_notify: Arc::new(tokio::sync::Notify::new()),
                }));
                let (tx, rx) = tokio::sync::watch::channel::<Option<Result<(), String>>>(None);
                tracker_guard.pending_baselines.insert(
                    pending_key,
                    PendingBaseline {
                        entry_id: baseline_entry_id,
                        parent_hash,
                        state: Arc::clone(&state),
                        rx: rx.clone(),
                    },
                );
                let guard = BaselineWaiterGuard {
                    waiter_id: initial_waiter_id,
                    state: Arc::clone(&state),
                };

                let self_task = self.clone();
                let worker_tracker_task = Arc::clone(&worker_tracker);
                let baseline_permits = Arc::clone(&tracker_guard.baseline_permits);
                let cancel_task = baseline_cancel.clone();
                let state_task = Arc::clone(&state);

                let baseline_worker = tokio::task::spawn(async move {
                    enum PermitWaitCheck {
                        Continue(tokio::time::Instant),
                        Cancelled,
                        TimedOut,
                    }

                    // Acquire a dedicated baseline permit (separate from speculative permits)
                    // bounded by the active waiters' maximum deadline and cancellation before
                    // spawning the blocking thread so stalled storage cannot accumulate
                    // unbounded blocking baseline builds or submit work after all callers expire.
                    let baseline_permit = loop {
                        let check = {
                            let mut st = state_task.lock().unwrap_or_else(|e| e.into_inner());
                            let max_deadline = st.max_active_deadline();
                            if st.closed || st.cancel.is_cancelled() || max_deadline.is_none() {
                                st.closed = true;
                                PermitWaitCheck::Cancelled
                            } else if let Some(d) = max_deadline {
                                if tokio::time::Instant::now() >= d {
                                    // Atomically retire this reservation under `state_task` lock so
                                    // no concurrent duplicate can join and extend `max_deadline`
                                    // after we decide to time out.
                                    st.closed = true;
                                    st.cancel.cancel();
                                    PermitWaitCheck::TimedOut
                                } else {
                                    PermitWaitCheck::Continue(d)
                                }
                            } else {
                                st.closed = true;
                                PermitWaitCheck::Cancelled
                            }
                        };
                        let cur_deadline = match check {
                            PermitWaitCheck::Continue(d) => d,
                            PermitWaitCheck::Cancelled => {
                                finish_pending_baseline(
                                    &worker_tracker_task,
                                    pending_key,
                                    baseline_entry_id,
                                    &state_task,
                                    &tx,
                                    Err("Initial empty baseline payload build was cancelled"
                                        .to_owned()),
                                )
                                .await;
                                return;
                            }
                            PermitWaitCheck::TimedOut => {
                                finish_pending_baseline(
                                    &worker_tracker_task,
                                    pending_key,
                                    baseline_entry_id,
                                    &state_task,
                                    &tx,
                                    Err("Initial empty baseline payload build timed out"
                                        .to_owned()),
                                )
                                .await;
                                return;
                            }
                        };
                        tokio::select! {
                            biased;
                            _ = cancel_task.cancelled() => {
                                finish_pending_baseline(
                                    &worker_tracker_task,
                                    pending_key,
                                    baseline_entry_id,
                                    &state_task,
                                    &tx,
                                    Err("Initial empty baseline payload build was cancelled".to_owned()),
                                )
                                .await;
                                return;
                            }
                            permit = baseline_permits.clone().acquire_owned() => match permit {
                                Ok(permit) => break permit,
                                Err(_) => {
                                    finish_pending_baseline(
                                        &worker_tracker_task,
                                        pending_key,
                                        baseline_entry_id,
                                        &state_task,
                                        &tx,
                                        Err("Initial empty baseline permit semaphore closed".to_owned()),
                                    )
                                    .await;
                                    return;
                                }
                            },
                            _ = tokio::time::sleep_until(cur_deadline) => {
                                // Loop atomically re-checks `max_active_deadline()` under
                                // `state_task` lock in case another waiter joined with a later budget.
                            }
                        }
                    };

                    // Re-check shutdown, live reservation ownership, and active deadline
                    // atomically under `tracker_guard` + `state_task` (retiring without
                    // dropping the lock on rejection), and increment `active_blocking` BEFORE
                    // releasing `tracker_guard` so shutdown draining can never observe zero
                    // while this blocking job is admitted.
                    let blocking_handle = {
                        let mut tracker_guard = worker_tracker_task.lock().await;
                        let owns_reservation = tracker_guard
                            .pending_baselines
                            .get(&pending_key)
                            .is_some_and(|pending| pending.entry_id == baseline_entry_id);
                        let submission_rejection = {
                            let mut st = state_task.lock().unwrap_or_else(|e| e.into_inner());
                            let max_deadline = st.max_active_deadline();
                            if tracker_guard.shutting_down {
                                st.closed = true;
                                st.cancel.cancel();
                                Some("Payload builder is shutting down".to_owned())
                            } else if !owns_reservation
                                || st.closed
                                || st.cancel.is_cancelled()
                                || max_deadline.is_none()
                            {
                                st.closed = true;
                                Some(
                                    "Initial empty baseline payload build was cancelled".to_owned(),
                                )
                            } else if max_deadline.is_some_and(|d| tokio::time::Instant::now() >= d)
                            {
                                st.closed = true;
                                st.cancel.cancel();
                                Some("Initial empty baseline payload build timed out".to_owned())
                            } else {
                                None
                            }
                        };
                        if let Some(reason) = submission_rejection {
                            if owns_reservation {
                                tracker_guard.pending_baselines.remove(&pending_key);
                            }
                            let _ = tx.send(Some(Err(reason)));
                            drop(tracker_guard);
                            drop(baseline_permit);
                            return;
                        }
                        tracker_guard
                            .active_blocking
                            .fetch_add(1, AtomicOrdering::AcqRel);
                        let blocking_guard = ActiveBlockingBuildGuard {
                            active_blocking: Arc::clone(&tracker_guard.active_blocking),
                            blocking_drained: Arc::clone(&tracker_guard.blocking_drained),
                        };
                        let blockchain_for_empty = self_task.clone();
                        let empty_payload_template = payload.clone();
                        let cancel_for_empty = cancel_task.clone();
                        let state_for_blocking = Arc::clone(&state_task);
                        #[cfg(test)]
                        let initial_hook = runtime.initial_hook.clone();
                        tokio::task::spawn_blocking(move || {
                            let _blocking_guard = blocking_guard;
                            let _baseline_permit = baseline_permit;
                            let active_max_deadline = {
                                let mut st =
                                    state_for_blocking.lock().unwrap_or_else(|e| e.into_inner());
                                let max_deadline = st.max_active_deadline();
                                if st.closed || st.cancel.is_cancelled() || max_deadline.is_none() {
                                    st.closed = true;
                                    None
                                } else if let Some(d) = max_deadline {
                                    if tokio::time::Instant::now() >= d {
                                        // Atomically retire under `state_for_blocking` lock so no
                                        // concurrent duplicate can join and extend the deadline
                                        // before async cleanup runs.
                                        st.closed = true;
                                        st.cancel.cancel();
                                        None
                                    } else {
                                        Some(d)
                                    }
                                } else {
                                    st.closed = true;
                                    None
                                }
                            };
                            if active_max_deadline.is_none() {
                                return Ok((SpeculativeBuildOutcome::Cancelled, None, false));
                            }
                            #[cfg(test)]
                            if let Some(hook) = initial_hook {
                                let seq_before = blockchain_for_empty.mempool.tx_seq();
                                let mempool_empty =
                                    matches!(blockchain_for_empty.mempool.status(), Ok(0));
                                let outcome = hook(
                                    &blockchain_for_empty,
                                    empty_payload_template,
                                    &cancel_for_empty,
                                )?;
                                return Ok((outcome, mempool_empty.then_some(seq_before), true));
                            }
                            // Stage 1: Always build & finalize a fast empty baseline FIRST
                            // without touching the mempool lock. This guarantees a valid
                            // fallback candidate is ready to publish even if optional Stage-2
                            // mempool filling hits lock contention, a heavy tx, or timeout.
                            let outcome = blockchain_for_empty.build_empty_payload_cancellable(
                                empty_payload_template,
                                &cancel_for_empty,
                            )?;
                            Ok::<_, ChainError>((outcome, None, false))
                        })
                    };

                    let built_outcome = match blocking_handle.await {
                        Ok(Ok((
                            SpeculativeBuildOutcome::Built(built),
                            hook_built_seq,
                            used_test_hook,
                        ))) => Ok((built, hook_built_seq, used_test_hook)),
                        Ok(Ok((SpeculativeBuildOutcome::Cancelled, _, _))) => {
                            Err("Initial empty baseline payload build was cancelled".to_owned())
                        }
                        Ok(Err(err)) => {
                            warn!(%err, payload_id, "Initial empty baseline payload build failed");
                            Err(err.to_string())
                        }
                        Err(err) => {
                            warn!(%err, payload_id, "Initial empty baseline payload build panicked");
                            Err(format!(
                                "Initial empty baseline payload build panicked: {err}"
                            ))
                        }
                    };

                    let (mut built, mut initial_built_seq, used_test_hook) = match built_outcome {
                        Ok(res) => res,
                        Err(msg) => {
                            finish_pending_baseline(
                                &worker_tracker_task,
                                pending_key,
                                baseline_entry_id,
                                &state_task,
                                &tx,
                                Err(msg),
                            )
                            .await;
                            return;
                        }
                    };

                    // Stage 2 (Optional): Now that Stage 1 produced a valid, finalized empty
                    // fallback, attempt a time-boxed populated fill so immediate `FCU -> getPayload`
                    // callers (e.g. reorg flows, devnets) include pending mempool txs.
                    //
                    // Strict safety invariants:
                    // - Bounded by the EARLIEST live waiter deadline (`min_active_deadline`) AND
                    //   dynamically woken via `deadline_notify` whenever a tighter-budget duplicate
                    //   waiter joins, so Stage 2 NEVER causes any live waiter (first or duplicate)
                    //   to time out while Stage 1's ready empty baseline could be published.
                    // - Skipped completely (zero mempool lock!) when the parent is already
                    //   superseded, earliest live waiter budget is `< 1s`, or another node-wide
                    //   speculative/fill build already holds the single speculative permit.
                    // - Rechecks parent supersession at blocking entry and registers `stage2_cancel`
                    //   so canonical head transitions immediately cancel stale Stage-2 work without
                    //   failing Stage 1.
                    // - On timeout, cancel, error, or panic, `fill_cancel` fires (unwinding closure
                    //   retains `spec_permit` + `ActiveBlockingBuildGuard` until exit) and Stage 1's
                    //   already-finalized empty baseline is published immediately.
                    if !used_test_hook {
                        let stage2_earliest_remaining = {
                            let st = state_task.lock().unwrap_or_else(|e| e.into_inner());
                            if st.closed || st.cancel.is_cancelled() {
                                None
                            } else {
                                st.min_active_deadline().and_then(|d| {
                                    let now = tokio::time::Instant::now();
                                    (now < d).then(|| d.saturating_duration_since(now))
                                })
                            }
                        };
                        if let Some(remaining) = stage2_earliest_remaining
                            && remaining >= INITIAL_BASELINE_MIN_REMAINING_FOR_FILL
                            && !is_parent_superseded(&self_task.storage, parent_hash)
                            && let Ok(spec_permit) =
                                runtime.speculative_permits.clone().try_acquire_owned()
                        {
                            struct Stage2Setup {
                                fill_blocking_guard: ActiveBlockingBuildGuard,
                                fill_hard_cap: Duration,
                                fill_cancel: CancellationToken,
                                deadline_notify: Arc<tokio::sync::Notify>,
                                #[cfg(test)]
                                fill_hook: Option<TestInitialFillHook>,
                            }
                            let stage2_setup = {
                                let tracker_guard = worker_tracker_task.lock().await;
                                if tracker_guard.shutting_down
                                    || cancel_task.is_cancelled()
                                    || is_parent_superseded(&self_task.storage, parent_hash)
                                {
                                    None
                                } else {
                                    let fill_cancel = cancel_task.child_token();
                                    let deadline_notify = {
                                        let mut st =
                                            state_task.lock().unwrap_or_else(|e| e.into_inner());
                                        if st.closed
                                            || st.cancel.is_cancelled()
                                            || st.min_active_deadline().is_none_or(|d| {
                                                d.saturating_duration_since(
                                                    tokio::time::Instant::now(),
                                                ) < INITIAL_BASELINE_MIN_REMAINING_FOR_FILL
                                            })
                                        {
                                            None
                                        } else {
                                            st.stage2_cancel = Some(fill_cancel.clone());
                                            Some(Arc::clone(&st.deadline_notify))
                                        }
                                    };
                                    if let Some(deadline_notify) = deadline_notify {
                                        tracker_guard
                                            .active_blocking
                                            .fetch_add(1, AtomicOrdering::AcqRel);
                                        let fill_blocking_guard = ActiveBlockingBuildGuard {
                                            active_blocking: Arc::clone(
                                                &tracker_guard.active_blocking,
                                            ),
                                            blocking_drained: Arc::clone(
                                                &tracker_guard.blocking_drained,
                                            ),
                                        };
                                        #[cfg(test)]
                                        let fill_hook = tracker_guard.initial_fill_hook.clone();
                                        #[cfg(test)]
                                        let fill_hard_cap = tracker_guard
                                            .initial_fill_hard_timeout
                                            .unwrap_or(INITIAL_BASELINE_FILL_HARD_TIMEOUT);
                                        #[cfg(not(test))]
                                        let fill_hard_cap = INITIAL_BASELINE_FILL_HARD_TIMEOUT;
                                        Some(Stage2Setup {
                                            fill_blocking_guard,
                                            fill_hard_cap,
                                            fill_cancel,
                                            deadline_notify,
                                            #[cfg(test)]
                                            fill_hook,
                                        })
                                    } else {
                                        None
                                    }
                                }
                            };
                            if let Some(Stage2Setup {
                                fill_blocking_guard,
                                fill_hard_cap,
                                fill_cancel,
                                deadline_notify,
                                #[cfg(test)]
                                fill_hook,
                            }) = stage2_setup
                            {
                                let fill_cancel_for_blocking = fill_cancel.clone();
                                let blockchain_for_fill = self_task.clone();
                                let payload_for_fill = payload.clone();
                                let clock_for_fill = Arc::clone(&runtime.clock);
                                let fill_handle = tokio::task::spawn_blocking(move || {
                                    let _blocking_guard = fill_blocking_guard;
                                    let _spec_permit = spec_permit;
                                    if fill_cancel_for_blocking.is_cancelled()
                                        || is_parent_superseded(
                                            &blockchain_for_fill.storage,
                                            parent_hash,
                                        )
                                    {
                                        return Ok(InitialFillOutcome::Cancelled);
                                    }
                                    #[cfg(test)]
                                    if let Some(hook) = fill_hook {
                                        return hook(
                                            &blockchain_for_fill,
                                            payload_for_fill,
                                            &fill_cancel_for_blocking,
                                        );
                                    }
                                    blockchain_for_fill
                                        .build_initial_payload_cancellable_with_clock(
                                            payload_for_fill,
                                            &fill_cancel_for_blocking,
                                            INITIAL_BASELINE_FILL_BUDGET,
                                            clock_for_fill.as_ref(),
                                        )
                                });
                                let stage2_start = tokio::time::Instant::now();
                                let max_fill_deadline = stage2_start + fill_hard_cap;
                                tokio::pin!(fill_handle);
                                loop {
                                    let notified = deadline_notify.notified();
                                    tokio::pin!(notified);
                                    // Register BEFORE locking `state_task` so a concurrent
                                    // `try_join` calling `notify_waiters()` cannot be missed.
                                    notified.as_mut().enable();
                                    let current_fill_deadline = {
                                        let st =
                                            state_task.lock().unwrap_or_else(|e| e.into_inner());
                                        if st.closed || st.cancel.is_cancelled() {
                                            None
                                        } else {
                                            st.min_active_deadline().map(|earliest| {
                                                let bounded = earliest
                                                    .checked_sub(INITIAL_BASELINE_FINALIZE_RESERVE)
                                                    .unwrap_or(stage2_start);
                                                max_fill_deadline.min(bounded)
                                            })
                                        }
                                    };
                                    let Some(fill_hard_deadline) = current_fill_deadline else {
                                        fill_cancel.cancel();
                                        break;
                                    };
                                    if tokio::time::Instant::now() >= fill_hard_deadline {
                                        fill_cancel.cancel();
                                        warn!(
                                            payload_id,
                                            "Optional initial populated payload fill hit waiter deadline budget; publishing empty baseline"
                                        );
                                        break;
                                    }
                                    tokio::select! {
                                        biased;
                                        _ = cancel_task.cancelled() => {
                                            // Parent cancel already propagated to `fill_cancel`.
                                            // Publication block below will abort cleanly.
                                            break;
                                        }
                                        fill_res = &mut fill_handle => {
                                            match fill_res {
                                                Ok(Ok(InitialFillOutcome::Populated { result, built_seq })) => {
                                                    built = result;
                                                    initial_built_seq = built_seq;
                                                }
                                                Ok(Ok(InitialFillOutcome::MempoolEmpty { seq_before })) => {
                                                    // Keep already-finalized empty baseline and skip
                                                    // redundant speculative rebuild until `tx_seq` advances.
                                                    initial_built_seq = Some(seq_before);
                                                }
                                                Ok(Ok(InitialFillOutcome::Cancelled)) => {
                                                    // Keep Stage-1 empty baseline; hand off `None`.
                                                }
                                                Ok(Err(err)) => {
                                                    warn!(%err, payload_id, "Optional initial populated payload fill failed; publishing empty baseline");
                                                }
                                                Err(err) => {
                                                    warn!(%err, payload_id, "Optional initial populated payload fill panicked; publishing empty baseline");
                                                }
                                            }
                                            break;
                                        }
                                        _ = fill_cancel.cancelled() => {
                                            // Parent was superseded by a canonical head transition;
                                            // publish Stage-1 empty baseline immediately.
                                            break;
                                        }
                                        _ = tokio::time::sleep_until(fill_hard_deadline) => {
                                            fill_cancel.cancel();
                                            warn!(
                                                payload_id,
                                                "Optional initial populated payload fill timed out; publishing empty baseline"
                                            );
                                            break;
                                        }
                                        _ = notified => {
                                            // Live waiter set changed (e.g. a tighter-budget
                                            // duplicate FCU joined); recompute `fill_hard_deadline`.
                                        }
                                    }
                                }
                                let mut st = state_task.lock().unwrap_or_else(|e| e.into_inner());
                                st.stage2_cancel = None;
                            } else {
                                drop(spec_permit);
                            }
                        }
                    }

                    self_task
                        .log_glamsterdam_banner_if_first_amsterdam_block(&built.payload.header);
                    let empty_arc = Arc::new(*built);

                    // Acquire BOTH async locks (`worker_tracker_task` -> `self_task.payloads`)
                    // AND hold `state_task` through eviction, registry insertion, speculative
                    // spawn, and `tx.send(Some(Ok(())))` (all synchronous O(1) ops, zero
                    // `.await`s) so publication is 100% linearizable with `BaselineWaiterGuard::drop`.
                    let (evicted, missed) = {
                        let mut tracker_guard = worker_tracker_task.lock().await;
                        let mut payloads = self_task.payloads.lock().await;
                        let owns_reservation = tracker_guard
                            .pending_baselines
                            .get(&pending_key)
                            .is_some_and(|pending| pending.entry_id == baseline_entry_id);
                        if owns_reservation {
                            tracker_guard.pending_baselines.remove(&pending_key);
                        }
                        let mut st = state_task.lock().unwrap_or_else(|e| e.into_inner());
                        let still_live = owns_reservation
                            && !tracker_guard.shutting_down
                            && !st.closed
                            && !st.cancel.is_cancelled()
                            && st
                                .max_active_deadline()
                                .is_some_and(|d| tokio::time::Instant::now() < d);
                        st.closed = true;
                        if !still_live {
                            let reason = if tracker_guard.shutting_down {
                                "Payload builder is shutting down"
                            } else {
                                "Initial empty baseline payload build was cancelled"
                            };
                            let _ = tx.send(Some(Err(reason.to_owned())));
                            drop(st);
                            drop(payloads);
                            drop(tracker_guard);
                            drop(empty_arc);
                            return;
                        }
                        tracker_guard
                            .workers
                            .retain(|(_, _, handle)| !handle.is_finished());

                        if payloads.iter().any(|(id, _)| *id == payload_id) {
                            let _ = tx.send(Some(Ok(())));
                            drop(st);
                            drop(payloads);
                            drop(tracker_guard);
                            drop(empty_arc);
                            return;
                        }
                        let evicted = if payloads.len() >= MAX_PAYLOADS {
                            let (_, removed) = payloads.remove(0);
                            if let PayloadOrTask::Task(ref task) = removed {
                                task.cancel.cancel();
                            }
                            Some(removed)
                        } else {
                            None
                        };

                        let entry_id = NEXT_ENTRY_ID.fetch_add(1, AtomicOrdering::Relaxed);
                        let cancel_token = CancellationToken::new();
                        let already_superseded =
                            is_parent_superseded(&self_task.storage, parent_hash);
                        let build = cancel_token.clone();

                        if already_superseded {
                            // Canonical head already moved off `parent_hash` while baseline built:
                            // still register the finalized empty baseline so `getPayload` never
                            // fails with UnknownPayload, but do not spawn speculative rebuilds
                            // for a stale parent.
                            cancel_token.cancel();
                        } else {
                            let self_clone = self_task.clone();
                            let cancel_for_worker = cancel_token.clone();
                            let worker = tokio::task::spawn(async move {
                                self_clone
                                    .run_speculative_rebuilds(
                                        payload,
                                        payload_id,
                                        entry_id,
                                        parent_hash,
                                        cancel_for_worker,
                                        now_mono,
                                        admission_cutoff,
                                        slot_deadline,
                                        initial_built_seq,
                                        runtime,
                                    )
                                    .await;
                            });

                            tracker_guard
                                .workers
                                .push((entry_id, cancel_token.clone(), worker));
                        }
                        let insert_pos = payloads
                            .iter()
                            .position(|(_, entry)| match entry {
                                PayloadOrTask::Task(t) => t.arrival_seq > baseline_entry_id,
                                PayloadOrTask::Payload(_) => false,
                            })
                            .unwrap_or(payloads.len());
                        payloads.insert(
                            insert_pos,
                            (
                                payload_id,
                                PayloadOrTask::Task(PayloadBuildTask {
                                    entry_id,
                                    arrival_seq: baseline_entry_id,
                                    parent_hash,
                                    cancel: cancel_token,
                                    latest: Arc::clone(&empty_arc),
                                    frozen: false,
                                }),
                            ),
                        );
                        let _ = tx.send(Some(Ok(())));
                        drop(st);
                        // Under the `payloads` lock, so that a better block of the worker above
                        // cannot come before this one.
                        let missed = if already_superseded {
                            None
                        } else {
                            self_task
                                .built_blocks
                                .publish(&empty_arc, &build, slot_deadline)
                        };
                        (evicted, missed)
                    };
                    drop(evicted);
                    drop(missed);
                });

                tracker_guard
                    .workers
                    .push((baseline_entry_id, baseline_cancel, baseline_worker));
                (rx, guard)
            }
        };

        Ok(PendingPayloadBuild {
            inner: Some(PendingPayloadBuildInner {
                payload_id,
                baseline_deadline,
                rx,
                waiter_guard,
            }),
        })
    }

    #[allow(clippy::too_many_arguments)]
    async fn run_speculative_rebuilds(
        self: Arc<Blockchain>,
        payload: Block,
        payload_id: u64,
        entry_id: u64,
        parent_hash: BlockHash,
        cancel_token: CancellationToken,
        registered_at: tokio::time::Instant,
        admission_cutoff: tokio::time::Instant,
        slot_deadline: tokio::time::Instant,
        initial_built_seq: Option<u64>,
        runtime: PayloadBuildRuntime,
    ) {
        // When the initial candidate drained the mempool cleanly (or saw an empty mempool),
        // `initial_built_seq` records `tx_seq` captured BEFORE that build, so we avoid any
        // redundant speculative build until newer transactions arrive. When the initial build
        // hit its soft fill budget (or fell back to empty under a tight FCU budget),
        // `initial_built_seq` is `None` so the first full speculative build runs immediately.
        let mut last_built_seq: Option<u64> = initial_built_seq;
        let mut next_eligible_at = registered_at;

        loop {
            if cancel_token.is_cancelled() || is_parent_superseded(&self.storage, parent_hash) {
                break;
            }
            let now = runtime.clock.now_monotonic();
            if now >= admission_cutoff {
                break;
            }

            // Enforce the minimum rebuild cadence (1s) measured from the previous
            // build's actual blocking start so rapid mempool bursts coalesce into one
            // speculative rebuild per tick.
            if now < next_eligible_at {
                if next_eligible_at >= admission_cutoff {
                    break;
                }
                tokio::select! {
                    biased;
                    _ = cancel_token.cancelled() => break,
                    _ = runtime.clock.sleep_until(next_eligible_at) => {}
                }
                continue;
            }

            // Enable `notified` BEFORE sampling `tx_seq` so a concurrent `notify_waiters()`
            // cannot be missed between checking `tx_seq` and awaiting notification.
            let mut notified = std::pin::pin!(self.mempool.tx_added().notified());
            notified.as_mut().enable();
            let current_seq = self.mempool.tx_seq();
            if last_built_seq.is_some_and(|built| current_seq <= built) {
                tokio::select! {
                    biased;
                    _ = cancel_token.cancelled() => break,
                    _ = runtime.clock.sleep_until(admission_cutoff) => break,
                    _ = &mut notified => {}
                }
                continue;
            }

            // Cap to 1 active speculative blocking build node-wide. Waiting for the permit
            // cancels promptly on cancellation or cutoff.
            let permit = tokio::select! {
                biased;
                _ = cancel_token.cancelled() => break,
                _ = runtime.clock.sleep_until(admission_cutoff) => break,
                acquired = Arc::clone(&runtime.speculative_permits).acquire_owned() => {
                    match acquired {
                        Ok(permit) => permit,
                        Err(_) => break,
                    }
                }
            };

            // Recheck cancellation, committed head supersession, cutoff, and sequence
            // after acquiring the permit.
            if cancel_token.is_cancelled()
                || is_parent_superseded(&self.storage, parent_hash)
                || runtime.clock.now_monotonic() >= admission_cutoff
            {
                drop(permit);
                break;
            }
            let seq_before = self.mempool.tx_seq();
            if last_built_seq.is_some_and(|built| seq_before <= built) {
                drop(permit);
                continue;
            }

            let blockchain = self.clone();
            let payload_clone = payload.clone();
            let cancel_for_blocking = cancel_token.clone();
            let clock_for_blocking = Arc::clone(&runtime.clock);
            #[cfg(test)]
            let speculative_hook = runtime.speculative_hook.clone();

            // Atomically check shutdown and register this blocking closure in
            // `active_blocking` BEFORE spawning so shutdown drain cannot miss it even
            // if the supervising async task is dropped during Auth-RPC runtime teardown.
            let blocking_guard = {
                let tracker_guard = runtime.worker_tracker.lock().await;
                if tracker_guard.shutting_down
                    || cancel_token.is_cancelled()
                    || is_parent_superseded(&self.storage, parent_hash)
                {
                    drop(permit);
                    break;
                }
                tracker_guard
                    .active_blocking
                    .fetch_add(1, AtomicOrdering::AcqRel);
                ActiveBlockingBuildGuard {
                    active_blocking: Arc::clone(&tracker_guard.active_blocking),
                    blocking_drained: Arc::clone(&tracker_guard.blocking_drained),
                }
            };

            // Move `permit` and `blocking_guard` into the blocking closure so both remain
            // charged through actual blocking exit (including unwind on panic). Record the
            // actual blocking execution start time for cadence accounting and enforce
            // `slot_deadline` at cooperative checkpoints.
            let build_res = tokio::task::spawn_blocking(move || {
                let _blocking_guard = blocking_guard;
                let _permit = permit;
                let actual_start = clock_for_blocking.now_monotonic();
                if cancel_for_blocking.is_cancelled()
                    || actual_start >= admission_cutoff
                    || is_parent_superseded(&blockchain.storage, parent_hash)
                {
                    return (actual_start, Ok(SpeculativeBuildOutcome::Cancelled));
                }
                #[cfg(test)]
                if let Some(hook) = speculative_hook {
                    return (
                        actual_start,
                        hook(
                            &blockchain,
                            payload_clone,
                            &cancel_for_blocking,
                            Some((clock_for_blocking.as_ref(), slot_deadline)),
                        ),
                    );
                }
                let res = blockchain.build_payload_speculative_with_deadline(
                    payload_clone,
                    &cancel_for_blocking,
                    Some((clock_for_blocking.as_ref(), slot_deadline)),
                );
                (actual_start, res)
            })
            .await;

            match build_res {
                Ok((actual_start, Ok(SpeculativeBuildOutcome::Built(built)))) => {
                    next_eligible_at = actual_start + runtime.rebuild_interval;
                    self.log_glamsterdam_banner_if_first_amsterdam_block(&built.payload.header);
                    last_built_seq = Some(seq_before);
                    if cancel_token.is_cancelled() || runtime.clock.now_monotonic() >= slot_deadline
                    {
                        break;
                    }
                    let built_arc = Arc::new(*built);
                    // Pure O(1) candidate swap under the `payloads` registry lock (no mempool
                    // locks or I/O under the mutex so `get_payload` never stalls behind mempool
                    // contention). Discarded candidate is dropped outside the mutex.
                    //
                    // Monotone `blockValue`: once an entry holds a populated payload, only
                    // replace it when the new candidate achieves `block_value >= existing`.
                    // Keep the rebuild loop running when a lower-value candidate is skipped so
                    // a later, higher-value rebuild can still upgrade the payload.
                    let mut missed = None;
                    let (keep_running, discarded) = {
                        let mut guard = self.payloads.lock().await;
                        if let Some((_, PayloadOrTask::Task(task))) =
                            guard.iter_mut().find(|(id, entry)| {
                                *id == payload_id
                                    && matches!(entry, PayloadOrTask::Task(t) if t.entry_id == entry_id)
                            })
                        {
                            if !task.frozen
                                && !task.cancel.is_cancelled()
                                && runtime.clock.now_monotonic() < slot_deadline
                                && !is_parent_superseded(&self.storage, task.parent_hash)
                            {
                                if should_replace_candidate(&task.latest, &built_arc) {
                                    missed = self.built_blocks.publish(
                                        &built_arc,
                                        &task.cancel,
                                        slot_deadline,
                                    );
                                    let prev = std::mem::replace(&mut task.latest, built_arc);
                                    (true, Some(prev))
                                } else {
                                    debug!(
                                        payload_id,
                                        existing_value = %task.latest.block_value,
                                        candidate_value = %built_arc.block_value,
                                        "Keeping higher-value payload candidate over speculative rebuild"
                                    );
                                    (true, Some(built_arc))
                                }
                            } else {
                                (false, Some(built_arc))
                            }
                        } else {
                            (false, Some(built_arc))
                        }
                    };
                    drop(discarded);
                    drop(missed);
                    if !keep_running {
                        break;
                    }
                }
                Ok((_, Ok(SpeculativeBuildOutcome::Cancelled))) => {
                    break;
                }
                Ok((actual_start, Err(err))) => {
                    // Never discard an already-finalized candidate on a speculative error.
                    next_eligible_at = actual_start + runtime.rebuild_interval;
                    warn!(%err, payload_id, "Speculative payload rebuild failed; keeping previous candidate");
                    last_built_seq = Some(seq_before);
                }
                Err(err) => {
                    // Never discard an already-finalized candidate on a speculative panic.
                    next_eligible_at = runtime.clock.now_monotonic() + runtime.rebuild_interval;
                    warn!(%err, payload_id, "Speculative payload rebuild task panicked; keeping previous candidate");
                    last_built_seq = Some(seq_before);
                }
            }
        }
    }

    /// Build the given payload and keep on rebuilding it until either the slot
    /// admission cutoff is reached or `cancel_token` is cancelled.
    pub async fn build_payload_loop(
        self: Arc<Blockchain>,
        payload: Block,
        cancel_token: CancellationToken,
    ) -> Result<PayloadBuildResult, ChainError> {
        self.storage.require_block_production()?;
        let runtime = PayloadBuildRuntime::production();
        let now_mono = runtime.clock.now_monotonic();
        let now_wall = runtime.clock.now_wall();
        let slot_deadline = derive_slot_deadline(
            now_mono,
            now_wall,
            payload.header.timestamp,
            runtime.slot_duration,
        );
        let admission_cutoff = slot_deadline
            .checked_sub(runtime.admission_margin)
            .map_or(now_mono, |c| c.max(now_mono));

        let mut held_result_seq = self.mempool.tx_seq();
        let mut last_attempted_seq = held_result_seq;
        let mut res = self.build_payload(payload.clone())?;
        self.log_glamsterdam_banner_if_first_amsterdam_block(&res.payload.header);
        let mut next_eligible_at = now_mono + runtime.rebuild_interval;

        loop {
            if cancel_token.is_cancelled() {
                break;
            }
            let now = runtime.clock.now_monotonic();
            if now >= admission_cutoff {
                break;
            }
            if now < next_eligible_at {
                if next_eligible_at >= admission_cutoff {
                    break;
                }
                tokio::select! {
                    biased;
                    _ = cancel_token.cancelled() => break,
                    _ = tokio::time::sleep_until(next_eligible_at) => {}
                }
                continue;
            }

            let mut notified = std::pin::pin!(self.mempool.tx_added().notified());
            notified.as_mut().enable();
            if self.mempool.tx_seq() <= last_attempted_seq {
                tokio::select! {
                    biased;
                    _ = cancel_token.cancelled() => break,
                    _ = tokio::time::sleep_until(admission_cutoff) => break,
                    _ = &mut notified => {}
                }
                continue;
            }

            let permit = tokio::select! {
                biased;
                _ = cancel_token.cancelled() => break,
                _ = tokio::time::sleep_until(admission_cutoff) => break,
                acquired = Arc::clone(&runtime.speculative_permits).acquire_owned() => {
                    match acquired {
                        Ok(permit) => permit,
                        Err(_) => break,
                    }
                }
            };

            if cancel_token.is_cancelled() || runtime.clock.now_monotonic() >= admission_cutoff {
                drop(permit);
                break;
            }
            let seq_before = self.mempool.tx_seq();
            if seq_before <= last_attempted_seq {
                drop(permit);
                continue;
            }

            let blockchain = self.clone();
            let payload_clone = payload.clone();
            let cancel_for_blocking = cancel_token.clone();
            let clock_for_blocking = Arc::clone(&runtime.clock);
            let build_res = tokio::task::spawn_blocking(move || {
                let _permit = permit;
                let actual_start = clock_for_blocking.now_monotonic();
                if cancel_for_blocking.is_cancelled() || actual_start >= admission_cutoff {
                    return (actual_start, Ok(SpeculativeBuildOutcome::Cancelled));
                }
                let out = blockchain.build_payload_speculative_with_deadline(
                    payload_clone,
                    &cancel_for_blocking,
                    Some((clock_for_blocking.as_ref(), slot_deadline)),
                );
                (actual_start, out)
            })
            .await;

            match build_res {
                Ok((actual_start, Ok(SpeculativeBuildOutcome::Built(current_res)))) => {
                    next_eligible_at = actual_start + runtime.rebuild_interval;
                    last_attempted_seq = seq_before;
                    if !cancel_token.is_cancelled() && runtime.clock.now_monotonic() < slot_deadline
                    {
                        self.log_glamsterdam_banner_if_first_amsterdam_block(
                            &current_res.payload.header,
                        );
                        if should_replace_candidate(&res, &current_res) {
                            res = *current_res;
                            held_result_seq = seq_before;
                        }
                    } else {
                        break;
                    }
                }
                Ok((_, Ok(SpeculativeBuildOutcome::Cancelled))) => break,
                Ok((actual_start, Err(err))) => {
                    next_eligible_at = actual_start + runtime.rebuild_interval;
                    warn!(%err, "Speculative payload rebuild failed; keeping previous result");
                    last_attempted_seq = seq_before;
                }
                Err(err) => {
                    next_eligible_at = runtime.clock.now_monotonic() + runtime.rebuild_interval;
                    warn!(%err, "Payload-building task panicked; keeping previous result");
                    last_attempted_seq = seq_before;
                }
            }
        }

        // Standalone `build_payload_loop` contract: when the held payload is still
        // empty and new transactions arrived since the held result was built (even if
        // an intervening speculative attempt errored, panicked, or was cancelled),
        // perform a single rescue drain (non-empty payloads return immediately).
        // Engine API `initiate_payload_build` uses `run_speculative_rebuilds` and never
        // runs a post-cancellation rebuild.
        if res.payload.body.transactions.is_empty() && self.mempool.tx_seq() > held_result_seq {
            let blockchain = self.clone();
            match tokio::task::spawn_blocking(move || blockchain.build_payload(payload)).await {
                Ok(Ok(final_res)) => res = final_res,
                Ok(Err(err)) => {
                    warn!(%err, "Final empty-payload rescue build failed; returning previous result")
                }
                Err(err) => warn!(%err, "Final empty-payload rescue build panicked"),
            }
        }

        Ok(res)
    }

    #[cfg(test)]
    pub(crate) async fn wait_for_payload_worker_in(
        &self,
        tracker: &tokio::sync::Mutex<PayloadWorkerTracker>,
        payload_id: u64,
    ) {
        let entry_id = {
            let guard = self.payloads.lock().await;
            guard.iter().find_map(|(id, entry)| {
                if *id == payload_id
                    && let PayloadOrTask::Task(task) = entry
                {
                    Some(task.entry_id)
                } else {
                    None
                }
            })
        };
        let worker = {
            let mut guard = tracker.lock().await;
            let pos = if let Some(eid) = entry_id {
                guard.workers.iter().position(|(id, _, _)| *id == eid)
            } else {
                None
            };
            pos.map(|idx| guard.workers.remove(idx).2)
        };
        if let Some(worker) = worker {
            let _ = worker.await;
        }
    }

    /// Logs the Glamsterdam banner when `header`, a block this node just built, is the
    /// chain's first Amsterdam block. The parent is only read while the banner is still
    /// pending and Amsterdam applies to the block.
    fn log_glamsterdam_banner_if_first_amsterdam_block(&self, header: &BlockHeader) {
        if !matches!(self.options.r#type, BlockchainType::L1) || crate::glamsterdam::shown() {
            return;
        }
        let config = self.storage.get_chain_config();
        if !config.is_amsterdam_activated(header.timestamp) {
            return;
        }
        match self.storage.get_block_header_by_hash(header.parent_hash) {
            Ok(Some(parent)) => {
                if crate::glamsterdam::is_first_amsterdam_block(
                    &config,
                    parent.timestamp,
                    header.timestamp,
                ) {
                    crate::glamsterdam::log_once(header.number, header.hash());
                }
            }
            Ok(None) => {}
            Err(err) => debug!(%err, "Could not read the parent of a built payload"),
        }
    }

    /// Builds the initial finalized payload candidate published before
    /// `initiate_payload_build` returns `Ok(())`.
    ///
    /// - When the mempool is empty, builds a fast empty block and returns `Some(seq_before)`.
    /// - When the mempool is non-empty and `fill_budget > 0`, populates transactions from the
    ///   mempool (never mutating or evicting from the shared mempool) up to the soft
    ///   `fill_budget`, then finalizes withdrawals, requests, BAL, and state root. Returns
    ///   `Some(seq_before)` if the mempool was completely drained, or `None` if `fill_budget`
    ///   was reached so `run_speculative_rebuilds` follows up immediately.
    /// - When `fill_budget == 0` (superseded parent or tight remaining FCU budget), falls back
    ///   to a fast empty block and returns `None` so `run_speculative_rebuilds` populates it.
    ///
    /// Attempts a time-boxed populated initial candidate build (Stage 2) after Stage 1 has
    /// already produced a finalized empty fallback.
    ///
    /// - If `fill_budget` is zero or `cancel` is already set, returns `Cancelled` immediately
    ///   without touching the mempool lock.
    /// - If the mempool is empty, returns [`InitialFillOutcome::MempoolEmpty`] without running
    ///   a second empty EVM/trie build, allowing Stage 1's empty baseline to be published with
    ///   `Some(seq_before)` so the speculative loop skips a redundant rebuild until `tx_seq` advances.
    /// - Otherwise, fills transactions up to the soft `fill_budget` and finalizes the block,
    ///   returning `built_seq = None` whenever the soft budget stopped early so the speculative
    ///   loop immediately finishes filling the remaining mempool transactions at the same `tx_seq`.
    pub(crate) fn build_initial_payload_cancellable_with_clock(
        &self,
        payload: Block,
        cancel: &CancellationToken,
        fill_budget: Duration,
        clock: &dyn PayloadClock,
    ) -> Result<InitialFillOutcome, ChainError> {
        if cancel.is_cancelled() || fill_budget.is_zero() {
            return Ok(InitialFillOutcome::Cancelled);
        }
        let seq_before = self.mempool.tx_seq();
        if matches!(self.mempool.status(), Ok(0)) {
            return Ok(InitialFillOutcome::MempoolEmpty { seq_before });
        }
        if cancel.is_cancelled() {
            return Ok(InitialFillOutcome::Cancelled);
        }
        let _fg_guard = self.enter_foreground_activity();
        let soft_fill_deadline = clock.now_monotonic() + fill_budget;
        let (outcome, hit_soft_budget) = self.build_payload_inner(
            payload,
            None,
            Some(cancel),
            None,
            Some((clock, soft_fill_deadline)),
            false,
        )?;
        match outcome {
            SpeculativeBuildOutcome::Built(result) => Ok(InitialFillOutcome::Populated {
                result,
                built_seq: (!hit_soft_budget).then_some(seq_before),
            }),
            SpeculativeBuildOutcome::Cancelled => Ok(InitialFillOutcome::Cancelled),
        }
    }

    /// Builds a fully finalized empty baseline block (system operations, withdrawals,
    /// requests, BAL, burned fees, and state root — no mempool transactions and no
    /// mempool lock), checking `cancel` cooperatively at every phase boundary.
    pub(crate) fn build_empty_payload_cancellable(
        &self,
        payload: Block,
        cancel: &CancellationToken,
    ) -> Result<SpeculativeBuildOutcome, ChainError> {
        if cancel.is_cancelled() {
            return Ok(SpeculativeBuildOutcome::Cancelled);
        }
        let _fg_guard = self.enter_foreground_activity();
        let (outcome, _) =
            self.build_payload_inner(payload, Some(Vec::new()), Some(cancel), None, None, false)?;
        Ok(outcome)
    }

    #[cfg(test)]
    pub(crate) fn build_empty_payload(
        &self,
        payload: Block,
    ) -> Result<PayloadBuildResult, ChainError> {
        let never = CancellationToken::new();
        match self.build_empty_payload_cancellable(payload, &never)? {
            SpeculativeBuildOutcome::Built(res) => Ok(*res),
            SpeculativeBuildOutcome::Cancelled => {
                unreachable!("non-cancellable empty baseline build cannot return Cancelled")
            }
        }
    }

    /// Completes the payload building process, return the block value.
    /// Transactions are pulled from the mempool.
    pub fn build_payload(&self, payload: Block) -> Result<PayloadBuildResult, ChainError> {
        // Hold foreground guard strictly for the active blocking build.
        let _fg_guard = self.enter_foreground_activity();
        match self
            .build_payload_inner(payload, None, None, None, None, true)?
            .0
        {
            SpeculativeBuildOutcome::Built(res) => Ok(*res),
            SpeculativeBuildOutcome::Cancelled => {
                unreachable!("non-cancellable build_payload cannot return Cancelled")
            }
        }
    }

    /// Cooperatively cancellable speculative payload build.
    /// Checks cancellation before acquiring the foreground guard, before context creation,
    /// around mempool snapshot/queue assembly, between transactions, and before
    /// withdrawals/requests/finalization. Never mutates or evicts from the shared mempool
    /// during speculative construction (canonical-head pool maintenance handles eviction).
    pub(crate) fn build_payload_speculative_with_deadline(
        &self,
        payload: Block,
        cancel: &CancellationToken,
        deadline: Option<(&dyn PayloadClock, tokio::time::Instant)>,
    ) -> Result<SpeculativeBuildOutcome, ChainError> {
        if cancel.is_cancelled()
            || deadline.is_some_and(|(clock, limit)| clock.now_monotonic() >= limit)
        {
            return Ok(SpeculativeBuildOutcome::Cancelled);
        }
        let _fg_guard = self.enter_foreground_activity();
        let (outcome, _) =
            self.build_payload_inner(payload, None, Some(cancel), deadline, None, false)?;
        Ok(outcome)
    }

    /// Builds a payload from an explicit, ordered list of transactions instead of the
    /// mempool. Used by `testing_buildBlockV1`. Every transaction must execute
    /// successfully and is included in the given order; the first failing
    /// transaction aborts the build (matching geth's `BuildTestingPayload`).
    pub fn build_payload_with_transactions(
        &self,
        payload: Block,
        transactions: Vec<Transaction>,
    ) -> Result<PayloadBuildResult, ChainError> {
        match self
            .build_payload_inner(payload, Some(transactions), None, None, None, false)?
            .0
        {
            SpeculativeBuildOutcome::Built(res) => Ok(*res),
            SpeculativeBuildOutcome::Cancelled => {
                unreachable!("non-cancellable explicit build cannot return Cancelled")
            }
        }
    }

    /// Builds a payload for the t8n tool from an explicit, ordered list of
    /// transactions. Unlike `build_payload_with_transactions`, an invalid
    /// transaction does not abort the build: it is skipped and reported, and
    /// the remaining transactions are still applied (t8n semantics).
    ///
    /// `block_hash_cache` pre-seeds BLOCKHASH resolution with the ancestor
    /// hashes supplied by the t8n environment (`blockHashes`), which have no
    /// backing headers in the store.
    ///
    /// `state_test` selects state-test semantics, matching EELS: no system
    /// operations of any kind — no beacon-root or history calls, no requests
    /// extraction, no withdrawals — only the transactions themselves.
    pub fn build_payload_t8n(
        &self,
        payload: Block,
        transactions: Vec<Transaction>,
        block_hash_cache: BTreeMap<BlockNumber, BlockHash>,
        state_test: bool,
    ) -> Result<
        (
            PayloadBuildResult,
            Vec<T8nRejectedTransaction>,
            Option<String>,
        ),
        ChainError,
    > {
        self.storage.require_block_production()?;
        let mut context = PayloadBuildContext::new_with_block_hash_cache(
            payload,
            &self.storage,
            &self.options.r#type,
            block_hash_cache,
        )?;

        if !state_test && matches!(self.options.r#type, BlockchainType::L1) {
            self.apply_system_operations(&mut context)?;
        }
        context.explicit_build = true;

        let chain_config = context.chain_config();
        let block_fork = chain_config.fork(context.payload.header.timestamp);
        let mut rejected = Vec::new();
        let base_fee = context.base_fee_per_gas();
        for (index, tx) in transactions.into_iter().enumerate() {
            // Classic block gas allowance: a transaction whose gas limit
            // exceeds the remaining block gas is rejected. Amsterdam replaces
            // this with the 2D inclusion check inside `apply_tx_to_payload`.
            if !context.is_amsterdam && tx.gas_limit() > context.remaining_gas {
                rejected.push(T8nRejectedTransaction {
                    index,
                    hash: tx.hash(&NativeCrypto),
                    error: format!(
                        "Gas allowance exceeded: transaction gas limit {} is \
                         more than the block's remaining gas {}",
                        tx.gas_limit(),
                        context.remaining_gas
                    ),
                });
                continue;
            }
            // Fork gating and chain id are otherwise only enforced at
            // mempool admission, which explicit builds bypass.
            let pre_fork = match tx.tx_type() {
                TxType::EIP4844 if block_fork < Fork::Cancun => {
                    Some("Type 3 transactions are not supported before the Cancun fork")
                }
                TxType::EIP7702 if block_fork < Fork::Prague => {
                    Some("Type 4 transactions are not supported before the Prague fork")
                }
                _ => None,
            };
            if let Some(error) = pre_fork {
                rejected.push(T8nRejectedTransaction {
                    index,
                    hash: tx.hash(&NativeCrypto),
                    error: error.to_string(),
                });
                continue;
            }
            if let Some(tx_chain_id) = tx.chain_id()
                && tx_chain_id != chain_config.chain_id
            {
                rejected.push(T8nRejectedTransaction {
                    index,
                    hash: tx.hash(&NativeCrypto),
                    error: InvalidBlockError::InvalidTransactionChainId {
                        have: tx_chain_id,
                        want: chain_config.chain_id,
                    }
                    .to_string(),
                });
                continue;
            }
            let sender = match tx.sender(&NativeCrypto) {
                Ok(sender) => sender,
                Err(error) => {
                    rejected.push(T8nRejectedTransaction {
                        index,
                        hash: tx.hash(&NativeCrypto),
                        error: format!("Couldn't recover addresses with error: {error}"),
                    });
                    continue;
                }
            };
            let tip = tx.effective_gas_tip(base_fee).unwrap_or_default();
            let head = HeadTransaction {
                tx: MempoolTransaction::new(tx, sender),
                tip,
            };
            let hash = head.tx.hash(&NativeCrypto);
            if let Err(error) = self.apply_tx_to_payload(head, &mut context) {
                if context.vm_poisoned {
                    return Err(error);
                }
                rejected.push(T8nRejectedTransaction {
                    index,
                    hash,
                    error: error.to_string(),
                });
            }
        }

        // EIP-7928: Post-tx phase uses index n+1 for both withdrawals and requests.
        // Withdrawals precede the request system calls, as on block import; see the
        // ordering note in `LEVM::execute_block`.
        if !state_test {
            context.set_post_transaction_bal_index();
        }
        // A failing request-producing system contract — reverting, or absent
        // where the fork requires it (EIP-7002/7251/8282) — invalidates the
        // block. The t8n still emits a full result, with the empty requests
        // set matching EELS, and reports the failure as a block exception.
        let mut block_exception = None;
        if !state_test {
            self.apply_withdrawals(&mut context)?;
            if let Err(error) = self.extract_requests(&mut context) {
                block_exception = Some(error.to_string());
                context.requests = context
                    .chain_config()
                    .is_prague_activated(context.payload.header.timestamp)
                    .then_some(Vec::new());
            }
        }
        match self.finalize_payload(&mut context) {
            // An oversized block access list invalidates the block like a failing system
            // contract does, and the t8n still reports the block in full. State tests omit
            // block-level exceptions.
            Err(ChainError::InvalidBlock(
                error @ InvalidBlockError::BlockAccessListSizeExceeded { .. },
            )) => {
                if !state_test {
                    block_exception.get_or_insert(error.to_string());
                }
            }
            result => result?,
        }

        Ok((context.into(), rejected, block_exception))
    }

    /// Shared block-building pipeline. When `explicit_transactions` is `None` the
    /// payload is filled from the mempool; otherwise the provided transactions are
    /// applied verbatim. When `cancel` or `deadline` is `Some`, checks cooperative
    /// cancellation and the execution deadline at every phase boundary. When
    /// `soft_fill_deadline` is `Some`, reaching it exits the tx-fill loop cleanly
    /// (returning `hit_soft_fill_budget = true`) and still finalizes all already-included
    /// transactions. When `evict_from_mempool` is `false` (Engine API builds), invalid or
    /// expired transactions are skipped locally without mutating the shared mempool.
    #[allow(clippy::too_many_arguments)]
    fn build_payload_inner(
        &self,
        payload: Block,
        explicit_transactions: Option<Vec<Transaction>>,
        cancel: Option<&CancellationToken>,
        deadline: Option<(&dyn PayloadClock, tokio::time::Instant)>,
        soft_fill_deadline: Option<(&dyn PayloadClock, tokio::time::Instant)>,
        evict_from_mempool: bool,
    ) -> Result<(SpeculativeBuildOutcome, bool), ChainError> {
        self.storage.require_block_production()?;
        let should_stop = || {
            cancel.is_some_and(CancellationToken::is_cancelled)
                || deadline.is_some_and(|(clock, limit)| clock.now_monotonic() >= limit)
        };
        if should_stop() {
            return Ok((SpeculativeBuildOutcome::Cancelled, false));
        }

        let since = Instant::now();

        debug!("Building payload");
        let base_fee = payload.header.base_fee_per_gas.unwrap_or_default();
        let mut context = PayloadBuildContext::new(payload, &self.storage, &self.options.r#type)?;

        if should_stop() {
            return Ok((SpeculativeBuildOutcome::Cancelled, false));
        }

        if let BlockchainType::L1 = self.options.r#type {
            self.apply_system_operations(&mut context)?;
        }
        if should_stop() {
            return Ok((SpeculativeBuildOutcome::Cancelled, false));
        }

        context.explicit_build = explicit_transactions.is_some();
        let mut hit_soft_fill_budget = false;
        match explicit_transactions {
            None => match self.fill_transactions_inner(
                &mut context,
                cancel,
                deadline,
                soft_fill_deadline,
                evict_from_mempool,
            )? {
                FillTransactionsOutcome::Completed => {}
                FillTransactionsOutcome::SoftBudgetReached => hit_soft_fill_budget = true,
                FillTransactionsOutcome::Cancelled => {
                    return Ok((SpeculativeBuildOutcome::Cancelled, false));
                }
            },
            Some(transactions) => self.fill_explicit_transactions(&mut context, transactions)?,
        }

        if should_stop() {
            return Ok((SpeculativeBuildOutcome::Cancelled, false));
        }

        // EIP-7928: Post-tx phase uses index n+1 for both withdrawals and requests.
        // Withdrawals precede the request system calls, as on block import; see the
        // ordering note in `LEVM::execute_block`.
        context.set_post_transaction_bal_index();
        self.apply_withdrawals(&mut context)?;
        self.extract_requests(&mut context)?;
        if should_stop() {
            return Ok((SpeculativeBuildOutcome::Cancelled, false));
        }
        self.finalize_payload(&mut context)?;
        if should_stop() {
            return Ok((SpeculativeBuildOutcome::Cancelled, false));
        }

        let interval = Instant::now().duration_since(since).as_millis();

        tracing::debug!(
            "[METRIC] BUILDING PAYLOAD TOOK: {interval} ms, base fee {}",
            base_fee
        );
        metrics!(METRICS_BLOCKS.set_block_building_ms(interval as i64));
        metrics!(METRICS_BLOCKS.set_block_building_base_fee(base_fee as i64));
        let gas_used = context.gas_used();
        if gas_used > 0 {
            let as_gigas = (gas_used as f64).div(10_f64.powf(9_f64));

            if interval != 0 {
                let throughput = (as_gigas) / (interval as f64) * 1000_f64;
                metrics!(METRICS_BLOCKS.set_latest_gigagas_block_building(throughput));

                tracing::debug!(
                    "[METRIC] BLOCK BUILDING THROUGHPUT: {throughput} Gigagas/s TIME SPENT: {interval} msecs"
                );
            }
        }

        Ok((
            SpeculativeBuildOutcome::Built(Box::new(context.into())),
            hit_soft_fill_budget,
        ))
    }

    pub fn apply_withdrawals(&self, context: &mut PayloadBuildContext) -> Result<(), EvmError> {
        let binding = Vec::new();
        let withdrawals = context
            .payload
            .body
            .withdrawals
            .as_ref()
            .unwrap_or(&binding);
        context.vm.process_withdrawals(withdrawals)
    }

    // This function applies system level operations:
    // - Call beacon root contract, and obtain the new state root
    // - Call block hash process contract, and store parent block hash
    pub fn apply_system_operations(
        &self,
        context: &mut PayloadBuildContext,
    ) -> Result<(), EvmError> {
        context.vm.apply_system_calls(&context.payload.header)
    }

    /// Fetches suitable transactions from the mempool
    /// Returns two transaction queues, one for plain and one for blob txs
    pub fn fetch_mempool_transactions(
        &self,
        context: &mut PayloadBuildContext,
    ) -> Result<(TransactionQueue, TransactionQueue), ChainError> {
        let tx_filter = PendingTxFilter {
            /*TODO(https://github.com/lambdaclass/ethrex/issues/680): add tip filter */
            base_fee: context.base_fee_per_gas(),
            blob_fee: context.base_fee_per_blob_gas,
            ..Default::default()
        };
        let plain_tx_filter = PendingTxFilter {
            only_plain_txs: true,
            ..tx_filter
        };
        let blob_tx_filter = PendingTxFilter {
            only_blob_txs: true,
            ..tx_filter
        };
        // The filter does not check a blob base fee it is not given.
        let blob_txs = if context.base_fee_per_blob_gas.is_some() {
            self.mempool.filter_transactions(&blob_tx_filter)?
        } else {
            Default::default()
        };
        Ok((
            // Plain txs
            TransactionQueue::new(
                self.mempool.filter_transactions(&plain_tx_filter)?,
                context.base_fee_per_gas(),
            )?,
            // Blob txs
            TransactionQueue::new(blob_txs, context.base_fee_per_gas())?,
        ))
    }

    /// EIP-7872: Computes effective max blobs per block.
    /// Returns min(protocol_max, user_configured_max).
    fn effective_max_blobs(&self, context: &PayloadBuildContext) -> usize {
        let protocol_max = context
            .chain_config()
            .get_fork_blob_schedule(context.payload.header.timestamp)
            .map(|schedule| schedule.max)
            .unwrap_or_default();
        match self.options.max_blobs_per_block {
            Some(user_max) => protocol_max.min(user_max) as usize,
            None => protocol_max as usize,
        }
    }

    /// Fills the payload with transactions taken from the mempool
    /// Returns the block value
    pub fn fill_transactions(&self, context: &mut PayloadBuildContext) -> Result<(), ChainError> {
        self.storage.require_block_production()?;
        let _ = self.fill_transactions_inner(context, None, None, None, true)?;
        Ok(())
    }

    /// Fills `context` from the mempool, returning [`FillTransactionsOutcome::Cancelled`]
    /// if `cancel` or `deadline` fired cooperatively, or
    /// [`FillTransactionsOutcome::SoftBudgetReached`] if `soft_fill_deadline` elapsed
    /// while eligible transactions still remain. When `evict_from_mempool` is `false`
    /// (Engine API builds), invalid or expired transactions are skipped locally without
    /// mutating the shared mempool.
    fn fill_transactions_inner(
        &self,
        context: &mut PayloadBuildContext,
        cancel: Option<&CancellationToken>,
        deadline: Option<(&dyn PayloadClock, tokio::time::Instant)>,
        soft_fill_deadline: Option<(&dyn PayloadClock, tokio::time::Instant)>,
        evict_from_mempool: bool,
    ) -> Result<FillTransactionsOutcome, ChainError> {
        if context.vm_poisoned {
            return Err(EvmError::Custom(
                "cannot fill transactions: payload VM state is poisoned after failed rollback"
                    .to_string(),
            )
            .into());
        }
        let should_stop = || {
            cancel.is_some_and(CancellationToken::is_cancelled)
                || deadline.is_some_and(|(clock, limit)| clock.now_monotonic() >= limit)
        };
        if should_stop() {
            return Ok(FillTransactionsOutcome::Cancelled);
        }
        if soft_fill_deadline.is_some_and(|(clock, limit)| clock.now_monotonic() >= limit) {
            return Ok(FillTransactionsOutcome::SoftBudgetReached);
        }

        let chain_config = context.chain_config();
        let max_blob_number_per_block = self.effective_max_blobs(context);

        debug!("Fetching transactions from mempool");
        // Fetch mempool transactions
        let (mut plain_txs, mut blob_txs) = self.fetch_mempool_transactions(context)?;
        if should_stop() {
            return Ok(FillTransactionsOutcome::Cancelled);
        }
        // Execute and add transactions to payload (if suitable)
        // The least gas any transaction can take at this fork: 21,000 before Amsterdam, and the
        // 12,000 an EIP-2780 self-transfer takes from it. Ending the block at 21,000 left out a
        // pending self-transfer that fits in the last 12,000 to 20,999 gas.
        let lowest_transaction_gas = if context.is_amsterdam {
            TX_BASE_COST_AMSTERDAM
        } else {
            TX_GAS_COST
        };
        loop {
            if should_stop() {
                return Ok(FillTransactionsOutcome::Cancelled);
            }
            // Check if we have enough gas to run more transactions
            if context.remaining_gas < lowest_transaction_gas {
                debug!("No more gas to run transactions");
                break;
            };
            if !blob_txs.is_empty()
                && context.blobs_bundle.commitments.len() >= max_blob_number_per_block
            {
                debug!("No more blob gas to run blob transactions");
                blob_txs.clear();
            }
            if plain_txs.is_empty() && blob_txs.is_empty() {
                break;
            }
            if soft_fill_deadline.is_some_and(|(clock, limit)| clock.now_monotonic() >= limit) {
                return Ok(FillTransactionsOutcome::SoftBudgetReached);
            }
            // Fetch the next transactions
            let (head_tx, is_blob) = match (plain_txs.peek(), blob_txs.peek()) {
                (None, None) => break,
                (None, Some(tx)) => (tx, true),
                (Some(tx), None) => (tx, false),
                (Some(a), Some(b)) if b < a => (b, true),
                (Some(tx), _) => (tx, false),
            };

            let txs = if is_blob {
                &mut blob_txs
            } else {
                &mut plain_txs
            };

            // Check if we have enough gas to run the transaction.
            // EIP-7825/EIP-8037: for Amsterdam, cap at TX_MAX_GAS_LIMIT since
            // remaining_gas tracks regular gas only.
            let tx_gas_reservation = if context.is_amsterdam {
                head_tx.tx.gas_limit().min(TX_MAX_GAS_LIMIT_AMSTERDAM)
            } else {
                head_tx.tx.gas_limit()
            };
            if context.remaining_gas < tx_gas_reservation {
                debug!(
                    "Skipping transaction: {}, no gas left",
                    head_tx.tx.hash(&NativeCrypto)
                );
                // We don't have enough gas left for the transaction, so we skip all txs from this account
                txs.pop();
                continue;
            }

            // EIP-7934: Check that adding this transaction will not exceed the Osaka RLP
            // block size limit once finalized (accounting for typed-tx RLP wrapping via
            // `Transaction::length()`, tx-list & outer block RLP length prefixes, and
            // finalized header fields). Do NOT commit the size until the tx is actually
            // accepted into `context.payload.body.transactions`, so rejected txs never
            // leak into `context.payload_size`.
            if chain_config.fork(context.payload.header.timestamp) >= Fork::Osaka
                && context.projected_rlp_block_size(head_tx.tx.transaction().length())
                    > MAX_RLP_BLOCK_SIZE
            {
                debug!(
                    "Skipping transaction: {}, exceeds max Osaka RLP block size",
                    head_tx.tx.hash(&NativeCrypto)
                );
                txs.pop();
                continue;
            }

            // TODO: maybe fetch hash too when filtering mempool so we don't have to compute it here (we can do this in the same refactor as adding timestamp)
            let tx_hash = head_tx.tx.hash(&NativeCrypto);

            // Check whether the tx is replay-protected
            if head_tx.tx.protected() && !chain_config.is_eip155_activated(context.block_number()) {
                if should_stop() {
                    return Ok(FillTransactionsOutcome::Cancelled);
                }
                // Ignore replay protected tx & all txs from the sender
                // Pull transaction from the mempool
                debug!("Ignoring replay-protected transaction: {}", tx_hash);
                txs.pop();
                if evict_from_mempool {
                    self.remove_transaction_from_pool(&tx_hash)?;
                }
                continue;
            }

            // EIP-8141 fork gating: drop frame transactions that reached the payload
            // builder before Hegota has activated. These must never be included in a
            // block until the fork is live.
            if head_tx.tx_type() == TxType::Frame
                && !chain_config.is_hegota_activated(context.payload.header.timestamp)
            {
                if should_stop() {
                    return Ok(FillTransactionsOutcome::Cancelled);
                }
                debug!("Skipping frame transaction before Hegota fork: {}", tx_hash);
                txs.pop();
                if evict_from_mempool {
                    self.remove_transaction_from_pool(&tx_hash)?;
                }
                continue;
            }

            // EIP-8141 expiry: drop frame txs whose
            // expiry deadline is behind the block being built. Deterministic
            // for this payload timestamp, so remove from the pool as well.
            if let Transaction::FrameTransaction(frame_tx) = &*head_tx.tx
                && frame_tx
                    .expiry_deadline()
                    .is_some_and(|deadline| deadline < context.payload.header.timestamp)
            {
                if should_stop() {
                    return Ok(FillTransactionsOutcome::Cancelled);
                }
                debug!("Skipping expired frame transaction: {}", tx_hash);
                txs.pop();
                if evict_from_mempool {
                    self.remove_transaction_from_pool(&tx_hash)?;
                }
                continue;
            }

            let is_frame = head_tx.tx_type() == TxType::Frame;

            match self.apply_tx_to_payload_inner(head_tx, context, evict_from_mempool) {
                Ok(()) => txs.shift()?,
                // A failure of this node (a database read) says nothing about the tx, and
                // it can leave the shared state half applied: a regular tx's sender debit
                // and nonce increment are not rolled back when execution fails after
                // preparation. The payload cannot be trusted, so the build stops; the tx
                // stays pooled.
                Err(e) if is_local_failure(&e) => {
                    warn!("Aborting the payload build on a local failure: {e}");
                    return Err(e);
                }
                Err(e) => {
                    // If a post-execution rollback failed, the VM state has uncommitted
                    // mutations from an unincluded transaction. Abort the candidate build
                    // immediately rather than continuing selection on a corrupted VM.
                    if context.vm_poisoned {
                        return Err(e);
                    }
                    // Route cooperative cancellation / deadline expiry around the
                    // transaction-invalid/eviction path.
                    if should_stop() {
                        return Ok(FillTransactionsOutcome::Cancelled);
                    }
                    let evict = if is_frame {
                        !is_nonce_mismatch(&e)
                    } else {
                        is_deterministic_invalid(&e)
                    };
                    if evict && evict_from_mempool {
                        debug!("Evicting transaction {tx_hash} from the pool: {e}");
                        self.remove_transaction_from_pool(&tx_hash)?;
                    }
                    txs.pop()
                }
            }
        }
        Ok(FillTransactionsOutcome::Completed)
    }

    /// Applies an explicit, ordered list of transactions to the payload, bypassing
    /// the mempool. Used by `testing_buildBlockV1`. Every transaction must execute
    /// successfully; the first failure aborts the build.
    ///
    /// Blob (type-3) transactions carry no sidecar in the canonical encoding accepted
    /// here, so the resulting blobs bundle is empty; blob gas is still accounted from
    /// the tx's versioned hashes (see `apply_blob_transaction`).
    fn fill_explicit_transactions(
        &self,
        context: &mut PayloadBuildContext,
        transactions: Vec<Transaction>,
    ) -> Result<(), ChainError> {
        if context.vm_poisoned {
            return Err(EvmError::Custom(
                "cannot fill explicit transactions: payload VM state is poisoned after failed rollback"
                    .to_string(),
            )
            .into());
        }
        let base_fee = context.base_fee_per_gas();
        for tx in transactions {
            // L1 blocks must not contain L2-only transaction types (`FeeToken`
            // 0x7d, `Privileged` 0x7e). Block import rejects them too
            // (`validate_l1_transaction_types`); reject here so an explicit-tx
            // build never produces a payload no other L1 client would accept.
            if let BlockchainType::L1 = self.options.r#type
                && tx.tx_type().is_l2_only()
            {
                return Err(ChainError::Custom(format!(
                    "transaction type {:#x} is not valid on L1",
                    tx.tx_type() as u8
                )));
            }
            let sender = tx.sender(&NativeCrypto).map_err(|err| {
                ChainError::Custom(format!("invalid transaction signature: {err}"))
            })?;
            let tip = tx.effective_gas_tip(base_fee).unwrap_or_default();
            let head = HeadTransaction {
                tx: MempoolTransaction::new(tx, sender),
                tip,
            };
            self.apply_tx_to_payload(head, context)?;
        }
        Ok(())
    }

    /// Apply a single transaction to the in-progress payload.
    ///
    /// Runs the full per-tx pipeline: EIP-8037 2D inclusion check, EIP-7928
    /// BAL index/checkpoint setup, sender/recipient recording, dispatch to
    /// blob/plain execution, and on failure rolls the BAL recorder back so
    /// rejected txs leave no trace. On success the tx is appended to the
    /// payload body and the receipt to `context.receipts`.
    ///
    /// Caller is responsible for mempool bookkeeping (advancing or dropping
    /// the sender's queue) — this function only mutates the payload context.
    pub fn apply_tx_to_payload(
        &self,
        head: HeadTransaction,
        context: &mut PayloadBuildContext,
    ) -> Result<(), ChainError> {
        self.apply_tx_to_payload_inner(head, context, true)
    }

    /// Applies a transaction without blobs as [`Self::apply_tx_to_payload`] does, and takes it
    /// back if `keep` refuses the payload it leaves. Returns whether the payload has it.
    ///
    /// The context's VM has to keep transaction backups: see
    /// `GeneralizedDatabase::keep_tx_backup`.
    pub fn apply_tx_to_payload_if(
        &self,
        head: HeadTransaction,
        context: &mut PayloadBuildContext,
        keep: impl FnOnce(&PayloadBuildContext) -> bool,
    ) -> Result<bool, ChainError> {
        // The index has to be set before the checkpoint, and applying the transaction then
        // leaves it as it is.
        let tx_index =
            u32::try_from(context.payload.body.transactions.len() + 1).unwrap_or(u32::MAX);
        context.vm.set_bal_index(tx_index);
        let recorder = context.vm.db.bal_recorder.as_ref();
        let bal_checkpoint = recorder.map(|recorder| recorder.tx_checkpoint());
        let remaining_gas = context.remaining_gas;
        let cumulative_gas_spent = context.cumulative_gas_spent;
        let block_regular_gas_used = context.block_regular_gas_used;
        let block_state_gas_used = context.block_state_gas_used;
        let block_value = context.block_value;
        let txs_rlp_payload_len = context.txs_rlp_payload_len;
        let payload_size = context.payload_size;

        self.apply_tx_to_payload(head, context)?;
        if keep(context) {
            return Ok(true);
        }

        if let Err(error) = context.vm.undo_last_tx() {
            context.vm_poisoned = true;
            return Err(error.into());
        }
        if let (Some(recorder), Some(checkpoint)) =
            (context.vm.db.bal_recorder_mut(), bal_checkpoint)
        {
            recorder.tx_restore(checkpoint);
        }
        context.payload.body.transactions.pop();
        context.receipts.pop();
        context.remaining_gas = remaining_gas;
        context.cumulative_gas_spent = cumulative_gas_spent;
        context.block_regular_gas_used = block_regular_gas_used;
        context.block_state_gas_used = block_state_gas_used;
        context.block_value = block_value;
        context.txs_rlp_payload_len = txs_rlp_payload_len;
        context.payload_size = payload_size;
        Ok(false)
    }

    fn apply_tx_to_payload_inner(
        &self,
        head: HeadTransaction,
        context: &mut PayloadBuildContext,
        evict_from_mempool: bool,
    ) -> Result<(), ChainError> {
        self.storage.require_block_production()?;
        if context.vm_poisoned {
            return Err(EvmError::Custom(
                "cannot apply transaction: payload VM state is poisoned after failed rollback"
                    .to_string(),
            )
            .into());
        }
        let tx_hash = head.tx.hash(&NativeCrypto);

        // EIP-8037 (Amsterdam+, PR #2703): per-tx 2D inclusion check against
        // running block totals. Run BEFORE we touch the BAL recorder so a
        // rejected tx doesn't even produce a sender/recipient touch.
        if context.is_amsterdam
            && let Err(e) = check_2d_gas_allowance(
                &head.tx,
                context.block_regular_gas_used,
                context.block_state_gas_used,
                context.payload.header.gas_limit,
            )
        {
            debug!("Skipping tx {tx_hash:x}: fails 2D inclusion check: {e}");
            return Err(e.into());
        }

        // Set BAL index for this transaction (1-indexed per EIP-7928).
        // Must happen BEFORE tx_checkpoint: set_bal_index flushes net-zero
        // filters for the previous (committed) tx, which may insert reads.
        let tx_index =
            u32::try_from(context.payload.body.transactions.len() + 1).unwrap_or(u32::MAX);
        context.vm.set_bal_index(tx_index);

        // EIP-7928: lightweight tx-level checkpoint before trying the tx.
        // If the tx is rejected, restore so only included txs affect the BAL.
        // Taken after set_bal_index (which flushes previous tx) but before
        // this tx's touches, so rejected txs leave no trace.
        let bal_checkpoint = context
            .vm
            .db
            .bal_recorder
            .as_ref()
            .map(|r| r.tx_checkpoint());

        // Record the tx sender for BAL. The recipient is NOT recorded here:
        // it is recorded when the prepare region loads it (default_hook), per
        // the EIP-7928 v7.1.0 update — an EIP-7702 auth halt before the
        // recipient load must exclude it. Mirrors `execute_block`.
        if let Some(recorder) = context.vm.db.bal_recorder_mut() {
            recorder.record_touched_address(head.tx.sender());
        }

        let receipt = match self.apply_transaction(&head, context, evict_from_mempool) {
            Ok(receipt) => {
                metrics!(METRICS_TX.inc_tx_with_type(MetricsTxType(head.tx_type())));
                receipt
            }
            Err(e) => {
                debug!("Failed to execute transaction: {tx_hash:x}, {e}");
                metrics!(METRICS_TX.inc_tx_errors(e.to_metric()));
                if let (Some(recorder), Some(checkpoint)) =
                    (context.vm.db.bal_recorder_mut(), bal_checkpoint)
                {
                    recorder.tx_restore(checkpoint);
                }
                return Err(e);
            }
        };

        let tx_rlp_len = head.tx.transaction().length();
        debug!("Adding transaction: {} to payload", tx_hash);
        context.payload.body.transactions.push(head.into());
        context.txs_rlp_payload_len = context.txs_rlp_payload_len.saturating_add(tx_rlp_len);
        context.payload_size = context.projected_rlp_block_size(0);
        context.receipts.push(receipt);
        Ok(())
    }

    /// Executes the transaction, updates gas-related context values & return the receipt
    /// The payload build context should have enough remaining gas to cover the transaction's gas_limit
    fn apply_transaction(
        &self,
        head: &HeadTransaction,
        context: &mut PayloadBuildContext,
        evict_from_mempool: bool,
    ) -> Result<Receipt, ChainError> {
        match **head {
            Transaction::EIP4844Transaction(_) => {
                self.apply_blob_transaction(head, context, evict_from_mempool)
            }
            _ => apply_plain_transaction(head, context),
        }
    }

    /// Runs a blob transaction, updates the gas count & blob data and returns the receipt
    fn apply_blob_transaction(
        &self,
        head: &HeadTransaction,
        context: &mut PayloadBuildContext,
        evict_from_mempool: bool,
    ) -> Result<Receipt, ChainError> {
        // Fetch blobs bundle
        let tx_hash = head.tx.hash(&NativeCrypto);
        let max_blob_number_per_block = self.effective_max_blobs(context);
        let is_osaka = context
            .chain_config()
            .fork(context.payload.header.timestamp)
            >= Fork::Osaka;
        // Count already-included blobs via the accumulated header blob gas:
        // in mempool builds this equals the blobs-bundle length, but explicit
        // builds (`testing_buildBlockV1`, t8n) carry no sidecars, where the
        // bundle length would stay zero and never enforce the block cap.
        // Check the cheap block blob-count cap BEFORE running expensive KZG
        // cell recovery, verification, or v1->v0 proof conversion.
        let included_blobs =
            context.payload.header.blob_gas_used.unwrap_or_default() / u64::from(GAS_PER_BLOB);
        let tx_blob_count = (**head).blob_versioned_hashes().len();
        if included_blobs as usize + tx_blob_count > max_blob_number_per_block {
            return Err(ChainError::InvalidBlock(
                InvalidBlockError::ExceededMaxBlobGasPerBlock,
            ));
        }

        // The blob count drives blob-gas accounting. For explicit builds
        // (`testing_buildBlockV1`, t8n), bypass the mempool completely so local
        // mempool contents (full, elided, or incompatible sidecars) can never affect
        // deterministic explicit execution; derive blob gas solely from the tx's
        // versioned hashes and leave the blobs bundle empty.
        let (blob_count, bundle) = if context.explicit_build {
            (tx_blob_count, None)
        } else {
            match self.mempool.get_blobs_bundle(tx_hash)? {
                Some(stored_bundle) => {
                    // Reject pre-Osaka v0 sidecars post-Osaka structurally before any
                    // expensive KZG work.
                    if is_osaka && stored_bundle.version == 0 {
                        if evict_from_mempool {
                            self.remove_transaction_from_pool(&tx_hash)?;
                        }
                        return Err(EvmError::Custom(format!(
                            "dropping blob tx {tx_hash}: pre-Osaka (v0) blob sidecar is invalid post-Osaka"
                        ))
                        .into());
                    }
                    let sidecar_blob_count = if stored_bundle.blobs.is_empty() {
                        stored_bundle.commitments.len()
                    } else {
                        stored_bundle.blobs.len()
                    };
                    if sidecar_blob_count != tx_blob_count {
                        return Err(EvmError::Custom(format!(
                            "skipping blob tx {tx_hash}: sidecar blob count {sidecar_blob_count} != tx versioned hash count {tx_blob_count}"
                        ))
                        .into());
                    }
                    // Resolve the bundle: if blobs are elided (eth/72 path), reconstruct
                    // them from the held cells. If reconstruction is impossible (< 64
                    // columns held), drop the tx non-fatally so the builder continues
                    // with other transactions.
                    let blobs_bundle = if stored_bundle.blobs.is_empty() {
                        match self.mempool.reconstruct_blobs_bundle(tx_hash)? {
                            Some(full) => {
                                // Only cache reconstructed bundles back into the shared mempool on
                                // non-speculative builds, and only if the tx and matching elided
                                // sidecar are still present (never resurrecting an evicted entry).
                                if evict_from_mempool {
                                    let _ = self.mempool.cache_reconstructed_bundle_if_present(
                                        tx_hash,
                                        full.clone(),
                                    )?;
                                }
                                full
                            }
                            None => {
                                // Not enough cells to reconstruct; skip this tx non-fatally.
                                return Err(EvmError::Custom(format!(
                                    "insufficient cells to reconstruct blobs for tx {tx_hash}"
                                ))
                                .into());
                            }
                        }
                    } else {
                        stored_bundle
                    };
                    (blobs_bundle.blobs.len(), Some(blobs_bundle))
                }
                None => {
                    // No blob tx should enter the mempool without its blobs bundle so this is an internal error
                    return Err(StoreError::Custom(format!(
                        "No blobs bundle found for blob tx {tx_hash}"
                    ))
                    .into());
                }
            }
        };
        if blob_count != tx_blob_count
            || included_blobs as usize + blob_count > max_blob_number_per_block
        {
            return Err(ChainError::InvalidBlock(
                InvalidBlockError::ExceededMaxBlobGasPerBlock,
            ));
        }
        // A blob sidecar is validated against the fork only at mempool insertion; the fork being
        // built can differ (e.g. Osaka activated since). Post-Osaka v0 sidecars were already
        // dropped above; pre-Osaka (Cancun/Prague) v1 sidecars must be converted to v0 blob proofs.
        let bundle = match bundle {
            Some(blobs_bundle) if is_osaka => Some(blobs_bundle),
            Some(blobs_bundle) => {
                // Pre-Osaka (Cancun/Prague): `getPayloadV3/V4` must emit `BlobsBundleV1`
                // (version 0: 1 KZG blob proof per commitment), never EIP-7594 cell proofs.
                // Mempool admission accepts v1 sidecars pre-Osaka for peer compatibility,
                // so convert v1 → v0 via KZG here (or fail closed if conversion is unavailable
                // or fails — without evicting from the mempool, since v1 sidecars are valid
                // for P2P and post-Osaka).
                let v0_bundle = if blobs_bundle.version != 0 {
                    blobs_bundle.to_v0().map_err(|e| {
                        EvmError::Custom(format!(
                            "skipping blob tx {tx_hash}: cannot convert v{} sidecar to v0 pre-Osaka: {e}",
                            blobs_bundle.version
                        ))
                    })?
                } else {
                    blobs_bundle
                };
                Some(v0_bundle)
            }
            None => None,
        };
        if let Some(blobs_bundle) = &bundle {
            context
                .blobs_bundle
                .validate_append(blobs_bundle)
                .map_err(|e| {
                    EvmError::Custom(format!(
                        "skipping blob tx {tx_hash}: incompatible blobs bundle: {e}"
                    ))
                })?;
        }
        // Apply transaction
        let receipt = apply_plain_transaction(head, context)?;
        // Update context with blob data
        let prev_blob_gas = context.payload.header.blob_gas_used.unwrap_or_default();
        context.payload.header.blob_gas_used =
            Some(prev_blob_gas + (blob_count * GAS_PER_BLOB as usize) as u64);
        if let Some(blobs_bundle) = bundle {
            context.blobs_bundle.try_append(blobs_bundle).map_err(|e| {
                context.vm_poisoned = true;
                EvmError::Custom(format!(
                    "fatal blobs bundle append failure after tx execution for {tx_hash}: {e}"
                ))
            })?;
        }
        Ok(receipt)
    }

    pub fn extract_requests(&self, context: &mut PayloadBuildContext) -> Result<(), EvmError> {
        if !context
            .chain_config()
            .is_prague_activated(context.payload.header.timestamp)
        {
            return Ok(());
        };

        let requests = context
            .vm
            .extract_requests(&context.receipts, &context.payload.header)?;

        context.requests = Some(requests.iter().map(|r| r.encode()).collect());

        Ok(())
    }

    pub fn finalize_payload(&self, context: &mut PayloadBuildContext) -> Result<(), ChainError> {
        self.storage.require_block_production()?;
        if context.vm_poisoned {
            return Err(EvmError::Custom(
                "cannot finalize payload: VM state is poisoned after failed tx rollback"
                    .to_string(),
            )
            .into());
        }
        // Take BAL from VM before getting state transitions (which clears state)
        let block_access_list = context.vm.take_bal();

        let account_updates = context.vm.get_state_transitions()?;

        let state_root = self
            .storage
            .preview_account_updates_state_root(context.parent_hash(), &account_updates)?
            .ok_or(ChainError::ParentStateNotFound)?;

        context.payload.header.state_root = state_root;
        context.payload.header.transactions_root =
            compute_transactions_root(&context.payload.body.transactions, &NativeCrypto);
        context.payload.header.receipts_root =
            compute_receipts_root(&context.receipts, &NativeCrypto);
        context.payload.header.requests_hash = context
            .requests
            .as_ref()
            .map(|requests| compute_requests_hash(requests));
        let gas_used = context.gas_used();
        if context.is_amsterdam {
            debug!(
                "EIP-8037 block finalize: gas_used={gas_used} regular={} state={} txs={}",
                context.block_regular_gas_used,
                context.block_state_gas_used,
                context.payload.body.transactions.len(),
            );
        }
        context.payload.header.gas_used = gas_used;
        context.account_updates = account_updates;

        // Set BAL hash in block header (EIP-7928)
        context.payload.header.block_access_list_hash = block_access_list
            .as_ref()
            .map(|bal| bal.compute_hash(&NativeCrypto));
        context.block_access_list = block_access_list;

        // EIP-8079 (LStar+): compute and set burned_fees in block header.
        // Uses the same helper and identical inputs as the verification path
        // (backends/mod.rs compute_burned_fees) so production == verification.
        if context
            .chain_config()
            .is_lstar_activated(context.payload.header.timestamp)
        {
            let base_fee_per_gas = context.payload.header.base_fee_per_gas.unwrap_or(0);
            // Post-refund Σ gas_spent: last receipt's cumulative_gas_used (per EIP-8079).
            // Do NOT use header.gas_used — that is pre-refund for Amsterdam+ per EIP-7778.
            let gas_spent = context
                .receipts
                .last()
                .map(|r| r.cumulative_gas_used)
                .unwrap_or(0);
            let blob_base_fee = context
                .base_fee_per_blob_gas
                .and_then(|fee| u64::try_from(fee).ok())
                .unwrap_or(u64::MAX);
            let blob_gas_used = context.payload.header.blob_gas_used.unwrap_or(0);
            // RLP trailing-optional contiguity: slot_number and burned_fees are adjacent
            // positional optionals decoded greedily.  A block with slot_number=None but
            // burned_fees=Some would be mis-decoded (silent corruption).  At LStar both
            // must be Some.
            debug_assert!(
                context.payload.header.slot_number.is_some(),
                "LStar block sets burned_fees=Some so slot_number must be Some (RLP trailing-optional contiguity)"
            );
            context.payload.header.burned_fees = Some(compute_burned_fees(
                base_fee_per_gas,
                gas_spent,
                blob_base_fee,
                blob_gas_used,
            ));
        }

        let mut logs = vec![];
        for receipt in context.receipts.iter().cloned() {
            for log in receipt.logs {
                logs.push(log);
            }
        }

        context.payload.header.logs_bloom = bloom_from_logs(&logs, &NativeCrypto);
        // The header is final from here on: drop a hash cached while it was a draft.
        context.payload.header.hash.take();
        let finalized_rlp_size = context.payload.length();
        context.payload_size = finalized_rlp_size as u64;
        if context
            .chain_config()
            .fork(context.payload.header.timestamp)
            >= Fork::Osaka
            && finalized_rlp_size > MAX_RLP_BLOCK_SIZE as usize
        {
            return Err(ChainError::InvalidBlock(
                InvalidBlockError::MaximumRlpSizeExceeded(
                    MAX_RLP_BLOCK_SIZE,
                    finalized_rlp_size as u64,
                ),
            ));
        }

        // EIP-7928 allows one access list item per 2000 gas of the gas limit. An executed
        // transaction cannot be taken back on L1, so a list past that fails the build, and the
        // payload keeps its previous candidate, at first the block without transactions.
        if let Some(bal) = &context.block_access_list {
            validate_block_access_list_size(&context.payload.header, &context.chain_config(), bal)?;
        }
        Ok(())
    }
}

/// Returns `true` when `candidate` should replace `existing` during speculative
/// payload updates: always replaces an empty baseline, and otherwise enforces
/// monotone `block_value` (`candidate.block_value >= existing.block_value`).
fn should_replace_candidate(existing: &PayloadBuildResult, candidate: &PayloadBuildResult) -> bool {
    existing.payload.body.transactions.is_empty() || candidate.block_value >= existing.block_value
}

/// Whether a tx's execution failed because of this node (its database, its machinery)
/// rather than anything about the tx. Such a failure can leave the shared state half
/// applied, so it aborts the build and keeps the tx pooled. A `StoreError` is not one:
/// those come from reads before execution (a blob sidecar a replacement removed, say),
/// which leave nothing behind, so the tx is skipped as before.
fn is_local_failure(e: &ChainError) -> bool {
    matches!(e, ChainError::EvmError(error) if error.is_local_failure())
}

/// Returns true if `e` represents a transaction nonce mismatch.
///
/// The VM surfaces this as `TxValidationError::NonceMismatch` which gets
/// stringified through `EvmError::Transaction(String)` →
/// `ChainError::InvalidBlock(InvalidBlockError::InvalidTransaction(String))`.
/// There is no typed variant to match at the `ChainError` level, so we detect
/// it by the stable Display substring. Used to keep gapped-nonce frame txs
/// pooled instead of evicting them: a nonce gap is transient because the
/// `TransactionQueue` feeds the lowest pooled nonce without comparing to the
/// account nonce, so the tx becomes valid once earlier nonces are included.
fn is_nonce_mismatch(e: &ChainError) -> bool {
    e.to_string().contains("Nonce mismatch")
}

/// Whether a tx failed with an error that recurs at the same nonce for as long as
/// the active fork's rules hold — i.e. it is intrinsically invalid, not merely
/// mis-ordered.
///
/// "For as long as the fork's rules hold" is the honest bound, not "forever": a
/// fork can relax the very limit that failed. Amsterdam raises the initcode cap
/// (`AMSTERDAM_INIT_CODE_MAX_SIZE` vs `INIT_CODE_MAX_SIZE`), lowers the intrinsic
/// base cost, and removes the per-tx gas cap. A tx evicted just before such a fork
/// would have become includable just after. The window is one fork boundary and the
/// sender can resubmit, which is a better trade than starving that sender's queue on
/// every build until then. Covers the levm intrinsic-gas checks (gas limit
/// below the minimum intrinsic cost or below the EIP-7623 calldata floor) and
/// the EIP-3860/7954 initcode size cap. There is no typed variant at the
/// `ChainError` level, so it is detected by the stable Display substrings; the
/// `deterministic_invalid_detected_from_chain_error` test pins them through the
/// real conversion path so a reworded error breaks the test, not eviction.
///
/// Such a tx must be evicted rather than kept pooled: otherwise it re-occupies
/// its sender's queue head on every payload build and starves that sender's
/// other transactions (a payload-inclusion stall).
///
/// The matched set is deliberately narrow, and smaller than the abstract class of
/// "invalid given the tx bytes and sender" — most of that class cannot reach here,
/// because mempool admission (`Blockchain::validate_transaction`) already rejects
/// it. A tx whose priority fee exceeds its max fee per gas is refused there
/// (`TxTipAboveFeeCapError`), as is `nonce == u64::MAX` (`NonceTooLow`, in both the
/// existing-account and fresh-sender branches), the initcode cap, and — only while
/// Osaka is active and Amsterdam is not — the per-tx gas cap. Blob-tx structural
/// faults are caught by `BlobsBundle::validate`. So a variant being absent below
/// usually means it never makes it into the pool, not that it was overlooked.
///
/// `SenderNotEOA` is excluded on purpose for a different reason: an EIP-7702
/// delegation can be revoked, so that failure is transient, not permanent.
///
/// Note for anyone extending this: the substrings are load-bearing. They are
/// matched against `Display` output because the typed variant does not survive the
/// trip to `ChainError` — `impl From<VMError> for EvmError` collapses it into
/// `EvmError::Transaction(String)`. Reworded LEVM errors must therefore break the
/// pinning test rather than silently disable eviction, which is what that test is
/// for. Before adding an arm, check that EVERY site raising that variant is
/// deterministic: string matching cannot separate two producers of one variant, so
/// a variant raised from both a permanent and a transient condition is
/// unclassifiable here. Note that "every site" means both hooks — several of these
/// variants are raised from `l2_hook` as well as `default_hook`, and the count is
/// what matters, not the file. `TxValidationError::L1GasReservationTooLow` exists
/// for exactly that reason: the L2 hook's transient `l1_gas` shortfall would
/// otherwise be indistinguishable from `IntrinsicGasTooLow`.
pub fn is_deterministic_invalid(e: &ChainError) -> bool {
    let msg = e.to_string();
    // Every producer of `IntrinsicGasTooLow` is deterministic given the tx's bytes
    // and the active fork: `validate_min_gas_limit`'s `gas_limit < intrinsic` check,
    // its EIP-8037 `regular.max(floor) > TX_MAX_GAS_LIMIT` cap, and the equivalent
    // budget check in `VM::add_intrinsic_gas`. The L2 hook's transient `l1_gas`
    // shortfall raises `L1GasReservationTooLow` instead, so it does not reach here.
    msg.contains("gas limit lower than the minimum gas cost")
        || msg.contains("gas cost floor for calldata tokens")
        || msg.contains("Initcode size exceeded")
        // EIP-7825 / EIP-8037 per-tx gas cap. Three producers — `default_hook` plus
        // two in the L2 hook's fee-token path — and all three compare `gas_limit`
        // against a fork constant, so every one of them is deterministic.
        //
        // Admission rejects the cap too, but only at insertion and only while
        // `is_osaka_activated && !is_amsterdam_activated`, so this arm is
        // load-bearing in two ways. On L1: a tx admitted before Osaka survives in
        // the pool and then fails every build once Osaka is live. On L2: the hook
        // applies the cap from PRAGUE onward, ahead of admission's Osaka gate, so a
        // fee-token tx over the cap is admitted and then rejected on every build
        // with no fork boundary involved at all.
        || msg.contains("gas limit exceeds maximum")
}

/// Runs a plain (non blob) transaction, updates the gas count and returns the receipt
pub fn apply_plain_transaction(
    head: &HeadTransaction,
    context: &mut PayloadBuildContext,
) -> Result<Receipt, ChainError> {
    if context.vm_poisoned {
        return Err(EvmError::Custom(
            "cannot apply transaction: payload VM state is poisoned after failed rollback"
                .to_string(),
        )
        .into());
    }
    // The block value if this tx spends its whole gas limit. Checked before execution
    // because the L1 builder cannot roll back an executed tx: failing here leaves the
    // VM state and every counter untouched.
    U256::from(head.tx.gas_limit())
        .checked_mul(head.tip)
        .and_then(|max_tx_value| context.block_value.checked_add(max_tx_value))
        .ok_or_else(|| EvmError::Custom("block value does not fit in 256 bits".to_string()))?;
    let (receipt, report) = context.vm.execute_tx(
        &head.tx,
        &context.payload.header,
        &mut context.cumulative_gas_spent,
        head.tx.sender(),
    )?;

    // EIP-8037 (Amsterdam+): track regular and state gas separately
    let tx_state_gas = report.state_gas_used;
    let tx_regular_gas = report.gas_used.saturating_sub(tx_state_gas);

    // Compute new totals before committing them
    let new_regular = context
        .block_regular_gas_used
        .saturating_add(tx_regular_gas);
    let new_state = context.block_state_gas_used.saturating_add(tx_state_gas);

    // EIP-8037 (Amsterdam+): post-execution block gas overflow check
    // Reject the transaction if adding it would cause max(regular, state) to exceed the gas limit
    if context.is_amsterdam && new_regular.max(new_state) > context.payload.header.gas_limit {
        // Rollback transaction state before returning error:
        // 1. Undo DB mutations (nonce, balance, storage, etc.)
        // 2. Revert cumulative gas counter inflation
        // If rollback fails, poison the context so the builder aborts immediately
        // instead of continuing selection on a mutated VM.
        if let Err(undo_err) = context.vm.undo_last_tx() {
            context.vm_poisoned = true;
            return Err(EvmError::Custom(format!(
                "fatal tx rollback failure after 2D gas overflow: {undo_err}"
            ))
            .into());
        }
        // `cumulative_gas_spent` was bumped inside `execute_tx` above; revert it
        // now that the tx is being rejected. Use `saturating_sub` as a defensive
        // guard — cumulative must always dominate this tx's contribution unless
        // some upstream bug leaks a stale value, in which case we'd rather clamp
        // to 0 than underflow the counter.
        debug_assert!(
            context.cumulative_gas_spent >= report.gas_spent,
            "cumulative_gas_spent underflow on tx rollback"
        );
        context.cumulative_gas_spent = context
            .cumulative_gas_spent
            .saturating_sub(report.gas_spent);

        return Err(EvmError::Custom(format!(
            "block gas limit exceeded (state gas overflow): \
             max({new_regular}, {new_state}) = {} > gas_limit {}",
            new_regular.max(new_state),
            context.payload.header.gas_limit
        ))
        .into());
    }

    // Commit the new totals
    context.block_regular_gas_used = new_regular;
    context.block_state_gas_used = new_state;

    if context.is_amsterdam {
        debug!(
            "EIP-8037 tx gas: regular={tx_regular_gas} state={tx_state_gas} gas_used={} gas_spent={} block_regular={} block_state={} block_max={}",
            report.gas_used,
            report.gas_spent,
            context.block_regular_gas_used,
            context.block_state_gas_used,
            context
                .block_regular_gas_used
                .max(context.block_state_gas_used),
        );
    }

    // Update remaining_gas for block gas limit checks.
    // EIP-8037 (Amsterdam+): remaining_gas reflects both regular and state gas dimensions.
    // For pre-tx heuristic checks, this ensures we reject txs when either dimension is full.
    if context.is_amsterdam {
        context.remaining_gas = context
            .payload
            .header
            .gas_limit
            .saturating_sub(new_regular.max(new_state));
    } else {
        context.remaining_gas = context.remaining_gas.saturating_sub(report.gas_used);
    }

    // Block value uses gas_spent (what the user actually pays) for tip calculation.
    // It cannot saturate: `gas_spent` is at most the gas limit checked above.
    context.block_value = context
        .block_value
        .saturating_add(U256::from(report.gas_spent).saturating_mul(head.tip));
    Ok(receipt)
}

/// A struct representing suitable mempool transactions waiting to be included in a block
// TODO: Consider using VecDequeue instead of Vec
pub struct TransactionQueue {
    // The first transaction for each account along with its tip, sorted by highest tip
    heads: Vec<HeadTransaction>,
    // The remaining txs grouped by account and sorted by nonce
    txs: SeededHashMap<Address, Vec<MempoolTransaction>>,
    // Base Fee stored for tip calculations
    base_fee: Option<u64>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct HeadTransaction {
    pub tx: MempoolTransaction,
    pub tip: U256,
}

impl std::ops::Deref for HeadTransaction {
    type Target = Transaction;

    fn deref(&self) -> &Self::Target {
        &self.tx
    }
}

impl From<HeadTransaction> for Transaction {
    fn from(val: HeadTransaction) -> Self {
        val.tx.transaction().clone()
    }
}

impl TransactionQueue {
    /// Creates a new TransactionQueue from a set of transactions grouped by sender and sorted by nonce
    fn new(
        mut txs: SeededHashMap<Address, Vec<MempoolTransaction>>,
        base_fee: Option<u64>,
    ) -> Result<Self, ChainError> {
        let mut heads = Vec::with_capacity(100);
        for txs in txs.values_mut() {
            // Pull the first tx from each list and add it to the heads list
            // This should be a newly filtered tx list so we are guaranteed to have a first element
            let head_tx = txs.remove(0);
            heads.push(HeadTransaction {
                // We already ran this method when filtering the transactions from the mempool so it shouldn't fail
                tip: head_tx
                    .effective_gas_tip(base_fee)
                    .ok_or(ChainError::InvalidBlock(
                        InvalidBlockError::InvalidTransaction("Attempted to add an invalid transaction to the block. The transaction filter must have failed.".to_owned()),
                    ))?,
                tx: head_tx,
            });
        }
        // Sort heads by higest tip (and lowest timestamp if tip is equal)
        heads.sort();
        Ok(TransactionQueue {
            heads,
            txs,
            base_fee,
        })
    }

    /// Remove all transactions from the queue
    pub fn clear(&mut self) {
        self.heads.clear();
        self.txs.clear();
    }

    /// Returns true if there are no more transactions in the queue
    pub fn is_empty(&self) -> bool {
        self.heads.is_empty()
    }

    /// Returns the head transaction with the highest tip
    /// If there is more than one transaction with the highest tip, return the one with the lowest timestamp
    pub fn peek(&self) -> Option<HeadTransaction> {
        self.heads.first().cloned()
    }

    /// Removes current head transaction and all transactions from the given sender
    pub fn pop(&mut self) {
        if !self.is_empty() {
            let sender = self.heads.remove(0).tx.sender();
            self.txs.remove(&sender);
        }
    }

    /// Remove the top transaction
    /// Add a tx from the same sender to the head transactions
    pub fn shift(&mut self) -> Result<(), ChainError> {
        let tx = self.heads.remove(0);
        if let Some(txs) = self.txs.get_mut(&tx.tx.sender()) {
            // Fetch next head
            if !txs.is_empty() {
                let head_tx = txs.remove(0);
                let head = HeadTransaction {
                    // We already ran this method when filtering the transactions from the mempool so it shouldn't fail
                    tip: head_tx.effective_gas_tip(self.base_fee).ok_or(
                        ChainError::InvalidBlock(
                            InvalidBlockError::InvalidTransaction("Attempted to add an invalid transaction to the block. The transaction filter must have failed.".to_owned()),
                        ),
                    )?,
                    tx: head_tx,
                };
                // Insert head into heads list while maintaing order
                let index = match self.heads.binary_search(&head) {
                    Ok(index) => index, // Same ordering shouldn't be possible when adding timestamps
                    Err(index) => index,
                };
                self.heads.insert(index, head);
            }
        }
        Ok(())
    }
}

// Orders transactions by highest tip, if tip is equal, orders by lowest timestamp
impl Ord for HeadTransaction {
    fn cmp(&self, other: &Self) -> Ordering {
        match (self.tx_type(), other.tx_type()) {
            (TxType::Privileged, TxType::Privileged) => return self.nonce().cmp(&other.nonce()),
            (TxType::Privileged, _) => return Ordering::Less,
            (_, TxType::Privileged) => return Ordering::Greater,
            _ => (),
        };
        match other.tip.cmp(&self.tip) {
            Ordering::Equal => self.tx.time().cmp(&other.tx.time()),
            ordering => ordering,
        }
    }
}

impl PartialOrd for HeadTransaction {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

/// Tests for EIP-8079 burned_fees production (LStar-gated) in finalize_payload.
#[cfg(test)]
mod burned_fees_payload_tests {
    use super::*;
    use ethrex_common::types::{DEFAULT_BUILDER_GAS_CEIL, ELASTICITY_MULTIPLIER, Genesis};
    use ethrex_storage::EngineType;
    use ethrex_vm::compute_burned_fees;
    use std::path::Path;

    /// Load the execution-api genesis (has all Prague system contracts deployed) and
    /// override the chain config to add Amsterdam / LStar activation timestamps.
    fn load_genesis_with_forks(amsterdam: bool, lstar: bool) -> Genesis {
        let path = Path::new(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../fixtures/genesis/execution-api.json"
        ));
        let mut genesis = Genesis::try_from(path).expect("Failed to load execution-api genesis");
        // Patch the fork timestamps.
        genesis.config.amsterdam_time = amsterdam.then_some(0);
        genesis.config.lstar_time = lstar.then_some(0);
        // Amsterdam/LStar require slot_number in the genesis header; set it here.
        if amsterdam || lstar {
            genesis.slot_number = Some(0);
        }
        genesis
    }

    /// Build one empty payload on top of genesis and return the produced block.
    /// `slot_number` must be `Some` when LStar is active (RLP contiguity invariant).
    async fn build_empty_payload(genesis: Genesis, slot_number: Option<u64>) -> Block {
        let mut store =
            Store::new("store.db", EngineType::InMemory).expect("Failed to create in-memory store");
        store
            .add_initial_state(genesis)
            .await
            .expect("Failed to add genesis");
        let blockchain = Blockchain::default_with_store(store.clone());
        let genesis_header = store
            .get_block_header(0)
            .expect("failed to read genesis header")
            .expect("genesis header missing");
        let args = BuildPayloadArgs {
            parent: genesis_header.hash(),
            timestamp: 1,
            fee_recipient: Address::zero(),
            random: H256::zero(),
            withdrawals: Some(Vec::new()),
            beacon_root: Some(H256::zero()),
            slot_number,
            version: 1,
            elasticity_multiplier: ELASTICITY_MULTIPLIER,
            gas_ceil: DEFAULT_BUILDER_GAS_CEIL,
        };
        let block_template =
            create_payload(&args, &store, Bytes::new()).expect("create_payload failed");
        blockchain
            .build_payload(block_template)
            .expect("build_payload failed")
            .payload
    }

    /// LStar block must have burned_fees = Some(compute_burned_fees(base_fee, gas_spent,
    /// blob_base_fee, blob_gas_used)) where gas_spent is post-refund (last receipt's
    /// cumulative_gas_used), matching the verification path.
    #[tokio::test]
    async fn lstar_block_produces_burned_fees() {
        let genesis = load_genesis_with_forks(true, true);
        let config = genesis.config;
        // slot_number=Some(1): required by the RLP trailing-optional contiguity invariant
        // when burned_fees is Some (LStar+).
        let block = build_empty_payload(genesis, Some(1)).await;
        let header = &block.header;

        // Compute expected using the same helper + same-basis inputs as finalize_payload.
        // Empty block: no receipts → gas_spent = 0; no blobs → blob_gas_used = 0.
        let blob_base_fee = blob_base_fee(header, &config)
            .and_then(|fee| u64::try_from(fee).ok())
            .unwrap_or(u64::MAX);

        let expected = compute_burned_fees(
            header.base_fee_per_gas.unwrap_or(0),
            0, // gas_spent = 0 (no transactions → no receipts)
            blob_base_fee,
            header.blob_gas_used.unwrap_or(0),
        );

        assert_eq!(
            header.burned_fees,
            Some(expected),
            "LStar: burned_fees must equal compute_burned_fees(base_fee={}, gas_spent=0, blob_base_fee={}, blob_gas_used={})",
            header.base_fee_per_gas.unwrap_or(0),
            blob_base_fee,
            header.blob_gas_used.unwrap_or(0),
        );
    }

    /// Pre-LStar (Amsterdam) blocks must leave burned_fees = None.
    #[tokio::test]
    async fn amsterdam_block_does_not_set_burned_fees() {
        let genesis = load_genesis_with_forks(true, false); // Amsterdam only, no LStar
        let block = build_empty_payload(genesis, None).await;
        assert_eq!(
            block.header.burned_fees, None,
            "Amsterdam (pre-LStar): burned_fees must be None"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn create_payload_emits_explicit_empty_withdrawals_post_shanghai() {
        // Regression: the L2 block producer passes `withdrawals: None`, which
        // `create_payload` used to leak into the body while the header still
        // committed to the empty withdrawals root — a block shape
        // `validate_block_body` rejects (and every reference client rejects).
        let mut store = ethrex_storage::Store::new("", ethrex_storage::EngineType::InMemory)
            .expect("in-memory store");
        store
            .set_chain_config(&ChainConfig {
                london_block: Some(1),
                shanghai_time: Some(0),
                ..Default::default()
            })
            .await
            .expect("chain config");
        let parent = BlockHeader {
            gas_limit: 30_000_000,
            ..Default::default()
        };
        let parent_hash = parent.hash();
        store
            .add_block_header(parent_hash, parent)
            .await
            .expect("parent header");

        let args = BuildPayloadArgs {
            parent: parent_hash,
            timestamp: 1,
            fee_recipient: Address::zero(),
            random: H256::zero(),
            withdrawals: None,
            beacon_root: None,
            slot_number: None,
            version: 2,
            elasticity_multiplier: 2,
            gas_ceil: 30_000_000,
        };
        let block = create_payload(&args, &store, Bytes::new()).expect("payload");

        // The body must carry an explicit empty list matching the header's
        // empty root, and the produced block must pass body validation.
        assert_eq!(block.body.withdrawals, Some(vec![]));
        assert!(block.header.withdrawals_root.is_some());
        ethrex_common::types::validate_block_body(&block.header, &block.body, &NativeCrypto)
            .expect("produced block must pass validate_block_body");
    }

    #[test]
    fn nonce_mismatch_detected_from_chain_error() {
        // Build the ChainError through the REAL production conversion path so a
        // change to the TxValidationError/VMError Display strings breaks this
        // test instead of silently breaking `is_nonce_mismatch` (which keys off
        // the "Nonce mismatch" substring). Path:
        // TxValidationError::NonceMismatch -> VMError -> EvmError::Transaction
        // (via From, which stringifies) -> ChainError::InvalidBlock.
        use ethrex_levm::errors::{TxValidationError, VMError};
        let nonce_err: ChainError =
            EvmError::from(VMError::from(TxValidationError::NonceMismatch {
                expected: 5,
                actual: 7,
            }))
            .into();
        assert!(
            is_nonce_mismatch(&nonce_err),
            "is_nonce_mismatch must match the real NonceMismatch Display; got: {nonce_err}"
        );
        // A different validation error must NOT match, also via the real path.
        let other: ChainError =
            EvmError::from(VMError::from(TxValidationError::InsufficientAccountFunds)).into();
        assert!(
            !is_nonce_mismatch(&other),
            "is_nonce_mismatch must not match unrelated errors; got: {other}"
        );
    }

    /// A tx whose execution hit a failed database read aborts the build and stays pooled,
    /// frame tx or not; one that is invalid, or a store error before execution, does not.
    #[test]
    fn local_failures_are_told_from_tx_failures() {
        use ethrex_levm::errors::{DatabaseError, TxValidationError, VMError};
        let read_failed: ChainError = EvmError::from(VMError::from(DatabaseError::Custom(
            "read failed".to_string(),
        )))
        .into();
        assert!(is_local_failure(&read_failed), "{read_failed:?}");
        // A pre-execution read (a missing blob sidecar) leaves no state behind: skip the
        // tx, do not abort the build.
        assert!(!is_local_failure(&ChainError::StoreError(
            ethrex_storage::error::StoreError::Custom("sidecar missing".to_string())
        )));
        let invalid: ChainError =
            EvmError::from(VMError::from(TxValidationError::InvalidFrameTransaction)).into();
        assert!(!is_local_failure(&invalid), "{invalid:?}");
    }

    #[test]
    fn deterministic_invalid_detected_from_chain_error() {
        // Pin `is_deterministic_invalid`'s Display substrings through the REAL
        // production conversion path (same rationale as the nonce-mismatch pin
        // test above): a reworded levm error must break this test, not silently
        // stop evicting doomed txs.
        use ethrex_levm::errors::{TxValidationError, VMError};
        let to_chain =
            |e: TxValidationError| -> ChainError { EvmError::from(VMError::from(e)).into() };

        // Intrinsically invalid at this nonce forever -> must be evicted.
        for (err, name) in [
            (TxValidationError::IntrinsicGasTooLow, "IntrinsicGasTooLow"),
            (
                TxValidationError::IntrinsicGasBelowFloorGasCost,
                "IntrinsicGasBelowFloorGasCost",
            ),
            (
                TxValidationError::InitcodeSizeExceeded {
                    max_size: 1,
                    actual_size: 2,
                },
                "InitcodeSizeExceeded",
            ),
            (
                TxValidationError::TxMaxGasLimitExceeded {
                    tx_hash: H256::zero(),
                    tx_gas_limit: 1,
                },
                "TxMaxGasLimitExceeded",
            ),
        ] {
            let e = to_chain(err);
            assert!(
                is_deterministic_invalid(&e),
                "is_deterministic_invalid must match {name}; got: {e}"
            );
        }

        // Transient failures (nonce gap, balance, fees) must NOT be evicted.
        for (err, name) in [
            (
                TxValidationError::NonceMismatch {
                    expected: 5,
                    actual: 7,
                },
                "NonceMismatch",
            ),
            (
                TxValidationError::InsufficientAccountFunds,
                "InsufficientAccountFunds",
            ),
            (
                TxValidationError::InsufficientMaxFeePerGas,
                "InsufficientMaxFeePerGas",
            ),
        ] {
            let e = to_chain(err);
            assert!(
                !is_deterministic_invalid(&e),
                "is_deterministic_invalid must NOT match transient {name}; got: {e}"
            );
        }
    }

    #[test]
    fn l1_gas_reservation_too_low_is_not_deterministic() {
        // The L2 hook's `reserve_l1_gas` rejects a tx whose gas limit cannot cover
        // the reserved `l1_gas`, which tracks the L1 fee config and the block's gas
        // price — so the same tx can succeed a block later. That failure MUST stay
        // pooled, which is why it has its own variant instead of reusing
        // `IntrinsicGasTooLow`. If the two are ever merged again, this test fails
        // and eviction stops silently dropping recoverable L2 txs.
        use ethrex_levm::errors::{TxValidationError, VMError};
        let to_chain =
            |e: TxValidationError| -> ChainError { EvmError::from(VMError::from(e)).into() };

        let transient = to_chain(TxValidationError::L1GasReservationTooLow);
        assert!(
            !is_deterministic_invalid(&transient),
            "L1GasReservationTooLow is transient (l1_gas varies per block) and must \
             NOT be evicted; got: {transient}"
        );

        // The distinction is only meaningful if the two stringify differently: a
        // reworded `L1GasReservationTooLow` that drifted into containing the
        // intrinsic-gas substring would start being evicted.
        let permanent = to_chain(TxValidationError::IntrinsicGasTooLow);
        assert!(
            is_deterministic_invalid(&permanent),
            "IntrinsicGasTooLow must still be evicted; got: {permanent}"
        );
        assert_ne!(
            transient.to_string(),
            permanent.to_string(),
            "L1GasReservationTooLow and IntrinsicGasTooLow must not share a Display \
             string, or the transient case becomes unclassifiable"
        );
    }
}

#[cfg(test)]
mod payload_lifecycle_tests {
    use super::*;
    use ethrex_common::types::{
        DEFAULT_BUILDER_GAS_CEIL, EIP1559Transaction, ELASTICITY_MULTIPLIER, Genesis,
        GenesisAccount, MAX_GAS_LIMIT, TxKind, Withdrawal,
    };
    use ethrex_common::validate_block_pre_execution;
    use ethrex_crypto::keccak::keccak_hash;
    use ethrex_storage::EngineType;
    use std::path::Path;
    use std::sync::{
        Barrier,
        atomic::{AtomicBool, AtomicUsize, Ordering as AtomicOrd},
    };

    /// Deterministic fake clock driven explicitly by `advance()` without requiring
    /// Tokio's `test-util` feature.
    struct FakePayloadClock {
        mono_origin: tokio::time::Instant,
        wall_origin: SystemTime,
        elapsed_ms: AtomicU64,
        tick: tokio::sync::Notify,
    }

    impl FakePayloadClock {
        fn new(wall_origin_secs: u64) -> Self {
            Self {
                mono_origin: tokio::time::Instant::now(),
                wall_origin: UNIX_EPOCH + Duration::from_secs(wall_origin_secs),
                elapsed_ms: AtomicU64::new(0),
                tick: tokio::sync::Notify::new(),
            }
        }

        fn advance(&self, delta: Duration) {
            self.elapsed_ms
                .fetch_add(delta.as_millis() as u64, AtomicOrd::SeqCst);
            self.tick.notify_waiters();
        }
    }

    impl PayloadClock for FakePayloadClock {
        fn now_monotonic(&self) -> tokio::time::Instant {
            self.mono_origin + Duration::from_millis(self.elapsed_ms.load(AtomicOrd::SeqCst))
        }

        fn now_wall(&self) -> SystemTime {
            self.wall_origin + Duration::from_millis(self.elapsed_ms.load(AtomicOrd::SeqCst))
        }

        fn sleep_until(
            &self,
            deadline: tokio::time::Instant,
        ) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
            Box::pin(async move {
                loop {
                    let mut notified = std::pin::pin!(self.tick.notified());
                    notified.as_mut().enable();
                    if self.now_monotonic() >= deadline {
                        return;
                    }
                    notified.await;
                }
            })
        }
    }

    fn load_execution_api_genesis(amsterdam: bool, lstar: bool) -> Genesis {
        let path = Path::new(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../fixtures/genesis/execution-api.json"
        ));
        let mut genesis = Genesis::try_from(path).expect("load execution-api genesis");
        genesis.config.amsterdam_time = amsterdam.then_some(0);
        genesis.config.lstar_time = lstar.then_some(0);
        if amsterdam || lstar {
            genesis.slot_number = Some(0);
        }
        genesis
    }

    fn signed_eip1559_tx(
        chain_id: u64,
        nonce: u64,
        gas_limit: u64,
        tip: u64,
    ) -> (Transaction, Address) {
        let tx = Transaction::EIP1559Transaction(EIP1559Transaction {
            chain_id,
            nonce,
            max_priority_fee_per_gas: U256::from(tip),
            max_fee_per_gas: U256::from(1_000_000_000_000 + tip),
            gas_limit,
            to: TxKind::Call(Address::from_low_u64_be(0xdead)),
            value: U256::from(1u64),
            data: Bytes::new(),
            access_list: Vec::new(),
            signature_y_parity: U256::zero(),
            signature_r: U256::from(1u64),
            signature_s: U256::from(1u64),
            ..Default::default()
        });
        let sender = tx
            .sender(&NativeCrypto)
            .expect("valid synthetic ECDSA signature recovers sender");
        (tx, sender)
    }

    async fn setup_blockchain(
        mut genesis: Genesis,
        funded: &[(Address, U256)],
    ) -> (Arc<Blockchain>, Store, BlockHeader) {
        for &(addr, balance) in funded {
            genesis.alloc.insert(
                addr,
                GenesisAccount {
                    code: Bytes::new(),
                    storage: BTreeMap::new(),
                    balance,
                    nonce: 0,
                },
            );
        }
        let mut store =
            Store::new("store.db", EngineType::InMemory).expect("create in-memory store");
        store.add_initial_state(genesis).await.expect("add genesis");
        let genesis_header = store
            .get_block_header(0)
            .expect("read genesis")
            .expect("genesis exists");
        let blockchain = Arc::new(Blockchain::default_with_store(store.clone()));
        (blockchain, store, genesis_header)
    }

    fn make_template(
        store: &Store,
        parent_hash: BlockHash,
        timestamp: u64,
        slot_number: Option<u64>,
        withdrawals: Option<Vec<Withdrawal>>,
    ) -> Block {
        let args = BuildPayloadArgs {
            parent: parent_hash,
            timestamp,
            fee_recipient: Address::from_low_u64_be(0xfeed),
            random: H256::zero(),
            withdrawals,
            beacon_root: Some(H256::zero()),
            slot_number,
            version: if slot_number.is_some() { 4 } else { 3 },
            elasticity_multiplier: ELASTICITY_MULTIPLIER,
            gas_ceil: DEFAULT_BUILDER_GAS_CEIL,
        };
        create_payload(&args, store, Bytes::new()).expect("create_payload")
    }

    #[test]
    fn calc_gas_limit_takes_the_closest_allowed_limit_to_the_ceiling() {
        let max = MAX_GAS_LIMIT;
        for (parent, ceiling, expected) in [
            // Toward the ceiling by the most allowed, and no further than the ceiling.
            (30_000_000, 60_000_000, 30_029_295),
            (60_000_000, 30_000_000, 59_941_408),
            (30_000_000, 30_000_100, 30_000_100),
            (30_000_000, 29_999_900, 29_999_900),
            (30_000_000, 30_000_000, 30_000_000),
            // Never under the minimum gas limit.
            (5_001, 0, 5_000),
            // Parents under the divisor, which allow no change.
            (0, 60_000_000, 0),
            (1_000, 60_000_000, 1_000),
            (1_023, 0, 1_023),
            // Never over the maximum gas limit, 2^63 - 1.
            (max, max, max),
            (max, 1 << 63, max),
            (max, u64::MAX, max),
            (max - 5, u64::MAX, max),
            (max, 0, max - (max / 1024 - 1)),
            // Parents too far over the maximum to come down to it, which have no valid child.
            (u64::MAX, u64::MAX, u64::MAX),
            (u64::MAX, 0, u64::MAX),
        ] {
            assert_eq!(
                calc_gas_limit(parent, ceiling),
                expected,
                "parent {parent}, ceiling {ceiling}"
            );
        }
    }

    /// EIP-1559: the block that activates London, block 1 here, has the initial base fee
    /// whatever its parent used, and a gas limit bounded by twice the parent's, and block
    /// validation accepts it. A custom genesis can set a base fee before London: block 1 still
    /// has the initial base fee, not the one the genesis's would give.
    #[tokio::test]
    async fn first_london_payload_is_valid() {
        for genesis_base_fee in [None, Some(7), Some(INITIAL_BASE_FEE)] {
            let mut genesis = load_execution_api_genesis(false, false);
            genesis.config.london_block = Some(1);
            genesis.base_fee_per_gas = genesis_base_fee;
            let (_, store, empty_parent) = setup_blockchain(genesis, &[]).await;
            assert_eq!(empty_parent.base_fee_per_gas, genesis_base_fee);
            let mut full_parent = empty_parent.clone();
            full_parent.gas_used = full_parent.gas_limit;
            full_parent.hash = Default::default();
            store
                .add_block_header(full_parent.hash(), full_parent.clone())
                .await
                .expect("store the full parent");

            for parent in [empty_parent, full_parent] {
                let case = format!(
                    "genesis base fee {genesis_base_fee:?}, used {}",
                    parent.gas_used
                );
                let block = make_template(&store, parent.hash(), 12, None, Some(vec![]));
                let header = &block.header;
                assert_eq!(header.base_fee_per_gas, Some(INITIAL_BASE_FEE), "{case}");
                let doubled = parent.gas_limit * 2;
                assert_eq!(
                    header.gas_limit,
                    calc_gas_limit(doubled, DEFAULT_BUILDER_GAS_CEIL),
                    "{case}"
                );
                assert!(header.gas_limit.abs_diff(doubled) < doubled / 1024);
                assert!(header.gas_limit.abs_diff(parent.gas_limit) >= parent.gas_limit / 1024);
                let config = store.get_chain_config();
                validate_block_pre_execution(&block, &parent, &config, ELASTICITY_MULTIPLIER)
                    .expect(&case);
            }
        }
    }

    /// A payload has a base fee, so there is none for a block before London, also where the
    /// parent has a base fee.
    #[tokio::test]
    async fn there_is_no_payload_before_london() {
        for london_block in [None, Some(2)] {
            for parent_base_fee in [None, Some(1_000_000_000)] {
                let mut genesis = load_execution_api_genesis(false, false);
                genesis.config.london_block = london_block;
                genesis.base_fee_per_gas = parent_base_fee;
                let (_, store, parent) = setup_blockchain(genesis, &[]).await;
                assert_eq!(parent.base_fee_per_gas, parent_base_fee);
                assert!(matches!(
                    create_payload(&payload_args(&parent), &store, Bytes::new()),
                    Err(ChainError::InvalidBlock(InvalidBlockError::InvalidHeader(
                        InvalidBlockHeaderError::BaseFeePerGasPresent
                    )))
                ));
            }
        }
    }

    /// An elasticity multiplier of 0, or one that leaves the parent without a gas target, has
    /// no payload, on the block that activates London or on a later one.
    #[tokio::test]
    async fn there_is_no_payload_without_a_gas_target() {
        for after_london in [true, false] {
            let mut genesis = load_execution_api_genesis(false, false);
            if !after_london {
                genesis.config.london_block = Some(1);
                genesis.base_fee_per_gas = None;
            }
            let (_, store, parent) = setup_blockchain(genesis, &[]).await;
            for elasticity_multiplier in [0, u64::MAX] {
                let mut args = payload_args(&parent);
                args.elasticity_multiplier = elasticity_multiplier;
                assert!(
                    is_gas_limit_error(&create_payload(&args, &store, Bytes::new())),
                    "London {after_london}, multiplier {elasticity_multiplier}"
                );
            }
        }
    }

    /// EIP-1559 takes the parent's gas limit as its gas target on the block that activates
    /// London, so a multiplier past the parent's gas limit is valid there: on a parent with
    /// 5_000 gas, a multiplier of 5_001 gives the gas limits around 25_005_000. After London
    /// the same parent has a gas target of 0, and no child.
    #[tokio::test]
    async fn multiplier_past_the_parent_gas_limit_is_valid_only_where_london_starts() {
        for after_london in [true, false] {
            let mut genesis = load_execution_api_genesis(false, false);
            genesis.gas_limit = 5_000;
            if !after_london {
                genesis.config.london_block = Some(1);
                genesis.base_fee_per_gas = None;
            }
            let (_, store, parent) = setup_blockchain(genesis, &[]).await;
            for gas_ceil in [0, 25_005_000, u64::MAX] {
                let mut args = payload_args(&parent);
                args.elasticity_multiplier = 5_001;
                args.gas_ceil = gas_ceil;
                let payload = create_payload(&args, &store, Bytes::new());
                let case = format!("London {after_london}, ceiling {gas_ceil}");
                if after_london {
                    assert!(is_gas_limit_error(&payload), "{case}");
                    continue;
                }
                let block = payload.expect(&case);
                assert_eq!(block.header.base_fee_per_gas, Some(INITIAL_BASE_FEE));
                let expected = gas_ceil.clamp(24_980_583, 25_029_417);
                assert_eq!(block.header.gas_limit, expected, "{case}");
                let config = store.get_chain_config();
                validate_block_pre_execution(&block, &parent, &config, 5_001).expect(&case);
            }
        }
    }

    fn payload_args(parent: &BlockHeader) -> BuildPayloadArgs {
        BuildPayloadArgs {
            parent: parent.hash(),
            timestamp: 12,
            fee_recipient: Address::from_low_u64_be(0xfeed),
            random: H256::zero(),
            withdrawals: Some(vec![]),
            beacon_root: Some(H256::zero()),
            slot_number: None,
            version: 3,
            elasticity_multiplier: ELASTICITY_MULTIPLIER,
            gas_ceil: DEFAULT_BUILDER_GAS_CEIL,
        }
    }

    fn is_gas_limit_error<T>(result: &Result<T, ChainError>) -> bool {
        matches!(
            result,
            Err(ChainError::InvalidBlock(InvalidBlockError::InvalidHeader(
                InvalidBlockHeaderError::GasLimitTooFarFromParent
            )))
        )
    }

    /// A parent's gas limit can be any value. One under the bound divisor, or too far from the
    /// minimum or the maximum gas limit to reach it, has no valid child. The first London block
    /// takes twice its parent's gas limit, so it is valid on lower parents, and not on as high
    /// ones.
    #[tokio::test]
    async fn payload_gas_limit_at_the_extremes() {
        let max = MAX_GAS_LIMIT;
        // The highest gas limits whose range reaches down to the maximum: `limit - (limit /
        // 1024 - 1)` is 2^63 - 1 for the first, and twice the second has the same range.
        let highest = 9_232_388_040_800_870_406;
        let highest_first = highest / 2;
        // The parent's gas limit, whether a later block is valid on it, and whether the first
        // London block is.
        let cases = [
            (0, false, false),
            (511, false, false),
            (1_000, false, false),
            (1_023, false, false),
            (2_498, false, false),
            (2_499, false, true),
            (4_996, false, true),
            (4_997, true, true),
            (5_000, true, true),
            (max / 2, true, true),
            (highest_first, true, true),
            (highest_first + 1, true, false),
            (max, true, false),
            (highest, true, false),
            (highest + 1, false, false),
            (u64::MAX, false, false),
        ];
        let cases = cases
            .into_iter()
            .flat_map(|(limit, later, first)| [(limit, true, later), (limit, false, first)]);
        for (parent_gas_limit, after_london, has_a_child) in cases {
            let mut genesis = load_execution_api_genesis(false, false);
            genesis.gas_limit = parent_gas_limit;
            if !after_london {
                genesis.config.london_block = Some(1);
                genesis.base_fee_per_gas = None;
            }
            let (_, store, parent) = setup_blockchain(genesis, &[]).await;
            let case = format!("parent {parent_gas_limit}, London {after_london}");
            for gas_ceil in [0, DEFAULT_BUILDER_GAS_CEIL, 1 << 63, u64::MAX] {
                let mut args = payload_args(&parent);
                args.gas_ceil = gas_ceil;
                let payload = create_payload(&args, &store, Bytes::new());
                if !has_a_child {
                    assert!(is_gas_limit_error(&payload), "{case}");
                    continue;
                }
                let block = payload.expect(&case);
                let gas_limit = block.header.gas_limit;
                assert!((5_000..=max).contains(&gas_limit), "{case}");
                if parent_gas_limit == max && gas_ceil > max {
                    assert_eq!(gas_limit, max);
                }
                let config = store.get_chain_config();
                validate_block_pre_execution(&block, &parent, &config, ELASTICITY_MULTIPLIER)
                    .expect(&case);
            }
        }
    }

    /// A payload on the last block number, or on a parent whose blob gas is past 64 bits, is
    /// refused, as its import would be: neither the number nor the excess blob gas saturates.
    #[tokio::test]
    async fn there_is_no_payload_on_a_parent_without_a_successor() {
        use InvalidBlockHeaderError::{BlockNumberNotOneGreater, ExcessBlobGasIncorrect};
        let genesis = load_execution_api_genesis(false, false);
        let (_, store, genesis_header) = setup_blockchain(genesis, &[]).await;
        let create = async |number, excess_blob_gas, blob_gas_used| {
            let mut parent = genesis_header.clone();
            parent.hash = Default::default();
            parent.number = number;
            parent.excess_blob_gas = Some(excess_blob_gas);
            parent.blob_gas_used = Some(blob_gas_used);
            store
                .add_block_header(parent.hash(), parent.clone())
                .await
                .expect("store the parent");
            match create_payload(&payload_args(&parent), &store, Bytes::new()) {
                Ok(block) => Ok(block.header.number),
                Err(ChainError::InvalidBlock(InvalidBlockError::InvalidHeader(error))) => {
                    Err(error.to_string())
                }
                Err(error) => panic!("{error}"),
            }
        };
        assert_eq!(create(u64::MAX - 1, 0, 0).await, Ok(u64::MAX));
        assert_eq!(
            create(u64::MAX, 0, 0).await,
            Err(BlockNumberNotOneGreater.to_string())
        );
        assert_eq!(create(7, u64::MAX, 0).await, Ok(8));
        assert_eq!(
            create(7, u64::MAX, 1).await,
            Err(ExcessBlobGasIncorrect.to_string())
        );
    }

    /// A blob base fee past 64 bits, or past 256, leaves out the blob transactions that cannot
    /// pay it, and not the others.
    #[tokio::test]
    async fn extreme_blob_base_fee_only_leaves_out_blob_transactions() {
        use ethrex_common::types::EIP4844Transaction;
        let mut genesis = load_execution_api_genesis(false, false);
        genesis.config.osaka_time = Some(0);
        let chain_id = genesis.config.chain_id;
        let (plain, plain_sender) = signed_eip1559_tx(chain_id, 0, 21_000, 1);
        let (blockchain, store, parent) = setup_blockchain(
            genesis,
            &[(plain_sender, U256::from(10_000_000_000_000_000_000u128))],
        )
        .await;
        let blob = |max_fee_per_blob_gas, signature_s| {
            Transaction::EIP4844Transaction(EIP4844Transaction {
                chain_id,
                max_priority_fee_per_gas: U256::one(),
                max_fee_per_gas: U256::from(1_000_000_000_000u64),
                max_fee_per_blob_gas,
                gas: 21_000,
                blob_versioned_hashes: vec![H256::zero()],
                signature_r: U256::one(),
                signature_s: U256::from(signature_s),
                ..Default::default()
            })
        };
        let (cheap, rich) = (blob(U256::from(u64::MAX), 2), blob(U256::MAX, 3));
        for tx in [&plain, &cheap, &rich] {
            let sender = tx.sender(&NativeCrypto).expect("sender");
            let pooled = MempoolTransaction::new(tx.clone(), sender);
            let hash = tx.hash(&NativeCrypto);
            blockchain
                .mempool
                .add_transaction(hash, sender, pooled, None, None)
                .expect("pool");
        }

        // The excess blob gas, and the blob transactions that can pay its base fee.
        for (excess_blob_gas, payable) in [
            (0, vec![&cheap, &rich]),
            // e^59.9, about 2^86.
            (300_000_000, vec![&rich]),
            // e^399.4, past 2^256.
            (2_000_000_000, vec![]),
        ] {
            let mut template = make_template(&store, parent.hash(), 12, None, Some(vec![]));
            template.header.excess_blob_gas = Some(excess_blob_gas);
            let mut context =
                PayloadBuildContext::new(template, &store, &blockchain.options.r#type)
                    .expect("context");
            let (mut plain_txs, mut blob_txs) = blockchain
                .fetch_mempool_transactions(&mut context)
                .expect("transactions");
            assert_eq!(
                plain_txs.peek().map(|head| head.tx.transaction().clone()),
                Some(plain.clone()),
                "excess {excess_blob_gas}"
            );
            plain_txs.pop();
            assert!(plain_txs.is_empty());
            let mut found = Vec::new();
            while let Some(head) = blob_txs.peek() {
                found.push(head.tx.transaction().clone());
                blob_txs.pop();
            }
            assert_eq!(found.len(), payable.len(), "excess {excess_blob_gas}");
            assert!(payable.into_iter().all(|tx| found.contains(tx)));
        }

        // The blocks have the plain transaction.
        for excess_blob_gas in [300_000_000, 2_000_000_000] {
            let mut template = make_template(&store, parent.hash(), 12, None, Some(vec![]));
            template.header.excess_blob_gas = Some(excess_blob_gas);
            let payload = blockchain.build_payload(template).expect("build").payload;
            let transactions = payload.body.transactions;
            assert_eq!(transactions, std::slice::from_ref(&plain));
        }
    }

    /// A transaction taken back leaves the payload as it was: the block with it taken back
    /// between two others is the one without it. It writes and reads storage, creates an
    /// account and moves value.
    #[tokio::test]
    async fn transaction_taken_back_leaves_no_trace() {
        let mut genesis = load_execution_api_genesis(true, false);
        genesis.config.osaka_time = Some(0);
        let chain_id = genesis.config.chain_id;
        let contract = Address::repeat_byte(0xc0);
        genesis.alloc.insert(
            contract,
            GenesisAccount {
                // PUSH1 7 PUSH1 1 SSTORE, PUSH1 2 SLOAD POP, CREATE of no code with value 1
                code: Bytes::from(vec![
                    0x60, 0x07, 0x60, 0x01, 0x55, 0x60, 0x02, 0x54, 0x50, 0x60, 0x00, 0x60, 0x00,
                    0x60, 0x01, 0xf0, 0x50, 0x00,
                ]),
                storage: BTreeMap::from([(U256::from(2), U256::from(9))]),
                balance: U256::from(5),
                nonce: 1,
            },
        );
        let tx = |to, tip: u64, gas_limit, signature_s: u64| {
            let tx = Transaction::EIP1559Transaction(EIP1559Transaction {
                chain_id,
                max_priority_fee_per_gas: U256::from(tip),
                max_fee_per_gas: U256::from(1_000_000_000_000 + tip),
                gas_limit,
                to: TxKind::Call(to),
                value: U256::one(),
                signature_r: U256::one(),
                signature_s: U256::from(signature_s),
                ..Default::default()
            });
            let sender = tx.sender(&NativeCrypto).expect("sender");
            HeadTransaction {
                tx: MempoolTransaction::new(tx, sender),
                tip: U256::from(tip),
            }
        };
        // The recipients exist, so that the transfers cost the same with and without it.
        let recipient = Address::repeat_byte(0xaa);
        let first = tx(recipient, 3, 21_000, 1);
        let taken_back = tx(contract, 2, 1_000_000, 2);
        let last = tx(recipient, 1, 21_000, 3);
        let funds = U256::from(10_000_000_000_000_000_000u128);
        let funded = [&first, &taken_back, &last].map(|head| (head.tx.sender(), funds));
        let funded = [funded.as_slice(), &[(recipient, U256::one())]].concat();
        let (blockchain, store, parent) = setup_blockchain(genesis, &funded).await;

        let build = |with_taken_back: bool| {
            let template = make_template(&store, parent.hash(), 12, Some(1), Some(vec![]));
            let mut context =
                PayloadBuildContext::new(template, &store, &blockchain.options.r#type)
                    .expect("context");
            context.vm.db.keep_tx_backup = with_taken_back;
            blockchain
                .apply_system_operations(&mut context)
                .expect("system operations");
            let mut apply = |head: &HeadTransaction, keep: bool| {
                let items = context.block_access_list_items();
                let kept = blockchain
                    .apply_tx_to_payload_if(head.clone(), &mut context, |context| {
                        assert!(context.block_access_list_items() > items);
                        keep
                    })
                    .expect("the transaction is valid");
                assert_eq!(kept, keep);
                if !keep {
                    assert_eq!(context.block_access_list_items(), items);
                }
            };
            apply(&first, true);
            if with_taken_back {
                apply(&taken_back, false);
            }
            apply(&last, true);
            context.set_post_transaction_bal_index();
            blockchain
                .apply_withdrawals(&mut context)
                .expect("withdrawals");
            blockchain.extract_requests(&mut context).expect("requests");
            blockchain.finalize_payload(&mut context).expect("finalize");
            PayloadBuildResult::from(context)
        };
        let (without, with) = (build(false), build(true));
        assert_eq!(without.payload.body.transactions.len(), 2);
        assert_eq!(with.payload, without.payload);
        assert_eq!(with.block_value, without.block_value);
        assert_eq!(with.block_access_list, without.block_access_list);
        blockchain.add_block(with.payload).expect("valid block");
    }

    /// A header caches its hash when first hashed, and building a payload changes it after.
    #[tokio::test]
    async fn finalized_payload_has_the_hash_of_its_final_header() {
        let genesis = load_execution_api_genesis(false, false);
        let (blockchain, store, parent) = setup_blockchain(genesis, &[]).await;
        let draft = make_template(&store, parent.hash(), 12, None, Some(vec![]));
        let draft_hash = draft.hash();

        let payload = blockchain.build_payload(draft).expect("build").payload;
        let final_hash = H256(keccak_hash(payload.header.encode_to_vec()));
        assert_ne!(final_hash, draft_hash);
        assert_eq!(payload.hash(), final_hash);
    }

    /// A transaction that reads 460 slots, on a chain whose gas limit allows 500 access list
    /// items: the items of the transaction and of the system calls fit, and those of 40
    /// withdrawal recipients more do not.
    async fn chain_near_the_access_list_limit() -> (Arc<Blockchain>, Store, BlockHeader, Transaction)
    {
        // Reads the slots from 460 down to 1.
        let code = [
            0x61, 0x01, 0xcc, // PUSH2 460
            0x5b, // JUMPDEST
            0x80, 0x54, 0x50, // DUP1 SLOAD POP
            0x60, 0x01, 0x90, 0x03, // PUSH1 1 SWAP1 SUB
            0x80, 0x60, 0x03, 0x57, // DUP1 PUSH1 3 JUMPI
            0x00, // STOP
        ];
        chain_with_a_call(1_000_000, &code).await
    }

    /// A transaction that reads the balance of every precompile, on a chain whose gas limit,
    /// 30_000, allows 15 access list items. Precompiles are warm, so the 18 reads cost 100 gas
    /// each: the transaction alone goes past the limit.
    async fn chain_past_the_access_list_limit() -> (Arc<Blockchain>, Store, BlockHeader, Transaction)
    {
        let mut code = Vec::new();
        for precompile in (0x01..=0x11).chain([0x100u16]) {
            let [high, low] = precompile.to_be_bytes();
            // PUSH2 precompile BALANCE POP
            code.extend([0x61, high, low, 0x31, 0x50]);
        }
        code.push(0x00); // STOP
        chain_with_a_call(30_000, &code).await
    }

    /// An Osaka and Amsterdam chain whose gas limit is `gas_limit`, with a contract that runs
    /// `code`, and in the pool a transaction that calls it with that much gas.
    async fn chain_with_a_call(
        gas_limit: u64,
        code: &[u8],
    ) -> (Arc<Blockchain>, Store, BlockHeader, Transaction) {
        let mut genesis = load_execution_api_genesis(true, false);
        genesis.config.osaka_time = Some(0);
        genesis.gas_limit = gas_limit;
        let contract = Address::from_low_u64_be(0xbead);
        genesis.alloc.insert(
            contract,
            GenesisAccount {
                code: Bytes::copy_from_slice(code),
                storage: BTreeMap::new(),
                balance: U256::zero(),
                nonce: 1,
            },
        );
        let tx = Transaction::EIP1559Transaction(EIP1559Transaction {
            chain_id: genesis.config.chain_id,
            max_priority_fee_per_gas: U256::from(1u64),
            max_fee_per_gas: U256::from(1_000_000_000_001u64),
            gas_limit,
            to: TxKind::Call(contract),
            signature_r: U256::from(1u64),
            signature_s: U256::from(1u64),
            ..Default::default()
        });
        let sender = tx.sender(&NativeCrypto).expect("sender");
        let funded = [(sender, U256::from(10_000_000_000_000_000_000u128))];
        let (blockchain, store, parent) = setup_blockchain(genesis, &funded).await;
        add_pool_tx(&blockchain, tx.clone(), sender);
        (blockchain, store, parent, tx)
    }

    fn withdrawals_to_new_accounts(count: u64) -> Vec<Withdrawal> {
        (0..count)
            .map(|index| Withdrawal {
                index,
                validator_index: index,
                address: Address::from_low_u64_be(0x1_0000 + index),
                amount: 1,
            })
            .collect()
    }

    fn is_access_list_limit_error<T>(result: &Result<T, ChainError>) -> bool {
        matches!(
            result,
            Err(ChainError::InvalidBlock(
                InvalidBlockError::BlockAccessListSizeExceeded { .. }
            ))
        )
    }

    /// EIP-7928: a block whose access list has more items than its gas limit allows is
    /// invalid, so the payload keeps the block without transactions.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn payload_past_the_access_list_limit_is_the_block_without_transactions() {
        let (blockchain, store, parent, tx) = chain_near_the_access_list_limit().await;
        let template = |withdrawals| {
            let withdrawals = Some(withdrawals_to_new_accounts(withdrawals));
            make_template(&store, parent.hash(), 12, Some(1), withdrawals)
        };
        let config = store.get_chain_config();

        // Within the limit, the transaction is included.
        let built = blockchain.build_payload(template(0)).expect("build");
        assert_eq!(built.payload.body.transactions, std::slice::from_ref(&tx));
        let bal = built.block_access_list.expect("access list");
        assert!(bal.item_count() > 460);
        validate_block_access_list_size(&built.payload.header, &config, &bal).expect("in limit");

        let build = blockchain.build_payload(template(40));
        assert!(is_access_list_limit_error(&build.map(|_| ())));
        let build = blockchain.build_payload_with_transactions(template(40), vec![tx]);
        assert!(is_access_list_limit_error(&build.map(|_| ())));

        blockchain
            .clone()
            .initiate_payload_build(template(40), 1)
            .await
            .expect("payload job");
        let built = blockchain.get_payload(1).await.expect("payload");
        assert!(built.payload.body.transactions.is_empty());
        let bal = built.block_access_list.expect("access list");
        validate_block_access_list_size(&built.payload.header, &config, &bal).expect("in limit");
    }

    /// The t8n reports a block past the access list limit in full, with the error of the
    /// access list validation as its exception. A state test reports no exception.
    #[tokio::test]
    async fn t8n_reports_a_block_past_the_access_list_limit() {
        let (blockchain, store, parent, tx) = chain_near_the_access_list_limit().await;
        let withdrawals = Some(withdrawals_to_new_accounts(40));
        let template = make_template(&store, parent.hash(), 12, Some(1), withdrawals);
        let (built, rejected, exception) = blockchain
            .build_payload_t8n(template, vec![tx], BTreeMap::new(), false)
            .expect("t8n result");
        assert!(rejected.is_empty());
        assert_eq!(built.payload.body.transactions.len(), 1);
        let bal = built.block_access_list.as_ref().expect("access list");
        let error =
            validate_block_access_list_size(&built.payload.header, &store.get_chain_config(), bal)
                .expect_err("past the limit");
        assert_eq!(exception, Some(error.to_string()));

        // A state test runs no withdrawals and no system calls, so here the transaction
        // goes past the limit alone.
        let (blockchain, store, parent, tx) = chain_past_the_access_list_limit().await;
        let template = make_template(&store, parent.hash(), 12, Some(1), Some(vec![]));
        let (built, rejected, exception) = blockchain
            .build_payload_t8n(template, vec![tx], BTreeMap::new(), true)
            .expect("t8n result");
        assert!(rejected.is_empty());
        assert_eq!(built.payload.body.transactions.len(), 1);
        let bal = built.block_access_list.as_ref().expect("access list");
        validate_block_access_list_size(&built.payload.header, &store.get_chain_config(), bal)
            .expect_err("past the limit");
        assert!(exception.is_none());
    }

    fn add_pool_tx(blockchain: &Blockchain, tx: Transaction, sender: Address) {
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
            .expect("add tx to mempool");
    }

    fn new_test_tracker() -> Arc<tokio::sync::Mutex<PayloadWorkerTracker>> {
        Arc::new(tokio::sync::Mutex::new(PayloadWorkerTracker::default()))
    }

    async fn wait_for_tx_count(blockchain: &Blockchain, payload_id: u64, min_txs: usize) {
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let count = {
                    let guard = blockchain.payloads.lock().await;
                    guard.iter().find_map(|(id, e)| {
                        if *id == payload_id
                            && let PayloadOrTask::Task(t) = e
                        {
                            Some(t.latest.payload.body.transactions.len())
                        } else {
                            None
                        }
                    })
                };
                if count.is_some_and(|n| n >= min_txs) {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
        })
        .await
        .expect("speculative build should publish transactions promptly");
    }

    #[test]
    fn derive_slot_deadline_handles_live_late_overdue_max_u64_and_synthetic_timestamps() {
        let now_mono = tokio::time::Instant::now();
        let now_wall_secs = 1_800_000_000u64;
        let now_wall = UNIX_EPOCH + Duration::from_secs(now_wall_secs);

        // Continuity across `payload_timestamp`: immediately before, at, and immediately
        // after `payload_timestamp` all use the consistent `payload_timestamp + slot_duration`
        // live-slot boundary clamped to `[0, slot_duration]`.
        let just_before = derive_slot_deadline(
            now_mono,
            now_wall - Duration::from_millis(100),
            now_wall_secs,
            L1_SLOT_DURATION,
        );
        assert_eq!(just_before.duration_since(now_mono), L1_SLOT_DURATION);

        let at_start = derive_slot_deadline(now_mono, now_wall, now_wall_secs, L1_SLOT_DURATION);
        assert_eq!(at_start.duration_since(now_mono), L1_SLOT_DURATION);

        let just_after = derive_slot_deadline(
            now_mono,
            now_wall + Duration::from_millis(100),
            now_wall_secs,
            L1_SLOT_DURATION,
        );
        assert_eq!(
            just_after.duration_since(now_mono),
            L1_SLOT_DURATION - Duration::from_millis(100)
        );

        // Normal future L1 FCU (10s ahead of now) -> clamped to L1_SLOT_DURATION (12s).
        let normal = derive_slot_deadline(now_mono, now_wall, now_wall_secs + 10, L1_SLOT_DURATION);
        assert_eq!(normal.duration_since(now_mono), L1_SLOT_DURATION);

        // Live FCU 9s into the slot (3s left until `timestamp + 12s`) -> deadline = now + 3s.
        let late = derive_slot_deadline(now_mono, now_wall, now_wall_secs - 9, L1_SLOT_DURATION);
        assert_eq!(late.duration_since(now_mono), Duration::from_secs(3));

        // Very late live FCU (11.5s into slot, 0.5s left) -> deadline = now + 500ms.
        let very_late = derive_slot_deadline(
            now_mono,
            now_wall + Duration::from_millis(500),
            now_wall_secs - 11,
            L1_SLOT_DURATION,
        );
        assert_eq!(
            very_late.duration_since(now_mono),
            Duration::from_millis(500)
        );

        // Overdue live FCU at or past `timestamp + slot_duration` -> expired (0s).
        let overdue_exact =
            derive_slot_deadline(now_mono, now_wall, now_wall_secs - 12, L1_SLOT_DURATION);
        assert_eq!(overdue_exact.duration_since(now_mono), Duration::ZERO);
        let overdue_past =
            derive_slot_deadline(now_mono, now_wall, now_wall_secs - 30, L1_SLOT_DURATION);
        assert_eq!(overdue_past.duration_since(now_mono), Duration::ZERO);

        // Synthetic historical timestamp (e.g. Hive test with timestamp = 12) -> fallback to +12s.
        let synthetic = derive_slot_deadline(now_mono, now_wall, 12, L1_SLOT_DURATION);
        assert_eq!(synthetic.duration_since(now_mono), L1_SLOT_DURATION);

        // Representable Engine API V4 upper bound (`u64::MAX`) must NOT panic and falls back cleanly.
        let max_ts = derive_slot_deadline(now_mono, now_wall, u64::MAX, L1_SLOT_DURATION);
        assert_eq!(max_ts.duration_since(now_mono), L1_SLOT_DURATION);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn fake_clock_burst_coalescing_late_fcu_and_exact_cutoff() {
        let genesis = load_execution_api_genesis(false, false);
        let chain_id = genesis.config.chain_id;
        let (tx0, sender0) = signed_eip1559_tx(chain_id, 0, 21_000, 10);
        let (blockchain, store, genesis_header) = setup_blockchain(
            genesis,
            &[(sender0, U256::from(10_000_000_000_000_000_000u128))],
        )
        .await;

        let wall_base = 1_800_000_000u64;
        let clock = Arc::new(FakePayloadClock::new(wall_base));
        let tracker = new_test_tracker();
        let spec_calls = Arc::new(AtomicUsize::new(0));
        let spec_calls_hook = Arc::clone(&spec_calls);
        let spec_done = Arc::new(tokio::sync::Notify::new());
        let spec_done_hook = Arc::clone(&spec_done);

        let runtime = PayloadBuildRuntime {
            clock: clock.clone(),
            speculative_permits: Arc::new(Semaphore::new(1)),
            worker_tracker: Arc::clone(&tracker),
            slot_duration: L1_SLOT_DURATION,
            rebuild_interval: SPECULATIVE_REBUILD_INTERVAL,
            admission_margin: SLOT_END_ADMISSION_MARGIN,
            baseline_timeout: INITIAL_BASELINE_BUILD_TIMEOUT,
            initial_hook: None,
            speculative_hook: Some(Arc::new(move |bc, blk, cancel, deadline| {
                spec_calls_hook.fetch_add(1, AtomicOrd::SeqCst);
                let out = bc.build_payload_speculative_with_deadline(blk, cancel, deadline);
                spec_done_hook.notify_one();
                out
            })),
        };

        // Late FCU (9s into the 12s slot -> `timestamp + 12s` is only 3s ahead of wall_now):
        // slot_deadline = +3s and admission_cutoff = +2s. First tx at t=0 runs immediately
        // (0ms delay), burst of 4 more txs within the 1s cooldown coalesces into ONE build at
        // t=+1s, and t=+2s is at exact cutoff and must NOT admit any build.
        let template = make_template(
            &store,
            genesis_header.hash(),
            wall_base - 9,
            None,
            Some(vec![]),
        );
        let payload_id = 101u64;
        blockchain
            .clone()
            .initiate_payload_build_with_runtime(template, payload_id, runtime)
            .await
            .expect("register 101");

        assert_eq!(spec_calls.load(AtomicOrd::SeqCst), 0);

        // First tx triggers the first tx-bearing build immediately at t=0 (sets next_eligible_at = +1s).
        add_pool_tx(&blockchain, tx0, sender0);
        tokio::time::timeout(Duration::from_secs(2), spec_done.notified())
            .await
            .expect("first tx-bearing build should run immediately at t=0");
        assert_eq!(spec_calls.load(AtomicOrd::SeqCst), 1);

        // Burst of 4 more mempool additions within the 1s cooldown must NOT run until t=+1s,
        // and must coalesce into ONE build at t=+1s.
        for nonce in 1..5u64 {
            let (tx, s) = signed_eip1559_tx(chain_id, nonce, 21_000, 10 + nonce);
            add_pool_tx(&blockchain, tx, s);
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert_eq!(spec_calls.load(AtomicOrd::SeqCst), 1);

        // Advance to t = +1s: exactly one coalesced speculative build fires.
        clock.advance(Duration::from_secs(1));
        tokio::time::timeout(Duration::from_secs(2), spec_done.notified())
            .await
            .expect("coalesced build should run at t=+1s");
        assert_eq!(spec_calls.load(AtomicOrd::SeqCst), 2);

        // Add another tx right before exact cutoff (t = +2s): advancing to exact cutoff must
        // NOT admit any job at or after cutoff.
        let (tx_late, s_late) = signed_eip1559_tx(chain_id, 10, 21_000, 100);
        add_pool_tx(&blockchain, tx_late, s_late);
        clock.advance(Duration::from_secs(2));
        tokio::time::timeout(
            Duration::from_secs(2),
            blockchain.wait_for_payload_worker_in(&tracker, payload_id),
        )
        .await
        .expect("worker exits at cutoff");

        assert_eq!(
            spec_calls.load(AtomicOrd::SeqCst),
            2,
            "burst must coalesce into 1 build per 1s tick and exact/post cutoff must admit 0 builds"
        );

        // Very late FCU (11.5s into slot, 0.5s left < 1s margin) admits ZERO speculative builds.
        let spec_calls_late = Arc::new(AtomicUsize::new(0));
        let spec_calls_late_hook = Arc::clone(&spec_calls_late);
        let wall_base_2 = 1_800_001_000u64;
        let clock2 = Arc::new(FakePayloadClock::new(wall_base_2));
        let tracker2 = new_test_tracker();
        let runtime2 = PayloadBuildRuntime {
            clock: clock2.clone(),
            speculative_permits: Arc::new(Semaphore::new(1)),
            worker_tracker: Arc::clone(&tracker2),
            slot_duration: L1_SLOT_DURATION,
            rebuild_interval: SPECULATIVE_REBUILD_INTERVAL,
            admission_margin: SLOT_END_ADMISSION_MARGIN,
            baseline_timeout: INITIAL_BASELINE_BUILD_TIMEOUT,
            initial_hook: None,
            speculative_hook: Some(Arc::new(move |bc, blk, cancel, deadline| {
                spec_calls_late_hook.fetch_add(1, AtomicOrd::SeqCst);
                bc.build_payload_speculative_with_deadline(blk, cancel, deadline)
            })),
        };
        // Advance 500ms so wall_now = wall_base_2 + 0.5s, while payload timestamp = wall_base_2 - 11s
        // (live slot end = wall_base_2 + 1s, remaining = 0.5s < 1s margin).
        clock2.advance(Duration::from_millis(500));
        let template2 = make_template(
            &store,
            genesis_header.hash(),
            wall_base_2 - 11,
            None,
            Some(vec![]),
        );
        blockchain
            .clone()
            .initiate_payload_build_with_runtime(template2, 102, runtime2)
            .await
            .expect("register 102");
        tokio::time::timeout(
            Duration::from_secs(2),
            blockchain.wait_for_payload_worker_in(&tracker2, 102),
        )
        .await
        .expect("very late worker exits cleanly");
        assert_eq!(
            spec_calls_late.load(AtomicOrd::SeqCst),
            0,
            "FCU arriving inside the 1s admission margin must admit zero speculative builds"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn tip_arriving_while_builder_is_busy_triggers_followup_build() {
        let genesis = load_execution_api_genesis(false, false);
        let chain_id = genesis.config.chain_id;
        let (tx0, sender0) = signed_eip1559_tx(chain_id, 0, 21_000, 10);
        let (tx1, sender1) = signed_eip1559_tx(chain_id, 1, 21_000, 20);
        let (blockchain, store, genesis_header) = setup_blockchain(
            genesis,
            &[
                (sender0, U256::from(10_000_000_000_000_000_000u128)),
                (sender1, U256::from(10_000_000_000_000_000_000u128)),
            ],
        )
        .await;

        let wall_base = 1_800_000_000u64;
        let clock = Arc::new(FakePayloadClock::new(wall_base));
        let tracker = new_test_tracker();
        let first_spec_started = Arc::new(tokio::sync::Notify::new());
        let first_spec_started_hook = Arc::clone(&first_spec_started);
        let release_first_spec = Arc::new(Barrier::new(2));
        let release_first_spec_hook = Arc::clone(&release_first_spec);
        let second_spec_done = Arc::new(tokio::sync::Notify::new());
        let second_spec_done_hook = Arc::clone(&second_spec_done);
        let spec_count = Arc::new(AtomicUsize::new(0));
        let spec_count_hook = Arc::clone(&spec_count);

        let runtime = PayloadBuildRuntime {
            clock: clock.clone(),
            speculative_permits: Arc::new(Semaphore::new(1)),
            worker_tracker: Arc::clone(&tracker),
            slot_duration: L1_SLOT_DURATION,
            rebuild_interval: SPECULATIVE_REBUILD_INTERVAL,
            admission_margin: SLOT_END_ADMISSION_MARGIN,
            baseline_timeout: INITIAL_BASELINE_BUILD_TIMEOUT,
            initial_hook: None,
            speculative_hook: Some(Arc::new(move |bc, blk, cancel, deadline| {
                let n = spec_count_hook.fetch_add(1, AtomicOrd::SeqCst);
                if n == 0 {
                    first_spec_started_hook.notify_one();
                    release_first_spec_hook.wait();
                }
                let out = bc.build_payload_speculative_with_deadline(blk, cancel, deadline);
                if n == 1 {
                    second_spec_done_hook.notify_one();
                }
                out
            })),
        };

        let template = make_template(
            &store,
            genesis_header.hash(),
            wall_base + 12,
            None,
            Some(vec![]),
        );
        blockchain
            .clone()
            .initiate_payload_build_with_runtime(template, 201, runtime)
            .await
            .expect("register 201");

        // Trigger first speculative build immediately at t=0.
        add_pool_tx(&blockchain, tx0, sender0);
        tokio::time::timeout(Duration::from_secs(2), first_spec_started.notified())
            .await
            .expect("first speculative build started");

        // While first speculative build is busy, a new tip arrives in the mempool!
        add_pool_tx(&blockchain, tx1, sender1);
        release_first_spec.wait();

        // Advance to next eligible tick (t=+1s): follow-up build must pick up `tx1`.
        clock.advance(Duration::from_secs(1));
        tokio::time::timeout(Duration::from_secs(2), second_spec_done.notified())
            .await
            .expect("second speculative build completed");

        assert_eq!(spec_count.load(AtomicOrd::SeqCst), 2);
        let res = blockchain.get_payload(201).await.expect("get_payload");
        assert!(
            !res.payload.body.transactions.is_empty(),
            "follow-up build should include transactions"
        );
        blockchain.wait_for_payload_worker_in(&tracker, 201).await;
    }

    #[tokio::test]
    async fn duplicate_fcu_reuses_entry_without_spawning_duplicate_build() {
        let genesis = load_execution_api_genesis(false, false);
        let (blockchain, store, genesis_header) = setup_blockchain(genesis, &[]).await;

        let tracker = new_test_tracker();
        let init_calls = Arc::new(AtomicUsize::new(0));
        let init_calls_hook = Arc::clone(&init_calls);
        let runtime = PayloadBuildRuntime {
            clock: Arc::new(SystemPayloadClock),
            speculative_permits: Arc::new(Semaphore::new(1)),
            worker_tracker: Arc::clone(&tracker),
            slot_duration: L1_SLOT_DURATION,
            rebuild_interval: SPECULATIVE_REBUILD_INTERVAL,
            admission_margin: SLOT_END_ADMISSION_MARGIN,
            baseline_timeout: INITIAL_BASELINE_BUILD_TIMEOUT,
            initial_hook: Some(Arc::new(move |bc, blk, cancel| {
                init_calls_hook.fetch_add(1, AtomicOrd::SeqCst);
                bc.build_empty_payload_cancellable(blk, cancel)
            })),
            speculative_hook: None,
        };

        let template = make_template(&store, genesis_header.hash(), 100, None, Some(vec![]));
        blockchain
            .clone()
            .initiate_payload_build_with_runtime(template.clone(), 301, runtime.clone())
            .await
            .expect("first register");
        // Repeated FCU with identical attributes/payload_id must reuse the existing entry.
        blockchain
            .clone()
            .initiate_payload_build_with_runtime(template, 301, runtime)
            .await
            .expect("duplicate register");

        let res = blockchain.get_payload(301).await.expect("get_payload");
        blockchain.wait_for_payload_worker_in(&tracker, 301).await;
        assert_eq!(res.payload.header.parent_hash, genesis_header.hash());
        assert_eq!(
            init_calls.load(AtomicOrd::SeqCst),
            1,
            "duplicate payload_id must not spawn a second build"
        );
    }

    #[tokio::test]
    async fn canonical_head_transition_cancels_superseded_but_retains_candidate_and_same_head_peers()
     {
        let genesis = load_execution_api_genesis(false, false);
        let (blockchain, store, genesis_header) = setup_blockchain(genesis, &[]).await;

        let tracker = new_test_tracker();
        let runtime = PayloadBuildRuntime {
            clock: Arc::new(SystemPayloadClock),
            speculative_permits: Arc::new(Semaphore::new(1)),
            worker_tracker: Arc::clone(&tracker),
            slot_duration: L1_SLOT_DURATION,
            rebuild_interval: SPECULATIVE_REBUILD_INTERVAL,
            admission_margin: SLOT_END_ADMISSION_MARGIN,
            baseline_timeout: INITIAL_BASELINE_BUILD_TIMEOUT,
            initial_hook: None,
            speculative_hook: None,
        };

        // Register two distinct attribute sets (payload_id 401 and 402) on the same head.
        let t1 = make_template(&store, genesis_header.hash(), 100, None, Some(vec![]));
        let t2 = make_template(&store, genesis_header.hash(), 112, None, Some(vec![]));
        blockchain
            .clone()
            .initiate_payload_build_with_runtime(t1, 401, runtime.clone())
            .await
            .expect("401");
        blockchain
            .clone()
            .initiate_payload_build_with_runtime(t2, 402, runtime.clone())
            .await
            .expect("402");

        // Reconciling when canonical head is still genesis does NOT cancel either build.
        blockchain.cancel_superseded_payload_builds().await;
        {
            let guard = blockchain.payloads.lock().await;
            for (_, entry) in guard.iter() {
                if let PayloadOrTask::Task(task) = entry {
                    assert!(!task.cancel.is_cancelled());
                }
            }
        }

        // Advance committed canonical head to block 1: reconciling cancels both superseded
        // speculative loops while retaining both IDs and finalized candidates, AND a
        // newly registered build on block 1 is NOT cancelled by a subsequent reconciliation.
        let b1_tpl = make_template(&store, genesis_header.hash(), 12, None, Some(vec![]));
        let b1 = blockchain.build_empty_payload(b1_tpl).expect("build b1");
        blockchain
            .add_block_pipeline(b1.payload.clone(), None)
            .expect("import b1");
        store
            .forkchoice_update(
                Vec::new(),
                b1.payload.header.number,
                b1.payload.hash(),
                None,
                None,
            )
            .await
            .expect("commit b1");

        let t3 = make_template(&store, b1.payload.hash(), 24, None, Some(vec![]));
        blockchain
            .clone()
            .initiate_payload_build_with_runtime(t3, 403, runtime)
            .await
            .expect("403");

        blockchain.cancel_superseded_payload_builds().await;
        blockchain.wait_for_payload_worker_in(&tracker, 401).await;
        blockchain.wait_for_payload_worker_in(&tracker, 402).await;

        {
            let guard = blockchain.payloads.lock().await;
            let t403 = guard
                .iter()
                .find_map(|(id, e)| {
                    if *id == 403
                        && let PayloadOrTask::Task(t) = e
                    {
                        Some(t)
                    } else {
                        None
                    }
                })
                .expect("403 present");
            assert!(
                !t403.cancel.is_cancelled(),
                "reconciliation sweep must never cancel builder targeting current canonical head"
            );
        }

        let p1 = blockchain.get_payload(401).await.expect("401 retained");
        let p2 = blockchain.get_payload(402).await.expect("402 retained");
        let p3 = blockchain.get_payload(403).await.expect("403 retained");
        blockchain.wait_for_payload_worker_in(&tracker, 403).await;
        assert_eq!(p1.payload.header.timestamp, 100);
        assert_eq!(p2.payload.header.timestamp, 112);
        assert_eq!(p3.payload.header.timestamp, 24);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn eviction_cancels_old_worker_and_entry_id_guards_recreated_payload_id() {
        let genesis = load_execution_api_genesis(false, false);
        let chain_id = genesis.config.chain_id;
        let (tx0, sender0) = signed_eip1559_tx(chain_id, 0, 21_000, 10);
        let (blockchain, store, genesis_header) = setup_blockchain(
            genesis,
            &[(sender0, U256::from(10_000_000_000_000_000_000u128))],
        )
        .await;

        let tracker = new_test_tracker();
        let old_started = Arc::new(tokio::sync::Notify::new());
        let old_started_hook = Arc::clone(&old_started);
        let release_old = Arc::new(Barrier::new(2));
        let release_old_hook = Arc::clone(&release_old);

        let old_runtime = PayloadBuildRuntime {
            clock: Arc::new(SystemPayloadClock),
            speculative_permits: Arc::new(Semaphore::new(1)),
            worker_tracker: Arc::clone(&tracker),
            slot_duration: L1_SLOT_DURATION,
            rebuild_interval: SPECULATIVE_REBUILD_INTERVAL,
            admission_margin: SLOT_END_ADMISSION_MARGIN,
            baseline_timeout: INITIAL_BASELINE_BUILD_TIMEOUT,
            initial_hook: None,
            speculative_hook: Some(Arc::new(move |bc, mut blk, _cancel, _deadline| {
                old_started_hook.notify_one();
                release_old_hook.wait();
                blk.header.extra_data = Bytes::from_static(b"stale-old-worker");
                let built = bc.build_empty_payload(blk)?;
                Ok(SpeculativeBuildOutcome::Built(Box::new(built)))
            })),
        };

        let t_old = make_template(&store, genesis_header.hash(), 100, None, Some(vec![]));
        blockchain
            .clone()
            .initiate_payload_build_with_runtime(t_old, 1, old_runtime)
            .await
            .expect("register old 1");
        add_pool_tx(&blockchain, tx0, sender0);
        tokio::time::timeout(Duration::from_secs(2), old_started.notified())
            .await
            .expect("stale worker started");

        // Evict payload_id=1 by inserting MAX_PAYLOADS newer entries.
        let fast_runtime = PayloadBuildRuntime {
            clock: Arc::new(SystemPayloadClock),
            speculative_permits: Arc::new(Semaphore::new(1)),
            worker_tracker: Arc::clone(&tracker),
            slot_duration: L1_SLOT_DURATION,
            rebuild_interval: SPECULATIVE_REBUILD_INTERVAL,
            admission_margin: SLOT_END_ADMISSION_MARGIN,
            baseline_timeout: INITIAL_BASELINE_BUILD_TIMEOUT,
            initial_hook: None,
            speculative_hook: Some(Arc::new(|_bc, _blk, _cancel, _deadline| {
                Ok(SpeculativeBuildOutcome::Cancelled)
            })),
        };
        for id in 2..=(MAX_PAYLOADS as u64 + 1) {
            let t = make_template(&store, genesis_header.hash(), 100 + id, None, Some(vec![]));
            blockchain
                .clone()
                .initiate_payload_build_with_runtime(t, id, fast_runtime.clone())
                .await
                .expect("register filler");
        }

        // Re-register payload_id=1 with fresh extra_data.
        let mut t_new = make_template(&store, genesis_header.hash(), 500, None, Some(vec![]));
        t_new.header.extra_data = Bytes::from_static(b"fresh-new-worker");
        blockchain
            .clone()
            .initiate_payload_build_with_runtime(t_new, 1, fast_runtime)
            .await
            .expect("re-register 1");

        // Release the stale evicted worker BEFORE freezing the fresh payload_id=1 so
        // `entry_id` (not `frozen`) is what blocks the stale overwrite!
        release_old.wait();
        tokio::time::sleep(Duration::from_millis(30)).await;

        let after = blockchain
            .get_payload(1)
            .await
            .expect("payload after stale exit");
        assert_eq!(
            after.payload.header.extra_data,
            Bytes::from_static(b"fresh-new-worker")
        );
        assert_eq!(after.payload.header.timestamp, 500);
        assert!(
            blockchain
                .cancel_and_drain_payload_builds_with_tracker(&tracker, Duration::from_secs(2))
                .await
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn immediate_get_payload_returns_empty_baseline_while_background_build_is_stalled() {
        let genesis = load_execution_api_genesis(false, false);
        let chain_id = genesis.config.chain_id;
        let (tx0, sender0) = signed_eip1559_tx(chain_id, 0, 21_000, 10);
        let (blockchain, store, genesis_header) = setup_blockchain(
            genesis,
            &[(sender0, U256::from(10_000_000_000_000_000_000u128))],
        )
        .await;

        let tracker = new_test_tracker();
        let spec_permits = Arc::new(Semaphore::new(1));
        let spec_entered = Arc::new(tokio::sync::Notify::new());
        let spec_entered_hook = Arc::clone(&spec_entered);
        let release_spec = Arc::new(Barrier::new(2));
        let release_spec_hook = Arc::clone(&release_spec);
        let saw_cancel = Arc::new(AtomicBool::new(false));
        let saw_cancel_hook = Arc::clone(&saw_cancel);

        let runtime = PayloadBuildRuntime {
            clock: Arc::new(SystemPayloadClock),
            speculative_permits: Arc::clone(&spec_permits),
            worker_tracker: Arc::clone(&tracker),
            slot_duration: L1_SLOT_DURATION,
            rebuild_interval: Duration::from_millis(10),
            admission_margin: SLOT_END_ADMISSION_MARGIN,
            baseline_timeout: INITIAL_BASELINE_BUILD_TIMEOUT,
            initial_hook: None,
            speculative_hook: Some(Arc::new(move |_bc, _blk, cancel, _deadline| {
                spec_entered_hook.notify_one();
                release_spec_hook.wait();
                saw_cancel_hook.store(cancel.is_cancelled(), AtomicOrd::SeqCst);
                Ok(SpeculativeBuildOutcome::Cancelled)
            })),
        };

        let template = make_template(&store, genesis_header.hash(), 100, None, Some(vec![]));
        blockchain
            .clone()
            .initiate_payload_build_with_runtime(template, 601, runtime)
            .await
            .expect("register 601");

        // Trigger the background speculative build and wait until it stalls on the barrier.
        add_pool_tx(&blockchain, tx0, sender0);
        tokio::time::timeout(Duration::from_secs(2), spec_entered.notified())
            .await
            .expect("background tx-bearing build entered");
        assert_eq!(spec_permits.available_permits(), 0);

        // Two concurrent immediate `get_payload` calls must return IMMEDIATELY with the same
        // valid finalized empty baseline WITHOUT waiting for the stalled background build.
        let (r1, r2) = tokio::time::timeout(Duration::from_millis(200), async {
            tokio::join!(blockchain.get_payload(601), blockchain.get_payload(601))
        })
        .await
        .expect("get_payload must not wait for stalled background build");
        let p1 = r1.expect("r1");
        let p2 = r2.expect("r2");
        assert_eq!(p1.payload.header.hash(), p2.payload.header.hash());
        assert!(p1.payload.body.transactions.is_empty());
        // The returned empty baseline must be a fully finalized, importable block.
        blockchain
            .add_block_pipeline(
                p1.payload.clone(),
                p1.block_access_list.clone().map(Arc::new),
            )
            .expect("immediate empty baseline must import cleanly");

        // Permit MUST remain charged until the blocking speculative job actually exits.
        assert_eq!(spec_permits.available_permits(), 0);
        release_spec.wait();
        blockchain.wait_for_payload_worker_in(&tracker, 601).await;
        assert!(saw_cancel.load(AtomicOrd::SeqCst));
        assert_eq!(spec_permits.available_permits(), 1);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn dev_fcu_at_current_second_accepts_late_tx_while_preserving_immediate_get_payload() {
        let genesis = load_execution_api_genesis(false, false);
        let chain_id = genesis.config.chain_id;
        let (tx0, sender0) = signed_eip1559_tx(chain_id, 0, 21_000, 10);
        let tx0_hash = tx0.hash(&NativeCrypto);
        let (blockchain, store, genesis_header) = setup_blockchain(
            genesis,
            &[(sender0, U256::from(10_000_000_000_000_000_000u128))],
        )
        .await;

        let wall_base = 1_800_000_000u64;
        let clock = Arc::new(FakePayloadClock::new(wall_base));
        let tracker = new_test_tracker();
        let runtime = PayloadBuildRuntime {
            clock: clock.clone(),
            speculative_permits: Arc::new(Semaphore::new(1)),
            worker_tracker: Arc::clone(&tracker),
            slot_duration: L1_SLOT_DURATION,
            rebuild_interval: SPECULATIVE_REBUILD_INTERVAL,
            admission_margin: SLOT_END_ADMISSION_MARGIN,
            baseline_timeout: INITIAL_BASELINE_BUILD_TIMEOUT,
            initial_hook: None,
            speculative_hook: None,
        };

        // Mimic `dev/block_producer.rs`: FCU timestamp = floor(now), wall clock is 300ms into second.
        clock.advance(Duration::from_millis(300));
        let template = make_template(&store, genesis_header.hash(), wall_base, None, Some(vec![]));
        blockchain
            .clone()
            .initiate_payload_build_with_runtime(template, 610, runtime)
            .await
            .expect("register 610");

        // A transaction arrives during the dev producer's wait window after FCU.
        add_pool_tx(&blockchain, tx0, sender0);
        wait_for_tx_count(&blockchain, 610, 1).await;

        let res = tokio::time::timeout(Duration::from_millis(200), blockchain.get_payload(610))
            .await
            .expect("immediate retrieval")
            .expect("valid payload");
        assert!(
            res.payload
                .body
                .transactions
                .iter()
                .any(|tx| tx.hash(&NativeCrypto) == tx0_hash),
            "late tx arriving after current-second FCU must be included"
        );
        blockchain.wait_for_payload_worker_in(&tracker, 610).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn speculative_error_and_panic_keep_valid_candidate_and_release_permit() {
        let genesis = load_execution_api_genesis(false, false);
        let chain_id = genesis.config.chain_id;
        let (tx0, sender0) = signed_eip1559_tx(chain_id, 0, 21_000, 10);
        let (tx1, sender1) = signed_eip1559_tx(chain_id, 1, 21_000, 20);
        let (blockchain, store, genesis_header) = setup_blockchain(
            genesis,
            &[
                (sender0, U256::from(10_000_000_000_000_000_000u128)),
                (sender1, U256::from(10_000_000_000_000_000_000u128)),
            ],
        )
        .await;

        let tracker = new_test_tracker();
        let spec_permits = Arc::new(Semaphore::new(1));
        let attempt = Arc::new(AtomicUsize::new(0));
        let attempt_hook = Arc::clone(&attempt);
        let first_done = Arc::new(tokio::sync::Notify::new());
        let first_done_hook = Arc::clone(&first_done);
        let second_done = Arc::new(tokio::sync::Notify::new());
        let second_done_hook = Arc::clone(&second_done);

        let runtime = PayloadBuildRuntime {
            clock: Arc::new(SystemPayloadClock),
            speculative_permits: Arc::clone(&spec_permits),
            worker_tracker: Arc::clone(&tracker),
            slot_duration: L1_SLOT_DURATION,
            rebuild_interval: Duration::from_millis(10),
            admission_margin: SLOT_END_ADMISSION_MARGIN,
            baseline_timeout: INITIAL_BASELINE_BUILD_TIMEOUT,
            initial_hook: None,
            speculative_hook: Some(Arc::new(move |_bc, _blk, _cancel, _deadline| {
                let n = attempt_hook.fetch_add(1, AtomicOrd::SeqCst);
                if n == 0 {
                    first_done_hook.notify_one();
                    Err(ChainError::Custom("injected speculative error".into()))
                } else {
                    second_done_hook.notify_one();
                    panic!("injected speculative panic");
                }
            })),
        };

        let template = make_template(&store, genesis_header.hash(), 100, None, Some(vec![]));
        blockchain
            .clone()
            .initiate_payload_build_with_runtime(template, 701, runtime)
            .await
            .expect("register 701");

        add_pool_tx(&blockchain, tx0, sender0);
        tokio::time::timeout(Duration::from_secs(2), first_done.notified())
            .await
            .expect("error attempt ran");

        add_pool_tx(&blockchain, tx1, sender1);
        tokio::time::timeout(Duration::from_secs(2), second_done.notified())
            .await
            .expect("panic attempt ran");

        tokio::time::timeout(Duration::from_secs(2), async {
            while spec_permits.available_permits() == 0 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("permit released after panic");

        // Valid baseline candidate must still be returned intact!
        let valid = blockchain
            .get_payload(701)
            .await
            .expect("valid baseline candidate must survive speculative error and panic");
        assert_eq!(valid.payload.header.parent_hash, genesis_header.hash());
        blockchain.wait_for_payload_worker_in(&tracker, 701).await;
        assert_eq!(spec_permits.available_permits(), 1);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn node_wide_speculative_cap_serializes_speculation_without_blocking_initial_candidate() {
        let genesis = load_execution_api_genesis(false, false);
        let chain_id = genesis.config.chain_id;
        let (tx0, sender0) = signed_eip1559_tx(chain_id, 0, 21_000, 10);
        let (blockchain, store, genesis_header) = setup_blockchain(
            genesis,
            &[(sender0, U256::from(10_000_000_000_000_000_000u128))],
        )
        .await;

        let tracker = new_test_tracker();
        let shared_permits = Arc::new(Semaphore::new(1));
        let active_spec = Arc::new(AtomicUsize::new(0));
        let high_water = Arc::new(AtomicUsize::new(0));
        let spec1_started = Arc::new(tokio::sync::Notify::new());
        let spec1_started_hook = Arc::clone(&spec1_started);
        let release_spec1 = Arc::new(Barrier::new(2));
        let release_spec1_hook = Arc::clone(&release_spec1);
        let spec2_done = Arc::new(tokio::sync::Notify::new());
        let spec2_done_hook = Arc::clone(&spec2_done);

        let active_1 = Arc::clone(&active_spec);
        let hw_1 = Arc::clone(&high_water);
        let spec1_blocked_once = Arc::new(AtomicBool::new(false));
        let runtime1 = PayloadBuildRuntime {
            clock: Arc::new(SystemPayloadClock),
            speculative_permits: Arc::clone(&shared_permits),
            worker_tracker: Arc::clone(&tracker),
            slot_duration: L1_SLOT_DURATION,
            rebuild_interval: Duration::from_millis(10),
            admission_margin: SLOT_END_ADMISSION_MARGIN,
            baseline_timeout: INITIAL_BASELINE_BUILD_TIMEOUT,
            initial_hook: None,
            speculative_hook: Some(Arc::new(move |bc, blk, cancel, deadline| {
                let cur = active_1.fetch_add(1, AtomicOrd::SeqCst) + 1;
                hw_1.fetch_max(cur, AtomicOrd::SeqCst);
                if !spec1_blocked_once.swap(true, AtomicOrd::SeqCst) {
                    spec1_started_hook.notify_one();
                    release_spec1_hook.wait();
                }
                let out = bc.build_payload_speculative_with_deadline(blk, cancel, deadline);
                active_1.fetch_sub(1, AtomicOrd::SeqCst);
                out
            })),
        };

        let active_2 = Arc::clone(&active_spec);
        let hw_2 = Arc::clone(&high_water);
        let runtime2 = PayloadBuildRuntime {
            clock: Arc::new(SystemPayloadClock),
            speculative_permits: Arc::clone(&shared_permits),
            worker_tracker: Arc::clone(&tracker),
            slot_duration: L1_SLOT_DURATION,
            rebuild_interval: Duration::from_millis(10),
            admission_margin: SLOT_END_ADMISSION_MARGIN,
            baseline_timeout: INITIAL_BASELINE_BUILD_TIMEOUT,
            initial_hook: None,
            speculative_hook: Some(Arc::new(move |bc, blk, cancel, deadline| {
                let cur = active_2.fetch_add(1, AtomicOrd::SeqCst) + 1;
                hw_2.fetch_max(cur, AtomicOrd::SeqCst);
                let out = bc.build_payload_speculative_with_deadline(blk, cancel, deadline);
                active_2.fetch_sub(1, AtomicOrd::SeqCst);
                spec2_done_hook.notify_one();
                out
            })),
        };

        let t1 = make_template(&store, genesis_header.hash(), 100, None, Some(vec![]));
        blockchain
            .clone()
            .initiate_payload_build_with_runtime(t1, 801, runtime1)
            .await
            .expect("register 801");

        add_pool_tx(&blockchain, tx0, sender0);
        tokio::time::timeout(Duration::from_secs(2), spec1_started.notified())
            .await
            .expect("payload 1 speculative job entered");
        assert_eq!(shared_permits.available_permits(), 0);

        // While payload 1 holds the single speculative permit, payload 2's initial baseline
        // MUST publish immediately on its separate admission path!
        let t2 = make_template(&store, genesis_header.hash(), 112, None, Some(vec![]));
        tokio::time::timeout(
            Duration::from_secs(2),
            blockchain
                .clone()
                .initiate_payload_build_with_runtime(t2, 802, runtime2),
        )
        .await
        .expect("payload 2 initial baseline must not be blocked by payload 1 speculation")
        .expect("register 802");

        // Trigger a speculative rebuild for payload 2 too; it must wait until payload 1 exits.
        let (tx1, sender1) = signed_eip1559_tx(chain_id, 1, 21_000, 15);
        add_pool_tx(&blockchain, tx1, sender1);
        tokio::time::sleep(Duration::from_millis(30)).await;
        assert_eq!(high_water.load(AtomicOrd::SeqCst), 1);

        // Release payload 1's blocking speculative job so payload 2 can run.
        release_spec1.wait();
        tokio::time::timeout(Duration::from_secs(2), spec2_done.notified())
            .await
            .expect("payload 2 speculative job ran after payload 1 exited");

        let _ = blockchain.get_payload(801).await.expect("801");
        let _ = blockchain.get_payload(802).await.expect("802");
        blockchain.wait_for_payload_worker_in(&tracker, 801).await;
        blockchain.wait_for_payload_worker_in(&tracker, 802).await;

        assert_eq!(
            high_water.load(AtomicOrd::SeqCst),
            1,
            "at most 1 speculative blocking build may run node-wide at a time"
        );
        assert_eq!(shared_permits.available_permits(), 1);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn speculative_build_never_evicts_invalid_tx_from_mempool() {
        let genesis = load_execution_api_genesis(false, false);
        let chain_id = genesis.config.chain_id;
        // Intrinsic gas 1_000 < 21_000 -> deterministically invalid; speculative builds must
        // skip it locally without mutating the shared mempool (canonical-head maintenance owns
        // pool eviction, and speculative publication must stay a pure O(1) candidate swap).
        let (doomed_tx, sender) = signed_eip1559_tx(chain_id, 0, 1_000, 10);
        let doomed_hash = doomed_tx.hash(&NativeCrypto);
        let (blockchain, store, genesis_header) = setup_blockchain(
            genesis,
            &[(sender, U256::from(10_000_000_000_000_000_000u128))],
        )
        .await;

        let tracker = new_test_tracker();
        let spec_done = Arc::new(tokio::sync::Notify::new());
        let spec_done_hook = Arc::clone(&spec_done);
        let runtime = PayloadBuildRuntime {
            clock: Arc::new(SystemPayloadClock),
            speculative_permits: Arc::new(Semaphore::new(1)),
            worker_tracker: Arc::clone(&tracker),
            slot_duration: L1_SLOT_DURATION,
            rebuild_interval: SPECULATIVE_REBUILD_INTERVAL,
            admission_margin: SLOT_END_ADMISSION_MARGIN,
            baseline_timeout: INITIAL_BASELINE_BUILD_TIMEOUT,
            initial_hook: None,
            speculative_hook: Some(Arc::new(move |bc, blk, cancel, deadline| {
                let res = bc.build_payload_speculative_with_deadline(blk, cancel, deadline);
                spec_done_hook.notify_one();
                res
            })),
        };

        let template = make_template(&store, genesis_header.hash(), 100, None, Some(vec![]));
        blockchain
            .clone()
            .initiate_payload_build_with_runtime(template, 850, runtime)
            .await
            .expect("register 850");
        add_pool_tx(&blockchain, doomed_tx, sender);
        assert!(
            blockchain
                .mempool
                .contains_tx(doomed_hash)
                .expect("contains")
        );
        tokio::time::timeout(Duration::from_secs(2), spec_done.notified())
            .await
            .expect("speculative build completed");

        let res = blockchain.get_payload(850).await.expect("get_payload");
        assert!(res.payload.body.transactions.is_empty());
        blockchain.wait_for_payload_worker_in(&tracker, 850).await;

        assert!(
            blockchain
                .mempool
                .contains_tx(doomed_hash)
                .expect("contains"),
            "speculative payload builds must never evict transactions from the shared mempool"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn sync_driven_canonical_head_advance_supersedes_active_and_late_registered_builders() {
        let genesis = load_execution_api_genesis(false, false);
        let chain_id = genesis.config.chain_id;
        let (tx0, sender0) = signed_eip1559_tx(chain_id, 0, 21_000, 10);
        let (blockchain, store, genesis_header) = setup_blockchain(
            genesis,
            &[(sender0, U256::from(10_000_000_000_000_000_000u128))],
        )
        .await;

        let tracker = new_test_tracker();
        let spec_calls = Arc::new(AtomicUsize::new(0));
        let spec_calls_hook = Arc::clone(&spec_calls);
        let runtime = PayloadBuildRuntime {
            clock: Arc::new(SystemPayloadClock),
            speculative_permits: Arc::new(Semaphore::new(1)),
            worker_tracker: Arc::clone(&tracker),
            slot_duration: L1_SLOT_DURATION,
            rebuild_interval: Duration::from_millis(10),
            admission_margin: SLOT_END_ADMISSION_MARGIN,
            baseline_timeout: INITIAL_BASELINE_BUILD_TIMEOUT,
            initial_hook: None,
            speculative_hook: Some(Arc::new(move |bc, blk, cancel, deadline| {
                spec_calls_hook.fetch_add(1, AtomicOrd::SeqCst);
                bc.build_payload_speculative_with_deadline(blk, cancel, deadline)
            })),
        };

        let tpl = make_template(&store, genesis_header.hash(), 100, None, Some(vec![]));
        blockchain
            .clone()
            .initiate_payload_build_with_runtime(tpl.clone(), 860, runtime.clone())
            .await
            .expect("register 860");

        // Advance the canonical head directly through storage (simulating full sync) WITHOUT
        // calling `cancel_superseded_payload_builds`.
        let block1 = make_template(&store, genesis_header.hash(), 12, None, Some(vec![]));
        let built1 = blockchain
            .build_empty_payload(block1)
            .expect("build block 1");
        blockchain
            .add_block_pipeline(built1.payload.clone(), None)
            .expect("import block 1");
        store
            .forkchoice_update(
                Vec::new(),
                built1.payload.header.number,
                built1.payload.hash(),
                None,
                None,
            )
            .await
            .expect("commit canonical head");

        // 1. Existing worker (860) observes committed head mismatch and exits with 0 builds.
        add_pool_tx(&blockchain, tx0, sender0);
        tokio::time::timeout(
            Duration::from_secs(2),
            blockchain.wait_for_payload_worker_in(&tracker, 860),
        )
        .await
        .expect("superseded worker should exit on committed head mismatch");
        assert_eq!(spec_calls.load(AtomicOrd::SeqCst), 0);

        // 2. Late registration targeting the already-superseded parent (genesis) AFTER full sync
        // committed block 1: baseline is registered so `get_payload` works, but ZERO speculative
        // rebuilds are spawned for the stale parent!
        blockchain
            .clone()
            .initiate_payload_build_with_runtime(tpl, 861, runtime)
            .await
            .expect("baseline still registers for stale parent");
        tokio::time::sleep(Duration::from_millis(30)).await;
        assert_eq!(
            spec_calls.load(AtomicOrd::SeqCst),
            0,
            "late registration for superseded parent must not spawn speculative rebuilds"
        );
        let stale_baseline = blockchain
            .get_payload(861)
            .await
            .expect("baseline still retrievable");
        assert!(stale_baseline.payload.body.transactions.is_empty());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn baseline_error_panic_timeout_and_dropped_fcu_are_bounded_and_tracked() {
        let genesis = load_execution_api_genesis(false, false);
        let (blockchain, store, genesis_header) = setup_blockchain(genesis, &[]).await;
        let tpl = make_template(&store, genesis_header.hash(), 100, None, Some(vec![]));

        // 1. Baseline error returns Err and does NOT register payload_id.
        let tracker_err = new_test_tracker();
        let rt_err = PayloadBuildRuntime {
            clock: Arc::new(SystemPayloadClock),
            speculative_permits: Arc::new(Semaphore::new(1)),
            worker_tracker: Arc::clone(&tracker_err),
            slot_duration: L1_SLOT_DURATION,
            rebuild_interval: SPECULATIVE_REBUILD_INTERVAL,
            admission_margin: SLOT_END_ADMISSION_MARGIN,
            baseline_timeout: INITIAL_BASELINE_BUILD_TIMEOUT,
            initial_hook: Some(Arc::new(|_bc, _blk, _cancel| {
                Err(ChainError::Custom("injected baseline error".into()))
            })),
            speculative_hook: None,
        };
        assert!(
            blockchain
                .clone()
                .initiate_payload_build_with_runtime(tpl.clone(), 880, rt_err)
                .await
                .is_err()
        );
        assert!(matches!(
            blockchain.get_payload(880).await,
            Err(ChainError::UnknownPayload)
        ));

        // 2. Baseline panic returns Err and does NOT register payload_id.
        let tracker_panic = new_test_tracker();
        let rt_panic = PayloadBuildRuntime {
            clock: Arc::new(SystemPayloadClock),
            speculative_permits: Arc::new(Semaphore::new(1)),
            worker_tracker: Arc::clone(&tracker_panic),
            slot_duration: L1_SLOT_DURATION,
            rebuild_interval: SPECULATIVE_REBUILD_INTERVAL,
            admission_margin: SLOT_END_ADMISSION_MARGIN,
            baseline_timeout: INITIAL_BASELINE_BUILD_TIMEOUT,
            initial_hook: Some(Arc::new(|_bc, _blk, _cancel| {
                panic!("injected baseline panic")
            })),
            speculative_hook: None,
        };
        assert!(
            blockchain
                .clone()
                .initiate_payload_build_with_runtime(tpl.clone(), 881, rt_panic)
                .await
                .is_err()
        );
        assert!(matches!(
            blockchain.get_payload(881).await,
            Err(ChainError::UnknownPayload)
        ));

        // 3. Stalled baseline times out promptly under `baseline_timeout`, cancels its token,
        // does NOT register payload_id, and stays tracked until it exits on drain.
        let tracker_to = new_test_tracker();
        let to_started = Arc::new(tokio::sync::Notify::new());
        let to_started_hook = Arc::clone(&to_started);
        let to_saw_cancel = Arc::new(AtomicBool::new(false));
        let to_saw_cancel_hook = Arc::clone(&to_saw_cancel);
        let release_to = Arc::new(Barrier::new(2));
        let release_to_hook = Arc::clone(&release_to);
        let rt_to = PayloadBuildRuntime {
            clock: Arc::new(SystemPayloadClock),
            speculative_permits: Arc::new(Semaphore::new(1)),
            worker_tracker: Arc::clone(&tracker_to),
            slot_duration: L1_SLOT_DURATION,
            rebuild_interval: SPECULATIVE_REBUILD_INTERVAL,
            admission_margin: SLOT_END_ADMISSION_MARGIN,
            baseline_timeout: Duration::from_millis(50),
            initial_hook: Some(Arc::new(move |_bc, _blk, cancel| {
                to_started_hook.notify_one();
                release_to_hook.wait();
                to_saw_cancel_hook.store(cancel.is_cancelled(), AtomicOrd::SeqCst);
                Ok(SpeculativeBuildOutcome::Cancelled)
            })),
            speculative_hook: None,
        };
        let to_res = blockchain
            .clone()
            .initiate_payload_build_with_runtime(tpl.clone(), 882, rt_to)
            .await;
        assert!(to_res.is_err(), "stalled baseline must time out with Err");
        assert!(matches!(
            blockchain.get_payload(882).await,
            Err(ChainError::UnknownPayload)
        ));
        // Drain with a short timeout while barrier is still held -> returns false and keeps
        // worker tracked (never detached!).
        assert!(
            !blockchain
                .cancel_and_drain_payload_builds_with_tracker(
                    &tracker_to,
                    Duration::from_millis(20)
                )
                .await,
            "drain timeout must return false when worker outlasts budget"
        );
        assert_eq!(
            tracker_to.lock().await.workers.len(),
            1,
            "timed-out worker must remain tracked rather than detached"
        );
        release_to.wait();
        assert!(
            blockchain
                .cancel_and_drain_payload_builds_with_tracker(&tracker_to, Duration::from_secs(2))
                .await,
            "subsequent drain must observe worker exit cleanly"
        );
        assert!(to_saw_cancel.load(AtomicOrd::SeqCst));

        // 4. Dropped FCU future mid-baseline cancels baseline token AND keeps baseline tracked
        // for shutdown drain!
        let tracker_drop = new_test_tracker();
        let drop_started = Arc::new(tokio::sync::Notify::new());
        let drop_started_hook = Arc::clone(&drop_started);
        let drop_exited = Arc::new(AtomicBool::new(false));
        let drop_exited_hook = Arc::clone(&drop_exited);
        let rt_drop = PayloadBuildRuntime {
            clock: Arc::new(SystemPayloadClock),
            speculative_permits: Arc::new(Semaphore::new(1)),
            worker_tracker: Arc::clone(&tracker_drop),
            slot_duration: L1_SLOT_DURATION,
            rebuild_interval: SPECULATIVE_REBUILD_INTERVAL,
            admission_margin: SLOT_END_ADMISSION_MARGIN,
            baseline_timeout: INITIAL_BASELINE_BUILD_TIMEOUT,
            initial_hook: Some(Arc::new(move |_bc, _blk, cancel| {
                drop_started_hook.notify_one();
                while !cancel.is_cancelled() {
                    std::thread::sleep(Duration::from_millis(2));
                }
                std::thread::sleep(Duration::from_millis(15));
                drop_exited_hook.store(true, AtomicOrd::SeqCst);
                Ok(SpeculativeBuildOutcome::Cancelled)
            })),
            speculative_hook: None,
        };
        let bc_drop = blockchain.clone();
        let fcu_task = tokio::spawn(async move {
            bc_drop
                .initiate_payload_build_with_runtime(tpl, 883, rt_drop)
                .await
        });
        drop_started.notified().await;
        fcu_task.abort();
        let _ = fcu_task.await;

        assert!(
            blockchain
                .cancel_and_drain_payload_builds_with_tracker(&tracker_drop, Duration::from_secs(2))
                .await
        );
        assert!(
            drop_exited.load(AtomicOrd::SeqCst),
            "shutdown drain must wait for cancelled baseline whose FCU future was dropped"
        );

        // 5. Simulate dedicated Auth-RPC runtime teardown dropping the supervising async task
        // while its blocking closure is still running: `active_blocking` must still keep
        // `cancel_and_drain_payload_builds_with_tracker` waiting until the blocking thread exits!
        let tracker_rt = new_test_tracker();
        let rt_started = Arc::new(tokio::sync::Notify::new());
        let rt_started_hook = Arc::clone(&rt_started);
        let release_rt_blocking = Arc::new(Barrier::new(2));
        let release_rt_blocking_hook = Arc::clone(&release_rt_blocking);
        let rt_blocking_exited = Arc::new(AtomicBool::new(false));
        let rt_blocking_exited_hook = Arc::clone(&rt_blocking_exited);
        let rt_cfg = PayloadBuildRuntime {
            clock: Arc::new(SystemPayloadClock),
            speculative_permits: Arc::new(Semaphore::new(1)),
            worker_tracker: Arc::clone(&tracker_rt),
            slot_duration: L1_SLOT_DURATION,
            rebuild_interval: SPECULATIVE_REBUILD_INTERVAL,
            admission_margin: SLOT_END_ADMISSION_MARGIN,
            baseline_timeout: Duration::from_secs(5),
            initial_hook: Some(Arc::new(move |_bc, _blk, _cancel| {
                rt_started_hook.notify_one();
                release_rt_blocking_hook.wait();
                rt_blocking_exited_hook.store(true, AtomicOrd::SeqCst);
                Ok(SpeculativeBuildOutcome::Cancelled)
            })),
            speculative_hook: None,
        };
        let auth_rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .expect("build temp auth-rpc runtime");
        let bc_auth = blockchain.clone();
        let tpl_auth = make_template(&store, genesis_header.hash(), 222, None, Some(vec![]));
        auth_rt.spawn(async move {
            let _ = bc_auth
                .initiate_payload_build_with_runtime(tpl_auth, 884, rt_cfg)
                .await;
        });
        rt_started.notified().await;
        // Tear down the temp Auth-RPC runtime on a blocking thread (as production Auth-RPC
        // teardown does) so it drops the async supervisor while the blocking closure is
        // still parked on `release_rt_blocking`.
        tokio::task::spawn_blocking(move || {
            auth_rt.shutdown_timeout(Duration::from_millis(10));
        })
        .await
        .expect("shutdown temp auth-rpc runtime");

        assert!(
            !blockchain
                .cancel_and_drain_payload_builds_with_tracker(
                    &tracker_rt,
                    Duration::from_millis(25)
                )
                .await,
            "drain must return false while blocking closure outlives Auth-RPC runtime teardown"
        );
        assert!(!rt_blocking_exited.load(AtomicOrd::SeqCst));

        release_rt_blocking.wait();
        assert!(
            blockchain
                .cancel_and_drain_payload_builds_with_tracker(&tracker_rt, Duration::from_secs(2))
                .await,
            "drain must return true once the blocking closure exits"
        );
        assert!(rt_blocking_exited.load(AtomicOrd::SeqCst));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn execution_deadline_aborts_in_flight_build_and_prevents_post_deadline_publish() {
        let genesis = load_execution_api_genesis(false, false);
        let chain_id = genesis.config.chain_id;
        let (tx0, sender0) = signed_eip1559_tx(chain_id, 0, 21_000, 10);
        let (blockchain, store, genesis_header) = setup_blockchain(
            genesis,
            &[(sender0, U256::from(10_000_000_000_000_000_000u128))],
        )
        .await;

        let wall_base = 1_800_000_000u64;
        let clock = Arc::new(FakePayloadClock::new(wall_base));
        let clock_hook = Arc::clone(&clock);
        let tracker = new_test_tracker();
        let entered = Arc::new(tokio::sync::Notify::new());
        let entered_hook = Arc::clone(&entered);
        let release = Arc::new(Barrier::new(2));
        let release_hook = Arc::clone(&release);

        let runtime = PayloadBuildRuntime {
            clock: clock.clone(),
            speculative_permits: Arc::new(Semaphore::new(1)),
            worker_tracker: Arc::clone(&tracker),
            slot_duration: L1_SLOT_DURATION,
            rebuild_interval: SPECULATIVE_REBUILD_INTERVAL,
            admission_margin: SLOT_END_ADMISSION_MARGIN,
            baseline_timeout: INITIAL_BASELINE_BUILD_TIMEOUT,
            initial_hook: None,
            speculative_hook: Some(Arc::new(move |bc, blk, cancel, deadline| {
                entered_hook.notify_one();
                release_hook.wait();
                // Clock has now passed `slot_deadline`; cooperative deadline check must abort!
                let out = bc.build_payload_speculative_with_deadline(blk, cancel, deadline)?;
                assert!(
                    matches!(out, SpeculativeBuildOutcome::Cancelled),
                    "expected execution deadline to cooperatively abort build"
                );
                let _ = &clock_hook;
                Ok(out)
            })),
        };

        // 9s into slot -> `slot_deadline = +3s`, `admission_cutoff = +2s`.
        let tpl = make_template(
            &store,
            genesis_header.hash(),
            wall_base - 9,
            None,
            Some(vec![]),
        );
        blockchain
            .clone()
            .initiate_payload_build_with_runtime(tpl, 870, runtime)
            .await
            .expect("register 870");
        add_pool_tx(&blockchain, tx0, sender0);

        tokio::time::timeout(Duration::from_secs(2), entered.notified())
            .await
            .expect("build entered");
        // Advance past `slot_deadline` while build is in flight.
        clock.advance(Duration::from_secs(4));
        release.wait();

        tokio::time::timeout(
            Duration::from_secs(2),
            blockchain.wait_for_payload_worker_in(&tracker, 870),
        )
        .await
        .expect("worker exits after deadline abort");

        // Published candidate must still be the empty baseline (post-deadline build never published).
        let res = blockchain.get_payload(870).await.expect("baseline intact");
        assert!(res.payload.body.transactions.is_empty());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn shutdown_closes_admission_and_drains_both_active_and_evicted_workers() {
        let genesis = load_execution_api_genesis(false, false);
        let chain_id = genesis.config.chain_id;
        let (tx0, sender0) = signed_eip1559_tx(chain_id, 0, 21_000, 10);
        let (blockchain, store, genesis_header) = setup_blockchain(
            genesis,
            &[(sender0, U256::from(10_000_000_000_000_000_000u128))],
        )
        .await;

        let tracker = new_test_tracker();
        let evicted_started = Arc::new(tokio::sync::Notify::new());
        let evicted_started_hook = Arc::clone(&evicted_started);
        let evicted_exited = Arc::new(AtomicBool::new(false));
        let evicted_exited_hook = Arc::clone(&evicted_exited);

        // Give worker 1 a dedicated permit so it stays active even while newer entries register.
        let evicted_runtime = PayloadBuildRuntime {
            clock: Arc::new(SystemPayloadClock),
            speculative_permits: Arc::new(Semaphore::new(1)),
            worker_tracker: Arc::clone(&tracker),
            slot_duration: L1_SLOT_DURATION,
            rebuild_interval: SPECULATIVE_REBUILD_INTERVAL,
            admission_margin: SLOT_END_ADMISSION_MARGIN,
            baseline_timeout: INITIAL_BASELINE_BUILD_TIMEOUT,
            initial_hook: None,
            speculative_hook: Some(Arc::new(move |_bc, _blk, cancel, _deadline| {
                evicted_started_hook.notify_one();
                while !cancel.is_cancelled() {
                    std::thread::sleep(Duration::from_millis(5));
                }
                // Simulate brief cleanup work after cancellation so drain must await us.
                std::thread::sleep(Duration::from_millis(25));
                evicted_exited_hook.store(true, AtomicOrd::SeqCst);
                Ok(SpeculativeBuildOutcome::Cancelled)
            })),
        };

        let t1 = make_template(&store, genesis_header.hash(), 100, None, Some(vec![]));
        blockchain
            .clone()
            .initiate_payload_build_with_runtime(t1, 1, evicted_runtime)
            .await
            .expect("register 1");
        add_pool_tx(&blockchain, tx0, sender0);
        tokio::time::timeout(Duration::from_secs(2), evicted_started.notified())
            .await
            .expect("worker 1 started");

        // Evict payload_id=1 from `self.payloads` by registering MAX_PAYLOADS newer entries.
        let fast_runtime = PayloadBuildRuntime {
            clock: Arc::new(SystemPayloadClock),
            speculative_permits: Arc::new(Semaphore::new(1)),
            worker_tracker: Arc::clone(&tracker),
            slot_duration: L1_SLOT_DURATION,
            rebuild_interval: SPECULATIVE_REBUILD_INTERVAL,
            admission_margin: SLOT_END_ADMISSION_MARGIN,
            baseline_timeout: INITIAL_BASELINE_BUILD_TIMEOUT,
            initial_hook: None,
            speculative_hook: Some(Arc::new(|_bc, _blk, _cancel, _deadline| {
                Ok(SpeculativeBuildOutcome::Cancelled)
            })),
        };
        for id in 2..=(MAX_PAYLOADS as u64 + 1) {
            let t = make_template(&store, genesis_header.hash(), 100 + id, None, Some(vec![]));
            blockchain
                .clone()
                .initiate_payload_build_with_runtime(t, id, fast_runtime.clone())
                .await
                .expect("register filler");
        }

        // Shutdown must drain EVEN the already-evicted worker 1 before returning!
        assert!(
            blockchain
                .cancel_and_drain_payload_builds_with_tracker(&tracker, Duration::from_secs(2))
                .await
        );
        assert!(
            evicted_exited.load(AtomicOrd::SeqCst),
            "shutdown drain must await evicted workers as well as active ones"
        );

        // Admission must now be closed: new payload registrations return Err and do not register ID.
        let t_after = make_template(&store, genesis_header.hash(), 999, None, Some(vec![]));
        assert!(
            blockchain
                .clone()
                .initiate_payload_build_with_runtime(t_after, 9999, fast_runtime)
                .await
                .is_err(),
            "initiate_payload_build must return Err after shutdown closes admission"
        );
        assert!(
            matches!(
                blockchain.get_payload(9999).await,
                Err(ChainError::UnknownPayload)
            ),
            "new payload builds must be rejected after shutdown closes admission"
        );
    }

    #[tokio::test]
    async fn returned_empty_and_populated_candidates_import_cleanly_across_forks() {
        for (amsterdam, lstar, label) in [
            (false, false, "prague"),
            (true, false, "amsterdam"),
            (true, true, "lstar"),
        ] {
            let genesis = load_execution_api_genesis(amsterdam, lstar);
            let chain_id = genesis.config.chain_id;
            let (tx, sender) = signed_eip1559_tx(chain_id, 0, 21_000, 100);
            let (blockchain, store, genesis_header) = setup_blockchain(
                genesis,
                &[(sender, U256::from(10_000_000_000_000_000_000u128))],
            )
            .await;

            // 1. Empty candidate via initiate_payload_build + immediate get_payload.
            let tracker = new_test_tracker();
            let runtime = PayloadBuildRuntime {
                clock: Arc::new(SystemPayloadClock),
                speculative_permits: Arc::new(Semaphore::new(1)),
                worker_tracker: Arc::clone(&tracker),
                slot_duration: L1_SLOT_DURATION,
                rebuild_interval: SPECULATIVE_REBUILD_INTERVAL,
                admission_margin: SLOT_END_ADMISSION_MARGIN,
                baseline_timeout: INITIAL_BASELINE_BUILD_TIMEOUT,
                initial_hook: None,
                speculative_hook: None,
            };
            let slot_num = (amsterdam || lstar).then_some(1);
            let withdrawals = Some(vec![Withdrawal {
                index: 0,
                validator_index: 0,
                address: Address::from_low_u64_be(0xabcd),
                amount: 100,
            }]);
            let empty_tpl = make_template(
                &store,
                genesis_header.hash(),
                12,
                slot_num,
                withdrawals.clone(),
            );
            blockchain
                .clone()
                .initiate_payload_build_with_runtime(empty_tpl, 901, runtime.clone())
                .await
                .expect("register empty");
            let empty_res = blockchain.get_payload(901).await.expect("empty candidate");
            blockchain.wait_for_payload_worker_in(&tracker, 901).await;
            assert!(empty_res.payload.body.transactions.is_empty());
            if lstar {
                assert!(empty_res.payload.header.burned_fees.is_some());
            } else {
                assert!(empty_res.payload.header.burned_fees.is_none());
            }
            if amsterdam {
                assert!(empty_res.block_access_list.is_some());
                assert!(empty_res.payload.header.block_access_list_hash.is_some());
            }
            // Empty transaction lists still change state. A bad root must
            // fail before storage and leave the parent usable for the valid block.
            let mut invalid = empty_res.payload.clone();
            invalid.header.state_root = genesis_header.state_root;
            invalid.header.hash.take();
            let invalid_hash = invalid.hash();
            assert_ne!(invalid_hash, empty_res.payload.hash());
            assert!(
                blockchain
                    .add_block_pipeline(invalid, empty_res.block_access_list.clone().map(Arc::new))
                    .is_err()
            );
            assert!(
                store
                    .get_block_header_by_hash(invalid_hash)
                    .unwrap()
                    .is_none()
            );
            assert_eq!(
                store.get_latest_block_header().hash(),
                genesis_header.hash()
            );
            blockchain
                .add_block_pipeline(
                    empty_res.payload.clone(),
                    empty_res.block_access_list.clone().map(Arc::new),
                )
                .unwrap_or_else(|e| panic!("{label} empty block failed import: {e}"));
            store
                .forkchoice_update(
                    Vec::new(),
                    empty_res.payload.header.number,
                    empty_res.payload.hash(),
                    None,
                    None,
                )
                .await
                .expect("commit block 1");

            // 2. Populated candidate built in background on top of the imported canonical block 1.
            add_pool_tx(&blockchain, tx, sender);
            let pop_slot = (amsterdam || lstar).then_some(2);
            let pop_tpl =
                make_template(&store, empty_res.payload.hash(), 24, pop_slot, withdrawals);
            blockchain
                .clone()
                .initiate_payload_build_with_runtime(pop_tpl, 902, runtime)
                .await
                .expect("register populated");
            wait_for_tx_count(&blockchain, 902, 1).await;
            let pop_res = blockchain
                .get_payload(902)
                .await
                .expect("populated candidate");
            blockchain.wait_for_payload_worker_in(&tracker, 902).await;
            assert_eq!(
                pop_res.payload.body.transactions.len(),
                1,
                "{label} populated block must include tx"
            );
            assert!(pop_res.payload.header.gas_used > 0);
            if lstar {
                assert!(pop_res.payload.header.burned_fees.is_some());
            }
            if amsterdam {
                assert!(pop_res.block_access_list.is_some());
            }
            blockchain
                .add_block_pipeline(
                    pop_res.payload.clone(),
                    pop_res.block_access_list.clone().map(Arc::new),
                )
                .unwrap_or_else(|e| panic!("{label} populated block failed import: {e}"));
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn concurrent_duplicate_baseline_builds_share_single_execution_and_survive_single_waiter_drop()
     {
        let genesis = load_execution_api_genesis(false, false);
        let (blockchain, store, genesis_header) = setup_blockchain(genesis, &[]).await;
        let tracker = new_test_tracker();
        let baseline_starts = Arc::new(AtomicUsize::new(0));
        let baseline_started = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(AtomicBool::new(false));
        let starts_hook = Arc::clone(&baseline_starts);
        let started_hook = Arc::clone(&baseline_started);
        let release_hook = Arc::clone(&release);

        let runtime = PayloadBuildRuntime {
            clock: Arc::new(SystemPayloadClock),
            speculative_permits: Arc::new(Semaphore::new(1)),
            worker_tracker: Arc::clone(&tracker),
            slot_duration: L1_SLOT_DURATION,
            rebuild_interval: SPECULATIVE_REBUILD_INTERVAL,
            admission_margin: SLOT_END_ADMISSION_MARGIN,
            baseline_timeout: Duration::from_secs(5),
            initial_hook: Some(Arc::new(move |bc, blk, cancel| {
                starts_hook.fetch_add(1, AtomicOrd::SeqCst);
                started_hook.notify_one();
                while !release_hook.load(AtomicOrd::Acquire) {
                    if cancel.is_cancelled() {
                        return Ok(SpeculativeBuildOutcome::Cancelled);
                    }
                    std::thread::sleep(Duration::from_millis(5));
                }
                bc.build_empty_payload_cancellable(blk, cancel)
            })),
            speculative_hook: None,
        };

        let tpl = make_template(&store, genesis_header.hash(), 12, None, Some(vec![]));
        let bc1 = blockchain.clone();
        let rt1 = runtime.clone();
        let tpl1 = tpl.clone();
        let f1 = tokio::spawn(async move {
            bc1.initiate_payload_build_with_runtime(tpl1, 950, rt1)
                .await
        });

        tokio::time::timeout(Duration::from_secs(2), baseline_started.notified())
            .await
            .expect("first baseline should start");

        // Second concurrent caller for the exact same `payload_id` joins the reserved
        // in-flight baseline instead of spawning a duplicate blocking build.
        let bc2 = blockchain.clone();
        let rt2 = runtime.clone();
        let tpl2 = tpl.clone();
        let f2 = tokio::spawn(async move {
            bc2.initiate_payload_build_with_runtime(tpl2, 950, rt2)
                .await
        });

        // Third concurrent caller with a very short deadline times out & drops its waiter
        // guard while callers 1 and 2 are still waiting — must NOT cancel their shared build.
        let short_err = blockchain
            .clone()
            .initiate_payload_build_with_runtime_and_deadline(
                tpl,
                950,
                runtime.clone(),
                tokio::time::Instant::now() + Duration::from_millis(25),
            )
            .await
            .expect_err("short-deadline duplicate caller should time out");
        assert!(short_err.to_string().contains("timed out"));

        assert_eq!(
            baseline_starts.load(AtomicOrd::SeqCst),
            1,
            "concurrent duplicate payload_id requests must run strictly one baseline build"
        );

        release.store(true, AtomicOrd::Release);
        f1.await.expect("join f1").expect("caller 1 succeeds");
        f2.await.expect("join f2").expect("caller 2 succeeds");
        assert_eq!(baseline_starts.load(AtomicOrd::SeqCst), 1);
        assert!(blockchain.get_payload(950).await.is_ok());

        assert!(
            blockchain
                .cancel_and_drain_payload_builds_with_tracker(&tracker, Duration::from_secs(2))
                .await
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn distinct_stalled_baselines_are_bounded_by_baseline_semaphore_and_expired_deadline_skips_spawn()
     {
        let genesis = load_execution_api_genesis(false, false);
        let (blockchain, store, genesis_header) = setup_blockchain(genesis, &[]).await;
        let tracker = new_test_tracker();
        let blocking_starts = Arc::new(AtomicUsize::new(0));
        let release = Arc::new(AtomicBool::new(false));
        let starts_hook = Arc::clone(&blocking_starts);
        let release_hook = Arc::clone(&release);

        let runtime = PayloadBuildRuntime {
            clock: Arc::new(SystemPayloadClock),
            speculative_permits: Arc::new(Semaphore::new(1)),
            worker_tracker: Arc::clone(&tracker),
            slot_duration: L1_SLOT_DURATION,
            rebuild_interval: SPECULATIVE_REBUILD_INTERVAL,
            admission_margin: SLOT_END_ADMISSION_MARGIN,
            baseline_timeout: Duration::from_millis(40),
            initial_hook: Some(Arc::new(move |_bc, _blk, _cancel| {
                starts_hook.fetch_add(1, AtomicOrd::SeqCst);
                while !release_hook.load(AtomicOrd::Acquire) {
                    std::thread::sleep(Duration::from_millis(5));
                }
                Ok(SpeculativeBuildOutcome::Cancelled)
            })),
            speculative_hook: None,
        };

        let tpl = make_template(&store, genesis_header.hash(), 12, None, Some(vec![]));

        // 1. An already-expired deadline must return immediately WITHOUT spawning any job.
        let expired_err = blockchain
            .clone()
            .initiate_payload_build_with_runtime_and_deadline(
                tpl.clone(),
                960,
                runtime.clone(),
                tokio::time::Instant::now(),
            )
            .await
            .expect_err("already-expired deadline must fail immediately");
        assert!(expired_err.to_string().contains("deadline already expired"));
        assert_eq!(blocking_starts.load(AtomicOrd::SeqCst), 0);

        // 2. Saturate all `MAX_CONCURRENT_BASELINE_BUILDS` permits with stalled blocking builds
        // that ignore cooperative cancellation until `release` is flipped (simulating stalled storage).
        for id in 0..MAX_CONCURRENT_BASELINE_BUILDS as u64 {
            let err = blockchain
                .clone()
                .initiate_payload_build_with_runtime(tpl.clone(), 961 + id, runtime.clone())
                .await
                .expect_err("stalled baseline should time out");
            assert!(err.to_string().contains("timed out"));
        }
        assert_eq!(
            blocking_starts.load(AtomicOrd::SeqCst),
            MAX_CONCURRENT_BASELINE_BUILDS
        );

        // 3. A subsequent distinct `payload_id` must wait on `baseline_permits` and fail at its
        // deadline WITHOUT spawning a 3rd blocking baseline thread!
        let bounded_err = blockchain
            .clone()
            .initiate_payload_build_with_runtime(tpl, 999, runtime)
            .await
            .expect_err("3rd distinct baseline must time out while baseline permits are saturated");
        assert!(bounded_err.to_string().contains("timed out"));
        assert_eq!(
            blocking_starts.load(AtomicOrd::SeqCst),
            MAX_CONCURRENT_BASELINE_BUILDS,
            "stalled baselines must not allow retries with distinct IDs to spawn beyond MAX_CONCURRENT_BASELINE_BUILDS"
        );

        // Release the stalled blocking builds and verify full drain.
        release.store(true, AtomicOrd::Release);
        assert!(
            blockchain
                .cancel_and_drain_payload_builds_with_tracker(&tracker, Duration::from_secs(2))
                .await
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn abandoned_baseline_worker_never_publishes_or_evicts_retained_payloads() {
        let genesis = load_execution_api_genesis(false, false);
        let (blockchain, store, genesis_header) = setup_blockchain(genesis, &[]).await;
        let tracker = new_test_tracker();

        // Fill the payload registry to `MAX_PAYLOADS` retained entries.
        let fast_runtime = PayloadBuildRuntime {
            clock: Arc::new(SystemPayloadClock),
            speculative_permits: Arc::new(Semaphore::new(1)),
            worker_tracker: Arc::clone(&tracker),
            slot_duration: L1_SLOT_DURATION,
            rebuild_interval: SPECULATIVE_REBUILD_INTERVAL,
            admission_margin: SLOT_END_ADMISSION_MARGIN,
            baseline_timeout: Duration::from_secs(5),
            initial_hook: None,
            speculative_hook: None,
        };
        let tpl = make_template(&store, genesis_header.hash(), 12, None, Some(vec![]));
        for id in 1..=(MAX_PAYLOADS as u64) {
            blockchain
                .clone()
                .initiate_payload_build_with_runtime(tpl.clone(), id, fast_runtime.clone())
                .await
                .expect("register retained entry");
        }

        // Start a baseline for a new ID whose hook ignores `cancel` and returns `Built(...)`
        // AFTER its sole waiter has timed out and dropped its `BaselineWaiterGuard`.
        let release = Arc::new(AtomicBool::new(false));
        let release_hook = Arc::clone(&release);
        let started = Arc::new(tokio::sync::Notify::new());
        let started_hook = Arc::clone(&started);
        let spec_called = Arc::new(AtomicBool::new(false));
        let spec_called_hook = Arc::clone(&spec_called);
        let abandoned_runtime = PayloadBuildRuntime {
            clock: Arc::new(SystemPayloadClock),
            speculative_permits: Arc::new(Semaphore::new(1)),
            worker_tracker: Arc::clone(&tracker),
            slot_duration: L1_SLOT_DURATION,
            rebuild_interval: SPECULATIVE_REBUILD_INTERVAL,
            admission_margin: SLOT_END_ADMISSION_MARGIN,
            baseline_timeout: Duration::from_millis(40),
            initial_hook: Some(Arc::new(move |bc, blk, _cancel| {
                started_hook.notify_one();
                while !release_hook.load(AtomicOrd::Acquire) {
                    std::thread::sleep(Duration::from_millis(5));
                }
                let never = CancellationToken::new();
                bc.build_empty_payload_cancellable(blk, &never)
            })),
            speculative_hook: Some(Arc::new(move |bc, blk, cancel, deadline| {
                spec_called_hook.store(true, AtomicOrd::SeqCst);
                bc.build_payload_speculative_with_deadline(blk, cancel, deadline)
            })),
        };

        let err = blockchain
            .clone()
            .initiate_payload_build_with_runtime(tpl, 7777, abandoned_runtime)
            .await
            .expect_err("sole waiter should time out");
        assert!(err.to_string().contains("timed out"));

        // Release the abandoned worker so it finishes building AFTER its reservation closed.
        release.store(true, AtomicOrd::Release);
        tokio::time::sleep(Duration::from_millis(100)).await;

        // The abandoned worker must NOT have published ID 7777, must NOT have evicted ID 1,
        // and must NOT have spawned speculative rebuilds.
        assert!(
            blockchain.get_payload(7777).await.is_err(),
            "abandoned baseline worker must not publish after its reservation closed"
        );
        assert!(
            blockchain.get_payload(1).await.is_ok(),
            "abandoned baseline worker must not evict retained payloads"
        );
        assert!(
            !spec_called.load(AtomicOrd::SeqCst),
            "abandoned baseline worker must not spawn speculative rebuilds"
        );

        assert!(
            blockchain
                .cancel_and_drain_payload_builds_with_tracker(&tracker, Duration::from_secs(2))
                .await
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn immediate_get_payload_after_fcu_includes_preexisting_mempool_txs_and_timeboxed_fill_hands_off()
     {
        let genesis = load_execution_api_genesis(false, false);
        let chain_id = genesis.config.chain_id;
        let (tx0, sender0) = signed_eip1559_tx(chain_id, 0, 21_000, 10);
        let (blockchain, store, genesis_header) = setup_blockchain(
            genesis,
            &[(sender0, U256::from(10_000_000_000_000_000_000u128))],
        )
        .await;
        // Mempool ALREADY contains a pending tx BEFORE FCU(attrs) arrives (as in `reorgs`
        // `test_one_block_reorg_and_back` and back-to-back `FCU -> getPayload` flows).
        add_pool_tx(&blockchain, tx0, sender0);

        let tracker = new_test_tracker();
        let spec_calls = Arc::new(AtomicUsize::new(0));
        let spec_calls_hook = Arc::clone(&spec_calls);
        let runtime = PayloadBuildRuntime {
            clock: Arc::new(SystemPayloadClock),
            speculative_permits: Arc::new(Semaphore::new(1)),
            worker_tracker: Arc::clone(&tracker),
            slot_duration: L1_SLOT_DURATION,
            rebuild_interval: SPECULATIVE_REBUILD_INTERVAL,
            admission_margin: SLOT_END_ADMISSION_MARGIN,
            baseline_timeout: INITIAL_BASELINE_BUILD_TIMEOUT,
            initial_hook: None,
            speculative_hook: Some(Arc::new(move |bc, blk, cancel, deadline| {
                spec_calls_hook.fetch_add(1, AtomicOrd::SeqCst);
                bc.build_payload_speculative_with_deadline(blk, cancel, deadline)
            })),
        };

        let tpl = make_template(&store, genesis_header.hash(), 12, None, Some(vec![]));
        blockchain
            .clone()
            .initiate_payload_build_with_runtime(tpl.clone(), 980, runtime)
            .await
            .expect("register 980");

        // Call `get_payload` IMMEDIATELY (0ms delay): must already include `tx0`!
        let res = blockchain
            .get_payload(980)
            .await
            .expect("immediate get_payload");
        assert_eq!(
            res.payload.body.transactions.len(),
            1,
            "immediate get_payload after FCU must include preexisting mempool txs"
        );
        blockchain
            .add_block_pipeline(
                res.payload.clone(),
                res.block_access_list.clone().map(Arc::new),
            )
            .expect("populated initial candidate must import cleanly");

        // Because the initial candidate drained the mempool cleanly, no redundant
        // speculative rebuild should have run while `tx_seq` stayed unchanged.
        blockchain.wait_for_payload_worker_in(&tracker, 980).await;
        assert_eq!(spec_calls.load(AtomicOrd::SeqCst), 0);

        // Now verify the tight-budget fallback (`baseline_timeout < 1s`): Stage 2 is skipped
        // completely (zero mempool lock), Stage 1's empty fallback is published immediately,
        // and `initial_built_seq = None` hands off to the speculative loop to include `tx0`.
        let never = CancellationToken::new();
        let zero_outcome = blockchain
            .build_initial_payload_cancellable_with_clock(
                tpl.clone(),
                &never,
                Duration::ZERO,
                &SystemPayloadClock,
            )
            .expect("zero fill budget exits immediately without touching mempool");
        assert!(matches!(zero_outcome, InitialFillOutcome::Cancelled));

        let spec_done = Arc::new(tokio::sync::Notify::new());
        let spec_done_hook = Arc::clone(&spec_done);
        let tight_runtime = PayloadBuildRuntime {
            clock: Arc::new(SystemPayloadClock),
            speculative_permits: Arc::new(Semaphore::new(1)),
            worker_tracker: Arc::clone(&tracker),
            slot_duration: L1_SLOT_DURATION,
            rebuild_interval: SPECULATIVE_REBUILD_INTERVAL,
            admission_margin: SLOT_END_ADMISSION_MARGIN,
            // Below INITIAL_BASELINE_MIN_REMAINING_FOR_FILL (1s) -> skips Stage 2 -> hands off!
            baseline_timeout: Duration::from_millis(200),
            initial_hook: None,
            speculative_hook: Some(Arc::new(move |bc, blk, cancel, deadline| {
                let out = bc.build_payload_speculative_with_deadline(blk, cancel, deadline);
                spec_done_hook.notify_one();
                out
            })),
        };
        blockchain
            .clone()
            .initiate_payload_build_with_runtime(tpl, 981, tight_runtime)
            .await
            .expect("register 981 with tight baseline timeout");
        tokio::time::timeout(Duration::from_secs(2), spec_done.notified())
            .await
            .expect(
                "speculative loop must immediately follow up after tight-budget initial fallback",
            );
        wait_for_tx_count(&blockchain, 981, 1).await;
        let populated = blockchain.get_payload(981).await.expect("get_payload 981");
        assert_eq!(populated.payload.body.transactions.len(), 1);
        assert!(
            blockchain
                .cancel_and_drain_payload_builds_with_tracker(&tracker, Duration::from_secs(2))
                .await
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn partial_initial_fill_finalizes_amsterdam_bal_and_withdrawals_and_hands_off_to_speculation()
     {
        /// Deterministic clock driving the REAL `initiate_payload_build_with_runtime` path:
        /// - call 0: `now_mono` in `reserve_payload_build_with_runtime_and_deadline` -> `base`
        /// - call 1: `soft_fill_deadline` capture in Stage 2 (`base + 250ms`) -> `base`
        /// - call 2: pre-fetch check in `fill_transactions_inner` -> `base`
        /// - call 3: loop check before 1st eligible tx (`tx0`) -> `base`
        /// - call 4+: loop check before 2nd eligible tx (`tx1`) -> `base + 1s >= base + 250ms`,
        ///   triggering `SoftBudgetReached` after exactly 1 tx while remaining `< admission_cutoff`
        ///   (`base + 11s`) so `run_speculative_rebuilds` immediately upgrades to 2 txs!
        struct PartialFillClock {
            base: tokio::time::Instant,
            calls: AtomicUsize,
        }

        impl PayloadClock for PartialFillClock {
            fn now_monotonic(&self) -> tokio::time::Instant {
                let n = self.calls.fetch_add(1, AtomicOrd::SeqCst);
                if n < 4 {
                    self.base
                } else {
                    self.base + Duration::from_secs(1)
                }
            }

            fn now_wall(&self) -> SystemTime {
                UNIX_EPOCH + Duration::from_secs(1_800_000_000)
            }

            fn sleep_until(
                &self,
                deadline: tokio::time::Instant,
            ) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
                Box::pin(tokio::time::sleep_until(deadline))
            }
        }

        let genesis = load_execution_api_genesis(true, false);
        let chain_id = genesis.config.chain_id;
        // Synthetic ECDSA `(r=1, s=1)` recovers a distinct sender per signing hash; use nonce 0
        // with distinct tips so both senders are independently eligible and ordered (`tx0` first).
        let (tx0, sender0) = signed_eip1559_tx(chain_id, 0, 21_000, 15);
        let (tx1, sender1) = signed_eip1559_tx(chain_id, 0, 21_000, 10);
        assert_ne!(sender0, sender1);
        let funded = [
            (sender0, U256::from(10_000_000_000_000_000_000u128)),
            (sender1, U256::from(10_000_000_000_000_000_000u128)),
        ];
        let (blockchain, store, genesis_header) = setup_blockchain(genesis.clone(), &funded).await;
        // Separate fresh Amsterdam instance with identical genesis/alloc to validate importing
        // the intermediate partial 1-tx block without advancing `blockchain`'s canonical head.
        let (verify_partial_bc, _, _) = setup_blockchain(genesis, &funded).await;

        add_pool_tx(&blockchain, tx0, sender0);
        add_pool_tx(&blockchain, tx1, sender1);
        let seq_before = blockchain.mempool.tx_seq();

        let withdrawals = Some(vec![Withdrawal {
            index: 0,
            validator_index: 1,
            address: Address::from_low_u64_be(0xBEEF),
            amount: 100,
        }]);
        let tpl = make_template(&store, genesis_header.hash(), 12, Some(1), withdrawals);

        let tracker = new_test_tracker();
        let clock = Arc::new(PartialFillClock {
            base: tokio::time::Instant::now(),
            calls: AtomicUsize::new(0),
        });
        struct ReleaseFlagOnDrop(Arc<AtomicBool>);
        impl Drop for ReleaseFlagOnDrop {
            fn drop(&mut self) {
                self.0.store(true, AtomicOrd::Release);
            }
        }

        let spec_entered = Arc::new(tokio::sync::Notify::new());
        let spec_entered_hook = Arc::clone(&spec_entered);
        let release_spec = Arc::new(AtomicBool::new(false));
        let _release_spec_guard = ReleaseFlagOnDrop(Arc::clone(&release_spec));
        let release_spec_hook = Arc::clone(&release_spec);
        let runtime = PayloadBuildRuntime {
            clock,
            speculative_permits: Arc::new(Semaphore::new(1)),
            worker_tracker: Arc::clone(&tracker),
            slot_duration: L1_SLOT_DURATION,
            rebuild_interval: SPECULATIVE_REBUILD_INTERVAL,
            admission_margin: SLOT_END_ADMISSION_MARGIN,
            baseline_timeout: INITIAL_BASELINE_BUILD_TIMEOUT,
            initial_hook: None,
            speculative_hook: Some(Arc::new(move |bc, blk, cancel, deadline| {
                spec_entered_hook.notify_one();
                while !release_spec_hook.load(AtomicOrd::Acquire) && !cancel.is_cancelled() {
                    std::thread::sleep(Duration::from_millis(2));
                }
                bc.build_payload_speculative_with_deadline(blk, cancel, deadline)
            })),
        };

        // Drive the REAL production reservation + Stage 1 + Stage 2 + publication + handoff!
        blockchain
            .clone()
            .initiate_payload_build_with_runtime(tpl, 982, runtime)
            .await
            .expect("register 982 through real Stage 1 + Stage 2");

        // Wait until speculative worker ACTUALLY enters at unchanged `tx_seq`, proving the real
        // production path forwarded `initial_built_seq = None` from Stage 2's partial fill.
        tokio::time::timeout(Duration::from_secs(2), spec_entered.notified())
            .await
            .expect(
                "speculative loop must enter immediately at unchanged tx_seq after partial fill",
            );
        assert_eq!(blockchain.mempool.tx_seq(), seq_before);

        // Inspect the published partial 1-tx Amsterdam candidate BEFORE speculation overwrites it.
        let partial = {
            let payloads = blockchain.payloads.lock().await;
            let entry = payloads
                .iter()
                .find(|(id, _)| *id == 982)
                .map(|(_, e)| e)
                .expect("payload 982 registered");
            match entry {
                PayloadOrTask::Task(t) => t.latest.clone(),
                PayloadOrTask::Payload(p) => p.clone(),
            }
        };
        assert_eq!(
            partial.payload.body.transactions.len(),
            1,
            "partial initial candidate should include exactly 1 tx before soft budget stop"
        );
        assert!(partial.block_access_list.is_some());
        assert!(partial.payload.header.block_access_list_hash.is_some());
        assert_eq!(
            partial.payload.body.withdrawals.as_ref().map(Vec::len),
            Some(1)
        );
        // Partial Amsterdam candidate with BAL + withdrawals must validate and import cleanly.
        verify_partial_bc
            .add_block_pipeline(
                partial.payload.clone(),
                partial.block_access_list.clone().map(Arc::new),
            )
            .expect("partial initial Amsterdam candidate must import cleanly");

        // Release speculation and verify it upgrades the payload to all 2 txs at unchanged `tx_seq`.
        release_spec.store(true, AtomicOrd::Release);
        wait_for_tx_count(&blockchain, 982, 2).await;
        assert_eq!(blockchain.mempool.tx_seq(), seq_before);
        let full = blockchain.get_payload(982).await.expect("get_payload 982");
        assert_eq!(full.payload.body.transactions.len(), 2);
        assert!(full.block_access_list.is_some());
        assert!(full.payload.header.block_access_list_hash.is_some());
        assert_eq!(
            full.payload.body.withdrawals.as_ref().map(Vec::len),
            Some(1)
        );
        blockchain
            .add_block_pipeline(
                full.payload.clone(),
                full.block_access_list.clone().map(Arc::new),
            )
            .expect("speculative full Amsterdam candidate must import cleanly");
        assert!(
            blockchain
                .cancel_and_drain_payload_builds_with_tracker(&tracker, Duration::from_secs(2))
                .await
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn optional_initial_fill_timeout_publishes_empty_baseline_without_failing_fcu() {
        struct ReleaseFlagOnDrop(Arc<AtomicBool>);
        impl Drop for ReleaseFlagOnDrop {
            fn drop(&mut self) {
                self.0.store(true, AtomicOrd::Release);
            }
        }

        let genesis = load_execution_api_genesis(false, false);
        let chain_id = genesis.config.chain_id;
        let (tx0, sender0) = signed_eip1559_tx(chain_id, 0, 21_000, 10);
        let (blockchain, store, genesis_header) = setup_blockchain(
            genesis,
            &[(sender0, U256::from(10_000_000_000_000_000_000u128))],
        )
        .await;
        add_pool_tx(&blockchain, tx0, sender0);

        let fill_started = Arc::new(tokio::sync::Notify::new());
        let fill_started_hook = Arc::clone(&fill_started);
        let fill_saw_cancel = Arc::new(AtomicBool::new(false));
        let fill_saw_cancel_hook = Arc::clone(&fill_saw_cancel);
        let release_fill = Arc::new(AtomicBool::new(false));
        let _release_fill_guard = ReleaseFlagOnDrop(Arc::clone(&release_fill));
        let release_fill_hook = Arc::clone(&release_fill);

        let tracker = new_test_tracker();
        {
            let mut guard = tracker.lock().await;
            guard.initial_fill_hard_timeout = Some(Duration::from_millis(40));
            guard.initial_fill_hook = Some(Arc::new(move |_bc, _blk, cancel| {
                fill_started_hook.notify_one();
                while !release_fill_hook.load(AtomicOrd::Acquire) {
                    if cancel.is_cancelled() {
                        fill_saw_cancel_hook.store(true, AtomicOrd::Release);
                    }
                    std::thread::sleep(Duration::from_millis(5));
                }
                if cancel.is_cancelled() {
                    fill_saw_cancel_hook.store(true, AtomicOrd::Release);
                }
                Ok(InitialFillOutcome::Cancelled)
            }));
        }

        let spec_permits = Arc::new(Semaphore::new(1));
        let runtime = PayloadBuildRuntime {
            clock: Arc::new(SystemPayloadClock),
            speculative_permits: Arc::clone(&spec_permits),
            worker_tracker: Arc::clone(&tracker),
            slot_duration: L1_SLOT_DURATION,
            rebuild_interval: SPECULATIVE_REBUILD_INTERVAL,
            admission_margin: SLOT_END_ADMISSION_MARGIN,
            baseline_timeout: INITIAL_BASELINE_BUILD_TIMEOUT,
            initial_hook: None,
            speculative_hook: None,
        };

        let tpl = make_template(&store, genesis_header.hash(), 12, None, Some(vec![]));
        let started = tokio::time::Instant::now();
        // Even though Stage-2 optional fill stalls indefinitely, FCU MUST succeed promptly
        // with the already-finalized Stage-1 empty baseline rather than timing out!
        blockchain
            .clone()
            .initiate_payload_build_with_runtime(tpl, 983, runtime)
            .await
            .expect("stalled optional Stage-2 fill must fall back to Stage-1 empty baseline");
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "FCU fallback should return right after Stage-2 hard timeout"
        );
        tokio::time::timeout(Duration::from_secs(1), fill_started.notified())
            .await
            .expect("Stage-2 fill hook entered");

        // `get_payload` immediately receives the valid finalized empty baseline.
        let res = blockchain.get_payload(983).await.expect("get_payload 983");
        assert!(res.payload.body.transactions.is_empty());
        blockchain
            .add_block_pipeline(
                res.payload.clone(),
                res.block_access_list.clone().map(Arc::new),
            )
            .expect("Stage-1 empty fallback must import cleanly");

        // While the stalled Stage-2 blocking closure has not yet unwound, it MUST keep
        // holding the single speculative permit AND keep `ActiveBlockingBuildGuard` live
        // so shutdown drain remains pending until the blocking closure actually exits!
        assert_eq!(spec_permits.available_permits(), 0);
        let cancel_deadline = tokio::time::Instant::now() + Duration::from_secs(1);
        while !fill_saw_cancel.load(AtomicOrd::Acquire) {
            assert!(tokio::time::Instant::now() < cancel_deadline);
            tokio::time::sleep(Duration::from_millis(5)).await;
        }

        let drain_task = tokio::spawn({
            let bc = blockchain.clone();
            let tr = Arc::clone(&tracker);
            async move {
                bc.cancel_and_drain_payload_builds_with_tracker(&tr, Duration::from_secs(2))
                    .await
            }
        });
        tokio::time::sleep(Duration::from_millis(40)).await;
        assert!(
            !drain_task.is_finished(),
            "shutdown drain must wait for the unwinding Stage-2 ActiveBlockingBuildGuard"
        );

        // Release the stalled Stage-2 hook and verify drain finishes + permit is restored.
        release_fill.store(true, AtomicOrd::Release);
        assert!(
            tokio::time::timeout(Duration::from_secs(2), drain_task)
                .await
                .expect("drain task completes after Stage-2 unwind")
                .expect("drain task join")
        );
        assert_eq!(spec_permits.available_permits(), 1);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn duplicate_tight_waiter_wakes_stage2_and_receives_empty_baseline() {
        struct ReleaseFlagOnDrop(Arc<AtomicBool>);
        impl Drop for ReleaseFlagOnDrop {
            fn drop(&mut self) {
                self.0.store(true, AtomicOrd::Release);
            }
        }

        let genesis = load_execution_api_genesis(false, false);
        let chain_id = genesis.config.chain_id;
        let (tx0, sender0) = signed_eip1559_tx(chain_id, 0, 21_000, 10);
        let (blockchain, store, genesis_header) = setup_blockchain(
            genesis,
            &[(sender0, U256::from(10_000_000_000_000_000_000u128))],
        )
        .await;
        add_pool_tx(&blockchain, tx0, sender0);

        let fill_started = Arc::new(tokio::sync::Notify::new());
        let fill_started_hook = Arc::clone(&fill_started);
        let release_fill = Arc::new(AtomicBool::new(false));
        let _release_fill_guard = ReleaseFlagOnDrop(Arc::clone(&release_fill));
        let release_fill_hook = Arc::clone(&release_fill);

        let tracker = new_test_tracker();
        {
            let mut guard = tracker.lock().await;
            // Full 500ms hard cap so only waking on the tight duplicate waiter can return fast!
            guard.initial_fill_hard_timeout = Some(Duration::from_millis(500));
            guard.initial_fill_hook = Some(Arc::new(move |_bc, _blk, cancel| {
                fill_started_hook.notify_one();
                while !release_fill_hook.load(AtomicOrd::Acquire) && !cancel.is_cancelled() {
                    std::thread::sleep(Duration::from_millis(2));
                }
                Ok(InitialFillOutcome::Cancelled)
            }));
        }

        let spec_permits = Arc::new(Semaphore::new(1));
        let runtime_long = PayloadBuildRuntime {
            clock: Arc::new(SystemPayloadClock),
            speculative_permits: Arc::clone(&spec_permits),
            worker_tracker: Arc::clone(&tracker),
            slot_duration: L1_SLOT_DURATION,
            rebuild_interval: SPECULATIVE_REBUILD_INTERVAL,
            admission_margin: SLOT_END_ADMISSION_MARGIN,
            baseline_timeout: INITIAL_BASELINE_BUILD_TIMEOUT,
            initial_hook: None,
            speculative_hook: None,
        };
        let mut runtime_tight = runtime_long.clone();
        runtime_tight.baseline_timeout = Duration::from_millis(120);

        let tpl = make_template(&store, genesis_header.hash(), 12, None, Some(vec![]));
        let first = tokio::spawn({
            let bc = blockchain.clone();
            let tpl = tpl.clone();
            async move {
                bc.initiate_payload_build_with_runtime(tpl, 984, runtime_long)
                    .await
            }
        });

        // Wait until Waiter #1 has finished Stage 1 and entered the stalled Stage-2 fill.
        tokio::time::timeout(Duration::from_secs(2), fill_started.notified())
            .await
            .expect("Stage-2 fill started");

        // Now Waiter #2 joins with a tight 120ms budget (below the 250ms finalize reserve).
        // Stage 2 MUST wake immediately via `deadline_notify`, cancel optional fill, and
        // publish Stage 1's ready empty baseline so BOTH Waiter #1 and Waiter #2 succeed!
        let second_started = tokio::time::Instant::now();
        blockchain
            .clone()
            .initiate_payload_build_with_runtime(tpl, 984, runtime_tight)
            .await
            .expect(
                "tight duplicate waiter must receive Stage-1 empty baseline without timing out",
            );
        assert!(
            second_started.elapsed() < Duration::from_millis(120),
            "tight duplicate waiter should wake Stage 2 immediately"
        );
        first
            .await
            .expect("first join")
            .expect("first waiter must also succeed");

        let res = blockchain.get_payload(984).await.expect("get_payload 984");
        assert!(res.payload.body.transactions.is_empty());
        release_fill.store(true, AtomicOrd::Release);
        assert!(
            blockchain
                .cancel_and_drain_payload_builds_with_tracker(&tracker, Duration::from_secs(2))
                .await
        );
    }

    #[tokio::test]
    async fn osaka_eip7934_exact_rlp_block_sizing_at_boundary_passes_pre_execution_validation() {
        use ethrex_common::{
            types::{AuthorizationTuple, EIP7702Transaction},
            validate_block_pre_execution,
        };

        let mut genesis = load_execution_api_genesis(true, false);
        genesis.config.osaka_time = Some(0);
        // High gas limit so calldata gas never caps before MAX_RLP_BLOCK_SIZE (8 MiB),
        // while keeping each individual tx under Osaka/Amsterdam's 16,777,216 per-tx gas cap
        // (Amsterdam EIP-7976 floor = 64 gas/byte, so 250 KiB = 16,000,000 gas).
        genesis.gas_limit = 700_000_000;
        let chain_id = genesis.config.chain_id;

        // Helper to build a signed EIP-1559 tx with exact calldata size and distinct sender.
        let make_eip1559_with_data =
            |nonce: u64, data_len: usize, tip: u64, sig_s: u64| -> (Transaction, Address) {
                let tx = Transaction::EIP1559Transaction(EIP1559Transaction {
                    chain_id,
                    nonce,
                    max_priority_fee_per_gas: U256::from(tip),
                    max_fee_per_gas: U256::from(1_000_000_000_000 + tip),
                    gas_limit: 16_500_000,
                    to: TxKind::Call(Address::from_low_u64_be(0xdead)),
                    value: U256::zero(),
                    data: Bytes::from(vec![0u8; data_len]),
                    access_list: Vec::new(),
                    signature_y_parity: U256::zero(),
                    signature_r: U256::from(1u64),
                    signature_s: U256::from(sig_s),
                    ..Default::default()
                });
                let sender = tx.sender(&NativeCrypto).expect("recover sender");
                (tx, sender)
            };

        let make_eip7702_with_data =
            |nonce: u64, data_len: usize, tip: u64, sig_s: u64| -> (Transaction, Address) {
                let tx = Transaction::EIP7702Transaction(EIP7702Transaction {
                    chain_id,
                    nonce,
                    max_priority_fee_per_gas: U256::from(tip),
                    max_fee_per_gas: U256::from(1_000_000_000_000 + tip),
                    gas_limit: 500_000,
                    to: Address::from_low_u64_be(0xdead),
                    value: U256::zero(),
                    data: Bytes::from(vec![0u8; data_len]),
                    access_list: Vec::new(),
                    authorization_list: vec![AuthorizationTuple {
                        chain_id: U256::from(chain_id),
                        address: Address::from_low_u64_be(0xdead),
                        nonce: 0,
                        y_parity: U256::zero(),
                        r_signature: U256::from(1u64),
                        s_signature: U256::from(1u64),
                    }],
                    signature_y_parity: U256::zero(),
                    signature_r: U256::from(1u64),
                    signature_s: U256::from(sig_s),
                    ..Default::default()
                });
                let sender = tx.sender(&NativeCrypto).expect("recover sender");
                (tx, sender)
            };

        // Thirty-three 250_000-byte EIP-1559 txs (~8.25 MiB) — each fits comfortably within
        // Amsterdam's 64 gas/byte EIP-7976 floor (16,000,000 <= 16,500,000 <= 16,777,216) —
        // plus one filler tx sized right up to the exact MAX_RLP_BLOCK_SIZE boundary and
        // two EIP-7702 typed txs straddling the boundary.
        let mut txs_and_senders = Vec::new();
        for i in 0..33u64 {
            txs_and_senders.push(make_eip1559_with_data(0, 250_000, 1000 - i, 10 + i));
        }

        // Set up blockchain with all senders richly funded.
        let (filler_probe, _) = make_eip1559_with_data(0, 100_000, 500, 100);
        let (small_7702, small_7702_sender) = make_eip7702_with_data(0, 40, 100, 101);
        let (overflow_7702, overflow_7702_sender) = make_eip7702_with_data(0, 200, 200, 102);

        let mut funded: Vec<(Address, U256)> = txs_and_senders
            .iter()
            .map(|(_, s)| (*s, U256::from(100_000_000_000_000_000_000u128)))
            .collect();
        funded.push((
            small_7702_sender,
            U256::from(100_000_000_000_000_000_000u128),
        ));
        funded.push((
            overflow_7702_sender,
            U256::from(100_000_000_000_000_000_000u128),
        ));

        // Probe exact remaining room using a fresh template so the filler tx lands right
        // below MAX_RLP_BLOCK_SIZE, leaving room for `small_7702` (~150B) but NOT
        // `overflow_7702` (~310B). Under the old `encode_canonical_len()` tracker
        // (which missed typed-tx RLP string wrappers, tx-list/block prefix growth, and
        // finalized header growth like `block_access_list_hash` + `gas_used`),
        // `overflow_7702` would be wrongly included and fail `validate_block_pre_execution`.
        let (probe_bc, probe_store, probe_genesis) =
            setup_blockchain(genesis.clone(), &funded).await;
        let probe_args = BuildPayloadArgs {
            parent: probe_genesis.hash(),
            timestamp: 12,
            fee_recipient: Address::from_low_u64_be(0xfeed),
            random: H256::zero(),
            withdrawals: Some(vec![]),
            beacon_root: Some(H256::zero()),
            slot_number: Some(1),
            version: 4,
            elasticity_multiplier: ELASTICITY_MULTIPLIER,
            gas_ceil: 700_000_000,
        };
        let probe_tpl = create_payload(&probe_args, &probe_store, Bytes::new()).unwrap();
        let probe_ctx =
            PayloadBuildContext::new(probe_tpl, &probe_store, &probe_bc.options.r#type).unwrap();
        let base_txs_len: usize = txs_and_senders.iter().map(|(t, _)| t.length()).sum();
        let base_room =
            MAX_RLP_BLOCK_SIZE as usize - probe_ctx.projected_rlp_block_size(base_txs_len) as usize;
        // Leave exact room for filler tx + `small_7702`, but NOT `overflow_7702`.
        let filler_overhead = filler_probe.length() - 100_000;
        let filler_data_len = base_room - small_7702.length() - filler_overhead;
        let (filler_tx, filler_sender) = make_eip1559_with_data(0, filler_data_len, 500, 100);
        assert_eq!(
            probe_ctx
                .projected_rlp_block_size(base_txs_len + filler_tx.length() + small_7702.length()),
            MAX_RLP_BLOCK_SIZE,
            "filler + small_7702 must land on the exact MAX_RLP_BLOCK_SIZE byte boundary"
        );
        assert!(
            probe_ctx.projected_rlp_block_size(
                base_txs_len + filler_tx.length() + overflow_7702.length()
            ) > MAX_RLP_BLOCK_SIZE
        );
        funded.push((filler_sender, U256::from(100_000_000_000_000_000_000u128)));

        let (blockchain, store, genesis_header) = setup_blockchain(genesis, &funded).await;
        for (tx, sender) in txs_and_senders {
            add_pool_tx(&blockchain, tx, sender);
        }
        add_pool_tx(&blockchain, filler_tx.clone(), filler_sender);
        // `overflow_7702` has higher tip (200) than `small_7702` (100), so the builder
        // considers `overflow_7702` first, skips it because it crosses MAX_RLP_BLOCK_SIZE,
        // and still includes the smaller `small_7702` that fits!
        add_pool_tx(&blockchain, overflow_7702.clone(), overflow_7702_sender);
        add_pool_tx(&blockchain, small_7702.clone(), small_7702_sender);

        let args = BuildPayloadArgs {
            parent: genesis_header.hash(),
            timestamp: 12,
            fee_recipient: Address::from_low_u64_be(0xfeed),
            random: H256::zero(),
            withdrawals: Some(vec![]),
            beacon_root: Some(H256::zero()),
            slot_number: Some(1),
            version: 4,
            elasticity_multiplier: ELASTICITY_MULTIPLIER,
            gas_ceil: 700_000_000,
        };
        let tpl = create_payload(&args, &store, Bytes::new()).unwrap();
        let built = blockchain
            .build_payload(tpl)
            .expect("Osaka boundary build must succeed");

        // Compare against an independent serialized-bytes oracle (`encode_to_vec().len()`),
        // not only `Block::length()`.
        let final_encoded_len = built.payload.encode_to_vec().len();
        let final_len = built.payload.length();
        assert_eq!(final_len, final_encoded_len);
        assert!(
            final_encoded_len <= MAX_RLP_BLOCK_SIZE as usize,
            "finalized Osaka block encoded length {final_encoded_len} exceeded MAX_RLP_BLOCK_SIZE ({MAX_RLP_BLOCK_SIZE})"
        );
        assert!(
            MAX_RLP_BLOCK_SIZE as usize - final_encoded_len < overflow_7702.length(),
            "block should be tightly packed right up to MAX_RLP_BLOCK_SIZE (slack = {})",
            MAX_RLP_BLOCK_SIZE as usize - final_encoded_len
        );
        // 33 big txs + filler + small_7702 = 35 txs (overflow_7702 skipped)
        assert_eq!(built.payload.body.transactions.len(), 35);
        assert!(
            built
                .payload
                .body
                .transactions
                .iter()
                .any(|tx| tx.hash(&NativeCrypto) == small_7702.hash(&NativeCrypto)),
            "smaller typed tx that fits after skipping oversized tx must be included"
        );
        assert!(
            !built
                .payload
                .body
                .transactions
                .iter()
                .any(|tx| tx.hash(&NativeCrypto) == overflow_7702.hash(&NativeCrypto)),
            "boundary-crossing typed tx must be excluded"
        );

        // Finalized block MUST pass consensus pre-execution validation (including EIP-7934)!
        validate_block_pre_execution(
            &built.payload,
            &genesis_header,
            &store.get_chain_config(),
            ELASTICITY_MULTIPLIER,
        )
        .expect("built Osaka boundary block must pass validate_block_pre_execution");

        // Independently verify `projected_rlp_block_size` dominates `encode_to_vec().len()`
        // across EVERY EXACT RLP tx-list prefix threshold: 0B (empty), 55B / 56B,
        // 255B / 256B, and 65535B / 65536B, with maximum-width finalized header fields.
        let make_tx_with_exact_rlp_len = |target_len: usize, sig_s: u64| -> Transaction {
            let probe = make_eip1559_with_data(0, 0, 10, sig_s).0;
            let base_len = probe.length();
            let guess = target_len.saturating_sub(base_len);
            for delta in -8isize..=8isize {
                let candidate_data_len = (guess as isize + delta).max(0) as usize;
                let tx = make_eip1559_with_data(0, candidate_data_len, 10, sig_s).0;
                if tx.length() == target_len {
                    return tx;
                }
            }
            panic!("could not construct EIP-1559 tx with exact RLP length {target_len}");
        };
        let probe_txs: Vec<(usize, Option<Transaction>)> = vec![
            (0, None),
            (55, Some(make_tx_with_exact_rlp_len(55, 40))),
            (56, Some(make_tx_with_exact_rlp_len(56, 41))),
            (255, Some(make_tx_with_exact_rlp_len(255, 42))),
            (256, Some(make_tx_with_exact_rlp_len(256, 43))),
            (65_535, Some(make_tx_with_exact_rlp_len(65_535, 44))),
            (65_536, Some(make_tx_with_exact_rlp_len(65_536, 45))),
        ];
        for (expected_tx_payload_len, maybe_tx) in probe_txs {
            let mut tpl_probe = create_payload(&args, &store, Bytes::new()).unwrap();
            let ctx_probe =
                PayloadBuildContext::new(tpl_probe.clone(), &store, &blockchain.options.r#type)
                    .unwrap();
            let additional = maybe_tx.as_ref().map_or(0, RLPEncode::length);
            let encoded_tx_len = maybe_tx.as_ref().map_or(0, |tx| tx.encode_to_vec().len());
            assert_eq!(
                encoded_tx_len, expected_tx_payload_len,
                "independent serialized tx length must hit exact tx-list payload boundary"
            );
            assert_eq!(
                additional, encoded_tx_len,
                "Transaction::length() must equal serialized tx.encode_to_vec().len()"
            );
            let projected = ctx_probe.projected_rlp_block_size(additional);
            if let Some(tx) = maybe_tx {
                tpl_probe.body.transactions.push(tx);
            }
            tpl_probe.header.gas_used = tpl_probe.header.gas_limit;
            let max_blob_gas = store
                .get_chain_config()
                .get_fork_blob_schedule(tpl_probe.header.timestamp)
                .map_or(0, |s| u64::from(s.max) * u64::from(GAS_PER_BLOB));
            tpl_probe.header.blob_gas_used = Some(max_blob_gas);
            tpl_probe.header.requests_hash = Some(H256::zero());
            tpl_probe.header.block_access_list_hash = Some(H256::zero());
            let actual_serialized = tpl_probe.encode_to_vec().len() as u64;
            assert_eq!(
                actual_serialized, projected,
                "projected size {projected} must exactly match serialized max-header block size {actual_serialized} at tx_payload_len={expected_tx_payload_len}"
            );
        }

        // Direct negative test for `finalize_payload` EIP-7934 guard:
        // a block at `MAX_RLP_BLOCK_SIZE + 1` bytes MUST be rejected with MaximumRlpSizeExceeded,
        // while a block at exact `MAX_RLP_BLOCK_SIZE` bytes succeeds.
        let mut exact_ctx = PayloadBuildContext::new(
            create_payload(&args, &store, Bytes::new()).unwrap(),
            &store,
            &blockchain.options.r#type,
        )
        .unwrap();
        let mut oversized_ctx = exact_ctx.clone();
        // Craft a single tx whose finalized serialized block length lands at exact MAX_RLP_BLOCK_SIZE.
        let base_final_len = {
            let mut tmp = exact_ctx.clone();
            blockchain.finalize_payload(&mut tmp).unwrap();
            tmp.payload.encode_to_vec().len()
        };
        let probe_large = make_eip1559_with_data(0, 1_000_000, 10, 99).0;
        let large_overhead = probe_large.length() - 1_000_000;
        // Empty tx list is 1 byte (0xc0); a >65535B tx list has a 4-byte prefix (0xfa + 3B),
        // and the outer block list prefix grows from 3B (0xf9 + 2B) to 4B (0xfa + 3B) => +4 bytes total.
        let exact_data_len = MAX_RLP_BLOCK_SIZE as usize - base_final_len - 4 - large_overhead;
        let exact_tx = make_eip1559_with_data(0, exact_data_len, 10, 99).0;
        exact_ctx.payload.body.transactions.push(exact_tx);
        blockchain
            .finalize_payload(&mut exact_ctx)
            .expect("finalize_payload must accept block at exact MAX_RLP_BLOCK_SIZE");
        assert_eq!(
            exact_ctx.payload.encode_to_vec().len(),
            MAX_RLP_BLOCK_SIZE as usize
        );

        let over_tx = make_eip1559_with_data(0, exact_data_len + 1, 10, 99).0;
        oversized_ctx.payload.body.transactions.push(over_tx);
        let err = blockchain
            .finalize_payload(&mut oversized_ctx)
            .expect_err("finalize_payload must reject block at MAX_RLP_BLOCK_SIZE + 1");
        assert!(
            matches!(
                err,
                ChainError::InvalidBlock(InvalidBlockError::MaximumRlpSizeExceeded(
                    limit,
                    actual
                )) if limit == MAX_RLP_BLOCK_SIZE && actual == MAX_RLP_BLOCK_SIZE + 1
            ),
            "expected MaximumRlpSizeExceeded(MAX_RLP_BLOCK_SIZE, MAX_RLP_BLOCK_SIZE + 1), got {err:?}"
        );
    }

    #[tokio::test]
    async fn rejected_tx_does_not_leak_payload_size_or_state_observational_invisibility() {
        let mut genesis = load_execution_api_genesis(true, false);
        genesis.config.osaka_time = Some(0);
        genesis.gas_limit = 700_000_000;
        let chain_id = genesis.config.chain_id;

        let make_tx = |nonce: u64, data_len: usize, tip: u64, gas_limit: u64, sig_s: u64| {
            let tx = Transaction::EIP1559Transaction(EIP1559Transaction {
                chain_id,
                nonce,
                max_priority_fee_per_gas: U256::from(tip),
                max_fee_per_gas: U256::from(1_000_000_000_000 + tip),
                gas_limit,
                to: TxKind::Call(Address::from_low_u64_be(0xdead)),
                value: U256::from(1u64),
                data: Bytes::from(vec![0u8; data_len]),
                access_list: Vec::new(),
                signature_y_parity: U256::zero(),
                signature_r: U256::from(1u64),
                signature_s: U256::from(sig_s),
                ..Default::default()
            });
            let sender = tx.sender(&NativeCrypto).expect("sender");
            (tx, sender)
        };

        // Prefix: 32 large valid txs (~8.0 MiB total) so the block is near MAX_RLP_BLOCK_SIZE.
        let mut prefix = Vec::new();
        for i in 0..32u64 {
            prefix.push(make_tx(0, 250_000, 1_000 - i, 16_500_000, 100 + i));
        }
        // Rejected tx: huge ~250 KiB calldata tx with nonce gap (nonce = 5, account nonce = 0)
        // and higher tip than suffix! If its bytes leaked into `context.payload_size`, the
        // suffix tx (~250 KiB) would be falsely starved by MAX_RLP_BLOCK_SIZE!
        let (rejected_tx, rejected_sender) = make_tx(5, 250_000, 500, 16_500_000, 200);
        // Suffix: valid ~250 KiB tx with lower tip than rejected_tx.
        let (suffix_tx, suffix_sender) = make_tx(0, 250_000, 100, 16_500_000, 300);

        let mut funded: Vec<(Address, U256)> = prefix
            .iter()
            .map(|(_, s)| (*s, U256::from(100_000_000_000_000_000_000u128)))
            .collect();
        funded.push((rejected_sender, U256::from(100_000_000_000_000_000_000u128)));
        funded.push((suffix_sender, U256::from(100_000_000_000_000_000_000u128)));

        let (bc_with_rejected, store_a, gen_a) = setup_blockchain(genesis.clone(), &funded).await;
        let (bc_clean, store_b, gen_b) = setup_blockchain(genesis, &funded).await;

        for (tx, sender) in &prefix {
            add_pool_tx(&bc_with_rejected, tx.clone(), *sender);
            add_pool_tx(&bc_clean, tx.clone(), *sender);
        }
        add_pool_tx(&bc_with_rejected, rejected_tx, rejected_sender);
        add_pool_tx(&bc_with_rejected, suffix_tx.clone(), suffix_sender);
        add_pool_tx(&bc_clean, suffix_tx, suffix_sender);

        let make_args = |parent| BuildPayloadArgs {
            parent,
            timestamp: 12,
            fee_recipient: Address::from_low_u64_be(0xfeed),
            random: H256::zero(),
            withdrawals: Some(vec![]),
            beacon_root: Some(H256::zero()),
            slot_number: Some(1),
            version: 4,
            elasticity_multiplier: ELASTICITY_MULTIPLIER,
            gas_ceil: 700_000_000,
        };
        let args_a = make_args(gen_a.hash());
        let args_b = make_args(gen_b.hash());

        let tpl_a = create_payload(&args_a, &store_a, Bytes::new()).unwrap();
        let tpl_b = create_payload(&args_b, &store_b, Bytes::new()).unwrap();

        let mut ctx_a =
            PayloadBuildContext::new(tpl_a, &store_a, &bc_with_rejected.options.r#type).unwrap();
        let mut ctx_b =
            PayloadBuildContext::new(tpl_b, &store_b, &bc_clean.options.r#type).unwrap();

        bc_with_rejected
            .apply_system_operations(&mut ctx_a)
            .unwrap();
        bc_clean.apply_system_operations(&mut ctx_b).unwrap();
        bc_with_rejected.fill_transactions(&mut ctx_a).unwrap();
        bc_clean.fill_transactions(&mut ctx_b).unwrap();

        // Check `payload_size` immediately after fill_transactions (before finalize_payload)
        // to prove rejected_tx leaked zero bytes!
        assert_eq!(ctx_a.payload_size, ctx_b.payload_size);
        assert_eq!(ctx_a.payload.body.transactions.len(), 33);
        assert_eq!(ctx_b.payload.body.transactions.len(), 33);

        bc_with_rejected.apply_withdrawals(&mut ctx_a).unwrap();
        bc_clean.apply_withdrawals(&mut ctx_b).unwrap();
        bc_with_rejected.extract_requests(&mut ctx_a).unwrap();
        bc_clean.extract_requests(&mut ctx_b).unwrap();
        bc_with_rejected.finalize_payload(&mut ctx_a).unwrap();
        bc_clean.finalize_payload(&mut ctx_b).unwrap();

        assert_eq!(ctx_a.payload_size, ctx_b.payload_size);
        assert_eq!(ctx_a.payload, ctx_b.payload);
        assert_eq!(ctx_a.receipts, ctx_b.receipts);
        assert_eq!(ctx_a.block_access_list, ctx_b.block_access_list);
        assert_eq!(ctx_a.block_value, ctx_b.block_value);
        assert_eq!(ctx_a.gas_used(), ctx_b.gas_used());
    }

    #[tokio::test]
    #[cfg(feature = "c-kzg")]
    async fn pre_osaka_payload_converts_v1_cell_proof_sidecar_to_valid_v0_blobs_bundle() {
        use ethrex_common::{
            types::{EIP4844Transaction, blobs_bundle::blob_from_bytes},
            validate_block_pre_execution,
        };

        // Prague genesis (osaka_time = None -> pre-Osaka).
        let genesis = load_execution_api_genesis(false, false);
        assert!(genesis.config.osaka_time.is_none());
        let chain_id = genesis.config.chain_id;

        let blob_v1 = blob_from_bytes(b"pre-osaka v1 cell proof blob".as_slice().into()).unwrap();
        let v1_bundle = BlobsBundle::create_from_blobs(&vec![blob_v1], Some(1)).unwrap();
        assert_eq!(v1_bundle.version, 1);
        assert_eq!(
            v1_bundle.proofs.len(),
            ethrex_common::types::CELLS_PER_EXT_BLOB
        );

        let blob_v0 = blob_from_bytes(b"pre-osaka v0 blob proof blob".as_slice().into()).unwrap();
        let v0_bundle = BlobsBundle::create_from_blobs(&vec![blob_v0], Some(0)).unwrap();
        assert_eq!(v0_bundle.version, 0);
        assert_eq!(v0_bundle.proofs.len(), 1);

        let tx_v1 = Transaction::EIP4844Transaction(EIP4844Transaction {
            chain_id,
            nonce: 0,
            max_priority_fee_per_gas: U256::from(20u64),
            max_fee_per_gas: U256::from(1_000_000_000_000u64),
            gas: 21_000,
            to: Address::from_low_u64_be(0xdead),
            value: U256::zero(),
            data: Bytes::new(),
            access_list: Vec::new(),
            max_fee_per_blob_gas: U256::from(1_000_000_000u64),
            blob_versioned_hashes: v1_bundle.generate_versioned_hashes(),
            signature_y_parity: U256::zero(),
            signature_r: U256::from(1u64),
            signature_s: U256::from(71u64),
            ..Default::default()
        });
        let sender_v1 = tx_v1.sender(&NativeCrypto).expect("sender_v1");

        let tx_v0 = Transaction::EIP4844Transaction(EIP4844Transaction {
            chain_id,
            nonce: 0,
            max_priority_fee_per_gas: U256::from(10u64),
            max_fee_per_gas: U256::from(1_000_000_000_000u64),
            gas: 21_000,
            to: Address::from_low_u64_be(0xdead),
            value: U256::zero(),
            data: Bytes::new(),
            access_list: Vec::new(),
            max_fee_per_blob_gas: U256::from(1_000_000_000u64),
            blob_versioned_hashes: v0_bundle.generate_versioned_hashes(),
            signature_y_parity: U256::zero(),
            signature_r: U256::from(1u64),
            signature_s: U256::from(72u64),
            ..Default::default()
        });
        let sender_v0 = tx_v0.sender(&NativeCrypto).expect("sender_v0");

        let (blockchain, store, genesis_header) = setup_blockchain(
            genesis,
            &[
                (sender_v1, U256::from(10_000_000_000_000_000_000u128)),
                (sender_v0, U256::from(10_000_000_000_000_000_000u128)),
            ],
        )
        .await;

        blockchain
            .mempool
            .add_blob_transaction(
                tx_v1.hash(&NativeCrypto),
                sender_v1,
                MempoolTransaction::new(tx_v1.clone(), sender_v1),
                v1_bundle.clone(),
                None,
                None,
            )
            .unwrap();
        blockchain
            .mempool
            .add_blob_transaction(
                tx_v0.hash(&NativeCrypto),
                sender_v0,
                MempoolTransaction::new(tx_v0.clone(), sender_v0),
                v0_bundle.clone(),
                None,
                None,
            )
            .unwrap();

        let tpl = make_template(&store, genesis_header.hash(), 12, None, Some(vec![]));
        let built = blockchain
            .build_payload(tpl)
            .expect("pre-Osaka Prague build with v1 + v0 blob txs must succeed");

        assert_eq!(built.payload.body.transactions.len(), 2);
        // BlobsBundleV1 invariant for getPayloadV3/V4: strictly version 0 with 1 valid
        // KZG blob proof per commitment (never 128 cell proofs or 129 mixed proofs!).
        assert_eq!(built.blobs_bundle.version, 0);
        assert_eq!(built.blobs_bundle.blobs.len(), 2);
        assert_eq!(built.blobs_bundle.commitments.len(), 2);
        assert_eq!(built.blobs_bundle.proofs.len(), 2);
        assert!(
            built.blobs_bundle.verify_kzg_proofs().is_ok(),
            "built pre-Osaka BlobsBundleV1 proofs must pass KZG blob-proof verification"
        );
        validate_block_pre_execution(
            &built.payload,
            &genesis_header,
            &store.get_chain_config(),
            ELASTICITY_MULTIPLIER,
        )
        .expect("pre-Osaka block must pass pre-execution validation");
    }

    #[tokio::test]
    #[cfg(feature = "c-kzg")]
    async fn amsterdam_without_explicit_osaka_time_preserves_v1_cell_proofs() {
        use ethrex_common::types::{EIP4844Transaction, blobs_bundle::blob_from_bytes};

        // Amsterdam activated with `osaka_time == None`: `config.fork(ts)` resolves to
        // `Fork::Amsterdam >= Fork::Osaka`, so the builder MUST keep v1 cell proofs
        // (never downgrading to v0) and enforce Osaka+ rules.
        let genesis = load_execution_api_genesis(true, false);
        assert!(genesis.config.osaka_time.is_none());
        assert!(genesis.config.fork(12) >= Fork::Osaka);
        let chain_id = genesis.config.chain_id;

        let blob = blob_from_bytes(b"amsterdam v1 cell proofs".as_slice().into()).unwrap();
        let v1_bundle = BlobsBundle::create_from_blobs(&vec![blob], Some(1)).unwrap();
        let tx = Transaction::EIP4844Transaction(EIP4844Transaction {
            chain_id,
            nonce: 0,
            max_priority_fee_per_gas: U256::from(20u64),
            max_fee_per_gas: U256::from(1_000_000_000_000u64),
            gas: 21_000,
            to: Address::from_low_u64_be(0xdead),
            value: U256::zero(),
            data: Bytes::new(),
            access_list: Vec::new(),
            max_fee_per_blob_gas: U256::from(1_000_000_000u64),
            blob_versioned_hashes: v1_bundle.generate_versioned_hashes(),
            signature_y_parity: U256::zero(),
            signature_r: U256::from(1u64),
            signature_s: U256::from(73u64),
            ..Default::default()
        });
        let sender = tx.sender(&NativeCrypto).expect("sender");

        let (blockchain, store, genesis_header) = setup_blockchain(
            genesis,
            &[(sender, U256::from(10_000_000_000_000_000_000u128))],
        )
        .await;
        blockchain
            .mempool
            .add_blob_transaction(
                tx.hash(&NativeCrypto),
                sender,
                MempoolTransaction::new(tx, sender),
                v1_bundle,
                None,
                None,
            )
            .unwrap();

        let tpl = make_template(&store, genesis_header.hash(), 12, Some(1), Some(vec![]));
        let built = blockchain
            .build_payload(tpl)
            .expect("Amsterdam build must preserve v1 cell proofs");
        assert_eq!(built.payload.body.transactions.len(), 1);
        assert_eq!(built.blobs_bundle.version, 1);
        assert_eq!(
            built.blobs_bundle.proofs.len(),
            ethrex_common::types::CELLS_PER_EXT_BLOB
        );
        assert!(built.blobs_bundle.verify_kzg_proofs().is_ok());
    }

    #[tokio::test]
    async fn explicit_blob_build_ignores_matching_mempool_sidecars() {
        use ethrex_common::types::{EIP4844Transaction, kzg_commitment_to_versioned_hash};

        let mut genesis = load_execution_api_genesis(true, false);
        genesis.config.osaka_time = Some(0);
        let chain_id = genesis.config.chain_id;

        let commitment_full = [1u8; 48];
        let commitment_elided = [2u8; 48];
        let tx_full = Transaction::EIP4844Transaction(EIP4844Transaction {
            chain_id,
            nonce: 0,
            max_priority_fee_per_gas: U256::from(20u64),
            max_fee_per_gas: U256::from(1_000_000_000_000u64),
            gas: 21_000,
            to: Address::from_low_u64_be(0xdead),
            value: U256::zero(),
            data: Bytes::new(),
            access_list: Vec::new(),
            max_fee_per_blob_gas: U256::from(1_000_000_000u64),
            blob_versioned_hashes: vec![kzg_commitment_to_versioned_hash(&commitment_full)],
            signature_y_parity: U256::zero(),
            signature_r: U256::from(1u64),
            signature_s: U256::from(74u64),
            ..Default::default()
        });
        let sender_full = tx_full.sender(&NativeCrypto).expect("sender_full");

        let tx_elided = Transaction::EIP4844Transaction(EIP4844Transaction {
            chain_id,
            nonce: 0,
            max_priority_fee_per_gas: U256::from(20u64),
            max_fee_per_gas: U256::from(1_000_000_000_000u64),
            gas: 21_000,
            to: Address::from_low_u64_be(0xdead),
            value: U256::zero(),
            data: Bytes::new(),
            access_list: Vec::new(),
            max_fee_per_blob_gas: U256::from(1_000_000_000u64),
            blob_versioned_hashes: vec![kzg_commitment_to_versioned_hash(&commitment_elided)],
            signature_y_parity: U256::zero(),
            signature_r: U256::from(1u64),
            signature_s: U256::from(75u64),
            ..Default::default()
        });
        let sender_elided = tx_elided.sender(&NativeCrypto).expect("sender_elided");

        let (blockchain, store, genesis_header) = setup_blockchain(
            genesis,
            &[
                (sender_full, U256::from(10_000_000_000_000_000_000u128)),
                (sender_elided, U256::from(10_000_000_000_000_000_000u128)),
            ],
        )
        .await;

        // Seed the mempool with:
        // 1. A matching full v0 (post-Osaka incompatible!) sidecar for `tx_full`
        // 2. A matching incomplete elided sidecar (0 cells held) for `tx_elided`
        let full_hash = tx_full.hash(&NativeCrypto);
        let elided_hash = tx_elided.hash(&NativeCrypto);
        blockchain
            .mempool
            .add_blob_transaction(
                full_hash,
                sender_full,
                MempoolTransaction::new(tx_full.clone(), sender_full),
                BlobsBundle {
                    blobs: vec![[0u8; ethrex_common::types::BYTES_PER_BLOB]],
                    commitments: vec![commitment_full],
                    proofs: vec![[0u8; 48]],
                    version: 0,
                },
                None,
                None,
            )
            .unwrap();
        blockchain
            .mempool
            .add_blob_transaction(
                elided_hash,
                sender_elided,
                MempoolTransaction::new(tx_elided.clone(), sender_elided),
                BlobsBundle {
                    blobs: vec![],
                    commitments: vec![commitment_elided],
                    proofs: vec![[0u8; 48]; ethrex_common::types::CELLS_PER_EXT_BLOB],
                    version: 1,
                },
                None,
                None,
            )
            .unwrap();

        let tpl = make_template(&store, genesis_header.hash(), 12, Some(1), Some(vec![]));
        let built = blockchain
            .build_payload_with_transactions(tpl, vec![tx_full, tx_elided])
            .expect("explicit build must ignore mempool sidecars and succeed deterministically");

        assert_eq!(built.payload.body.transactions.len(), 2);
        assert!(
            built.blobs_bundle.is_empty(),
            "explicit build must leave blobs_bundle empty even when mempool holds sidecars"
        );
        assert_eq!(
            built.payload.header.blob_gas_used,
            Some(2 * u64::from(GAS_PER_BLOB))
        );
        // Mempool must remain untouched (v0 tx not evicted by explicit build).
        assert!(blockchain.mempool.contains_tx(full_hash).unwrap());
        assert!(blockchain.mempool.contains_tx(elided_hash).unwrap());
    }

    /// [`signed_eip1559_tx`] with a tip that need not fit in a `u64`.
    fn signed_wide_tip_tx(chain_id: u64, gas_limit: u64, tip: U256) -> (Transaction, Address) {
        let tx = Transaction::EIP1559Transaction(EIP1559Transaction {
            chain_id,
            max_priority_fee_per_gas: tip,
            max_fee_per_gas: tip + 1_000_000_000_000u64,
            gas_limit,
            to: TxKind::Call(Address::from_low_u64_be(0xdead)),
            signature_r: U256::from(1u64),
            signature_s: U256::from(1u64),
            ..Default::default()
        });
        let sender = tx.sender(&NativeCrypto).expect("recover the sender");
        (tx, sender)
    }

    #[tokio::test]
    async fn builder_orders_and_values_tips_above_u64() {
        let genesis = load_execution_api_genesis(false, false);
        let chain_id = genesis.config.chain_id;
        let two_pow_64 = U256::from(u64::MAX) + 1;
        // Added from the lowest tip to the highest. Truncated to their low 64 bits these
        // are 1000, 7 and 5, and saturated the last two tie, both of which reorder them.
        let tips = [U256::from(1000), two_pow_64 + 7, two_pow_64 * 2 + 5];
        let txs = tips.map(|tip| signed_wide_tip_tx(chain_id, 21_000, tip));
        let funded: Vec<_> = txs
            .iter()
            .map(|(_, sender)| (*sender, U256::from(10).pow(U256::from(30))))
            .collect();
        let (blockchain, store, genesis_header) = setup_blockchain(genesis, &funded).await;
        for (tx, sender) in txs.clone() {
            add_pool_tx(&blockchain, tx, sender);
        }

        let template = make_template(&store, genesis_header.hash(), 12, None, Some(vec![]));
        let built = blockchain.build_payload(template).expect("build payload");

        let hash = |tx: &Transaction| tx.hash(&NativeCrypto);
        let included: Vec<_> = built.payload.body.transactions.iter().map(hash).collect();
        let by_tip: Vec<_> = txs.iter().rev().map(|(tx, _)| hash(tx)).collect();
        assert_eq!(included, by_tip);
        let total_tip = two_pow_64 * 3 + 1012;
        assert_eq!(built.block_value, U256::from(21_000) * total_tip);
    }

    #[tokio::test]
    async fn block_value_overflow_skips_the_tx_and_leaves_the_context_unchanged() {
        let genesis = load_execution_api_genesis(false, false);
        let chain_id = genesis.config.chain_id;
        // The gas limit is above the 21,000 gas spent: the bound holds for all of it.
        let (high, high_sender) = signed_wide_tip_tx(chain_id, 30_000, U256::from(100));
        let (low, low_sender) = signed_wide_tip_tx(chain_id, 21_000, U256::from(1));
        let balance = U256::from(10).pow(U256::from(20));
        let (blockchain, store, genesis_header) =
            setup_blockchain(genesis, &[(high_sender, balance), (low_sender, balance)]).await;
        let template = make_template(&store, genesis_header.hash(), 12, None, Some(vec![]));
        let mut context =
            PayloadBuildContext::new(template, &store, &blockchain.options.r#type).unwrap();
        blockchain.apply_system_operations(&mut context).unwrap();

        // Room for one wei less than the tx could add.
        context.block_value = U256::MAX - U256::from(30_000 * 100 - 1);
        let before = (
            context.block_value,
            context.remaining_gas,
            context.cumulative_gas_spent,
            context.block_regular_gas_used,
        );
        let head = HeadTransaction {
            tx: MempoolTransaction::new(high.clone(), high_sender),
            tip: U256::from(100),
        };
        let error = blockchain
            .apply_tx_to_payload(head.clone(), &mut context)
            .unwrap_err();
        assert!(error.to_string().contains("block value"), "got {error}");
        let after = (
            context.block_value,
            context.remaining_gas,
            context.cumulative_gas_spent,
            context.block_regular_gas_used,
        );
        assert_eq!(after, before);
        assert!(!context.is_vm_poisoned());
        assert!(context.payload.body.transactions.is_empty());
        assert!(context.receipts.is_empty());

        // The build goes on without it: a tx whose tip fits is still selected.
        add_pool_tx(&blockchain, high.clone(), high_sender);
        add_pool_tx(&blockchain, low.clone(), low_sender);
        context.block_value = U256::MAX - U256::from(21_000);
        blockchain.fill_transactions(&mut context).unwrap();
        assert_eq!(context.payload.body.transactions, vec![low]);
        assert_eq!(context.block_value, U256::MAX);

        // With room for all of its gas the same tx is applied, from its untouched nonce.
        context.block_value = U256::MAX - U256::from(30_000 * 100);
        blockchain.apply_tx_to_payload(head, &mut context).unwrap();
        assert_eq!(context.payload.body.transactions.last(), Some(&high));
        assert_eq!(
            context.block_value,
            U256::MAX - U256::from((30_000 - 21_000) * 100)
        );
    }

    #[tokio::test]
    async fn amsterdam_failed_undo_last_tx_poisons_context_and_aborts_build() {
        let mut genesis = load_execution_api_genesis(true, false);
        genesis.config.osaka_time = Some(0);
        let chain_id = genesis.config.chain_id;

        let (tx1, sender1) = signed_eip1559_tx(chain_id, 0, 21_000, 100);
        let tx2 = Transaction::EIP1559Transaction(EIP1559Transaction {
            chain_id,
            nonce: 0,
            max_priority_fee_per_gas: U256::from(50u64),
            max_fee_per_gas: U256::from(1_000_000_000_050u64),
            gas_limit: 21_000,
            to: TxKind::Call(Address::from_low_u64_be(0xbeef)),
            value: U256::from(1u64),
            data: Bytes::new(),
            access_list: Vec::new(),
            signature_y_parity: U256::zero(),
            signature_r: U256::from(1u64),
            signature_s: U256::from(2u64),
            ..Default::default()
        });
        let sender2 = tx2.sender(&NativeCrypto).expect("sender2");

        let (blockchain, store, genesis_header) = setup_blockchain(
            genesis,
            &[
                (sender1, U256::from(10_000_000_000_000_000_000u128)),
                (sender2, U256::from(10_000_000_000_000_000_000u128)),
            ],
        )
        .await;
        let tx1_hash = tx1.hash(&NativeCrypto);
        add_pool_tx(&blockchain, tx1.clone(), sender1);
        add_pool_tx(&blockchain, tx2.clone(), sender2);

        let tpl = make_template(&store, genesis_header.hash(), 12, Some(1), Some(vec![]));

        // Real L1 `undo_last_tx()` failure after post-execution 2D gas overflow
        // (L1 executes without BackupHook so `undo_last_tx()` returns Err) MUST poison
        // the context, abort immediately, and refuse to select further txs or finalize.
        let mut poisoned_ctx =
            PayloadBuildContext::new(tpl, &store, &blockchain.options.r#type).unwrap();
        blockchain
            .apply_system_operations(&mut poisoned_ctx)
            .unwrap();
        poisoned_ctx.block_regular_gas_used = poisoned_ctx.payload.header.gas_limit - 1;

        let head1 = HeadTransaction {
            tx: MempoolTransaction::new(tx1, sender1),
            tip: U256::from(100u64),
        };
        let err = apply_plain_transaction(&head1, &mut poisoned_ctx).unwrap_err();
        assert!(
            err.to_string().contains("fatal tx rollback failure"),
            "expected fatal rollback failure error, got: {err}"
        );
        assert!(poisoned_ctx.is_vm_poisoned());
        assert!(poisoned_ctx.payload.body.transactions.is_empty());

        // Subsequent `fill_transactions`, `apply_tx_to_payload`, and `finalize_payload` MUST
        // all fail closed on the poisoned context without touching tx2 or sealing a block —
        // even when the mempool is empty!
        assert!(blockchain.fill_transactions(&mut poisoned_ctx).is_err());
        let empty_bc = Arc::new(Blockchain::default_with_store(store));
        assert!(empty_bc.fill_transactions(&mut poisoned_ctx).is_err());
        let head2 = HeadTransaction {
            tx: MempoolTransaction::new(tx2, sender2),
            tip: U256::from(50u64),
        };
        assert!(
            blockchain
                .apply_tx_to_payload(head2, &mut poisoned_ctx)
                .is_err()
        );
        assert!(blockchain.finalize_payload(&mut poisoned_ctx).is_err());
        assert!(poisoned_ctx.payload.body.transactions.is_empty());
        assert!(
            blockchain.mempool.contains_tx(tx1_hash).unwrap(),
            "tx1 must not be evicted on rollback failure"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn speculative_rebuild_preserves_monotone_block_value_and_keeps_upgrading() {
        let genesis = load_execution_api_genesis(false, false);
        let chain_id = genesis.config.chain_id;
        let (tx0, sender0) = signed_eip1559_tx(chain_id, 0, 21_000, 100);
        let (tx1, sender1) = signed_eip1559_tx(chain_id, 1, 21_000, 100);
        let (tx2, sender2) = signed_eip1559_tx(chain_id, 2, 21_000, 100);

        let (blockchain, store, genesis_header) = setup_blockchain(
            genesis,
            &[
                (sender0, U256::from(10_000_000_000_000_000_000u128)),
                (sender1, U256::from(10_000_000_000_000_000_000u128)),
                (sender2, U256::from(10_000_000_000_000_000_000u128)),
            ],
        )
        .await;

        // Pre-seed tx0 so the initial populated candidate has block_value = 21_000 * 100 = 2_100_000.
        add_pool_tx(&blockchain, tx0, sender0);

        struct ReleaseFlagOnDrop(Arc<AtomicBool>);
        impl Drop for ReleaseFlagOnDrop {
            fn drop(&mut self) {
                self.0.store(true, AtomicOrd::Release);
            }
        }

        let clock = Arc::new(FakePayloadClock::new(0));
        let tracker = new_test_tracker();
        let spec_calls = Arc::new(AtomicUsize::new(0));
        let spec_calls_hook = Arc::clone(&spec_calls);
        let call1_done = Arc::new(tokio::sync::Notify::new());
        let call1_done_hook = Arc::clone(&call1_done);
        let call2_entered = Arc::new(tokio::sync::Notify::new());
        let call2_entered_hook = Arc::clone(&call2_entered);
        let release_call2 = Arc::new(AtomicBool::new(false));
        let _release_call2_guard = ReleaseFlagOnDrop(Arc::clone(&release_call2));
        let release_call2_hook = Arc::clone(&release_call2);

        let runtime = PayloadBuildRuntime {
            clock: Arc::clone(&clock) as Arc<dyn PayloadClock>,
            speculative_permits: Arc::new(Semaphore::new(1)),
            worker_tracker: Arc::clone(&tracker),
            slot_duration: L1_SLOT_DURATION,
            rebuild_interval: Duration::from_secs(1),
            admission_margin: SLOT_END_ADMISSION_MARGIN,
            baseline_timeout: INITIAL_BASELINE_BUILD_TIMEOUT,
            initial_hook: None,
            speculative_hook: Some(Arc::new(move |bc, blk, cancel, deadline| {
                let n = spec_calls_hook.fetch_add(1, AtomicOrd::SeqCst) + 1;
                if n == 2 {
                    // Entering rebuild #2 proves rebuild #1's publication decision
                    // inside `run_speculative_rebuilds` has strictly completed. Pause
                    // in a cancellation-aware loop so the test can deterministically
                    // inspect `task.latest` before rebuild #2 publishes without risking
                    // a deadlock if an assertion fails.
                    call2_entered_hook.notify_one();
                    while !release_call2_hook.load(AtomicOrd::Acquire) && !cancel.is_cancelled() {
                        std::thread::sleep(Duration::from_millis(2));
                    }
                    if cancel.is_cancelled() {
                        return Ok(SpeculativeBuildOutcome::Cancelled);
                    }
                }
                let mut res =
                    match bc.build_payload_speculative_with_deadline(blk, cancel, deadline)? {
                        SpeculativeBuildOutcome::Built(built) => *built,
                        SpeculativeBuildOutcome::Cancelled => {
                            return Ok(SpeculativeBuildOutcome::Cancelled);
                        }
                    };
                if n == 1 {
                    // Simulate a speculative rebuild with strictly LOWER block_value.
                    res.block_value = U256::from(1u64);
                    call1_done_hook.notify_one();
                } else {
                    // Simulate a subsequent speculative rebuild with strictly HIGHER block_value.
                    res.block_value = U256::from(99_999_999u64);
                }
                Ok(SpeculativeBuildOutcome::Built(Box::new(res)))
            })),
        };

        let tpl = make_template(&store, genesis_header.hash(), 12, None, Some(vec![]));
        blockchain
            .clone()
            .initiate_payload_build_with_runtime(tpl, 985, runtime)
            .await
            .expect("initiate_payload_build");

        let initial_value = {
            let guard = blockchain.payloads.lock().await;
            guard
                .iter()
                .find_map(|(id, e)| {
                    if *id == 985
                        && let PayloadOrTask::Task(t) = e
                    {
                        Some(t.latest.block_value)
                    } else {
                        None
                    }
                })
                .expect("payload 985 registered")
        };
        assert_eq!(initial_value, U256::from(2_100_000u64));

        // Trigger speculative rebuild #1 (which returns lower block_value = 1).
        add_pool_tx(&blockchain, tx1, sender1);
        tokio::time::timeout(Duration::from_secs(3), call1_done.notified())
            .await
            .expect("speculative rebuild #1 ran");

        // Advance past rebuild_interval and add tx2 so `run_speculative_rebuilds`
        // finishes rebuild #1's publication decision and enters rebuild #2.
        clock.advance(Duration::from_secs(2));
        add_pool_tx(&blockchain, tx2, sender2);
        tokio::time::timeout(Duration::from_secs(3), call2_entered.notified())
            .await
            .expect("speculative rebuild #2 must enter after rebuild #1 publication completes");

        // Deterministically inspect `task.latest` AFTER rebuild #1's publication finished
        // and BEFORE rebuild #2 returns. Release the worker unconditionally before asserting.
        let value_after_lower = {
            let guard = blockchain.payloads.lock().await;
            guard
                .iter()
                .find_map(|(id, e)| {
                    if *id == 985
                        && let PayloadOrTask::Task(t) = e
                    {
                        Some(t.latest.block_value)
                    } else {
                        None
                    }
                })
                .expect("payload 985 still registered")
        };
        release_call2.store(true, AtomicOrd::Release);
        assert_eq!(
            value_after_lower, initial_value,
            "lower-value speculative rebuild must NEVER downgrade retained block_value"
        );

        tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                let val = {
                    let guard = blockchain.payloads.lock().await;
                    guard.iter().find_map(|(id, e)| {
                        if *id == 985
                            && let PayloadOrTask::Task(t) = e
                        {
                            Some(t.latest.block_value)
                        } else {
                            None
                        }
                    })
                };
                if val == Some(U256::from(99_999_999u64)) {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("higher-value speculative rebuild #2 must upgrade retained block_value");

        let final_payload = blockchain.get_payload(985).await.expect("get_payload 985");
        assert_eq!(final_payload.block_value, U256::from(99_999_999u64));
        assert_eq!(spec_calls.load(AtomicOrd::SeqCst), 2);
        assert!(
            blockchain
                .cancel_and_drain_payload_builds_with_tracker(&tracker, Duration::from_secs(2))
                .await
        );
    }

    /// P1-11 end-to-end test on Format v6 (`EngineType::EthrexDb`):
    /// (1) Build candidate payload #1 on parent `P` (non-publishing) -> exact Yellow Paper state_root.
    /// (2) Build competing candidate payload #2 on same parent `P` -> distinct exact state_root.
    /// (3) Canonical `ethrexdb` DB is completely untouched at `P`.
    /// (4) Execute & commit canonical block `B` (= candidate #2) on `P` via `add_block` ->
    ///     100% bit-identical state_root, followed by clean build & commit of follow-up block `B+1`!
    #[cfg(feature = "ethrexdb")]
    #[tokio::test]
    async fn ethrexdb_v6_build_payload_preview_is_non_publishing_and_canonical_commit_matches() {
        use ethrex_common::types::{Genesis, Withdrawal};
        use std::path::Path;

        let dir = tempfile::tempdir().expect("tempdir");
        let genesis_path = Path::new(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../fixtures/genesis/execution-api.json"
        ));
        let genesis = Genesis::try_from(genesis_path).expect("load execution-api genesis fixture");
        use ethrex_storage::StoreConfig;
        let mut store = Store::new_with_config(
            dir.path(),
            EngineType::EthrexDbHybrid,
            StoreConfig {
                history_cache_size: 32 * 1024 * 1024,
                ..Default::default()
            },
        )
        .expect("open EthrexDbHybrid store");
        assert!(store.is_inline_merkle_v2());
        store
            .add_initial_state(genesis)
            .await
            .expect("add_initial_state on EthrexDb");
        let blockchain = Blockchain::default_with_store(store.clone());

        let genesis_header = store
            .get_block_header(0)
            .expect("read genesis header")
            .expect("genesis header exists");
        let parent_hash = genesis_header.hash();
        let parent_root = genesis_header.state_root;
        assert_eq!(
            store.inline_merkle_v2_head_block(),
            Some((0, parent_hash, parent_root))
        );

        // (1) Build candidate payload #1 on parent P (non-publishing) with withdrawal to 0x11..11
        let args_1 = BuildPayloadArgs {
            parent: parent_hash,
            timestamp: genesis_header.timestamp + 12,
            fee_recipient: Address::from_slice(&[0x11; 20]),
            random: H256::from([0x01; 32]),
            withdrawals: Some(vec![Withdrawal {
                index: 0,
                validator_index: 1,
                address: Address::from_slice(&[0x11; 20]),
                amount: 1_000_000,
            }]),
            beacon_root: Some(H256::from([0xAA; 32])),
            slot_number: None,
            version: 1,
            elasticity_multiplier: ELASTICITY_MULTIPLIER,
            gas_ceil: DEFAULT_BUILDER_GAS_CEIL,
        };
        let tpl_1 = create_payload(&args_1, &store, Bytes::new()).expect("create_payload #1");
        let cand_1 = blockchain
            .build_payload(tpl_1)
            .expect("build_payload #1 on EthrexDb v6")
            .payload;
        assert_ne!(cand_1.header.state_root, parent_root);

        // (2) Build competing candidate payload #2 on the exact SAME parent P with withdrawal to 0x22..22
        let args_2 = BuildPayloadArgs {
            parent: parent_hash,
            timestamp: genesis_header.timestamp + 12,
            fee_recipient: Address::from_slice(&[0x22; 20]),
            random: H256::from([0x02; 32]),
            withdrawals: Some(vec![Withdrawal {
                index: 0,
                validator_index: 2,
                address: Address::from_slice(&[0x22; 20]),
                amount: 2_500_000,
            }]),
            beacon_root: Some(H256::from([0xBB; 32])),
            slot_number: None,
            version: 1,
            elasticity_multiplier: ELASTICITY_MULTIPLIER,
            gas_ceil: DEFAULT_BUILDER_GAS_CEIL,
        };
        let tpl_2 = create_payload(&args_2, &store, Bytes::new()).expect("create_payload #2");
        let cand_2 = blockchain
            .build_payload(tpl_2)
            .expect("build_payload #2 on EthrexDb v6")
            .payload;
        assert_ne!(cand_2.header.state_root, parent_root);
        assert_ne!(cand_2.header.state_root, cand_1.header.state_root);

        // (3) Canonical EthrexDb state MUST remain completely untouched at parent P!
        assert_eq!(
            store.inline_merkle_v2_head_block(),
            Some((0, parent_hash, parent_root))
        );
        assert!(
            store
                .get_account_state_by_root(parent_root, Address::from_slice(&[0x11; 20]))
                .expect("read candidate 1 recipient at parent")
                .is_none(),
            "unpicked candidate #1 must not pollute canonical DB"
        );
        assert!(
            store
                .get_account_state_by_root(parent_root, Address::from_slice(&[0x22; 20]))
                .expect("read candidate 2 recipient at parent")
                .is_none(),
            "unpicked candidate #2 must not pollute canonical DB"
        );

        // (4) Execute & commit canonical block B (= candidate #2) via `add_block` -> bit-identical state_root!
        let block_b_hash = cand_2.hash();
        let block_b_root = cand_2.header.state_root;
        blockchain
            .add_block(cand_2.clone())
            .expect("add_block canonical B must match build_payload state_root bit-identically");
        store
            .forkchoice_update(vec![], 1, block_b_hash, None, None)
            .await
            .expect("FCU to B");
        assert_eq!(
            store.inline_merkle_v2_head_block(),
            Some((1, block_b_hash, block_b_root))
        );

        // (5) Build & commit follow-up block B+1 on top of B -> succeeds cleanly!
        let args_3 = BuildPayloadArgs {
            parent: block_b_hash,
            timestamp: cand_2.header.timestamp + 12,
            fee_recipient: Address::from_slice(&[0x33; 20]),
            random: H256::from([0x03; 32]),
            withdrawals: Some(vec![Withdrawal {
                index: 1,
                validator_index: 3,
                address: Address::from_slice(&[0x33; 20]),
                amount: 3_000_000,
            }]),
            beacon_root: Some(H256::from([0xCC; 32])),
            slot_number: None,
            version: 1,
            elasticity_multiplier: ELASTICITY_MULTIPLIER,
            gas_ceil: DEFAULT_BUILDER_GAS_CEIL,
        };
        let tpl_3 = create_payload(&args_3, &store, Bytes::new()).expect("create_payload B+1");
        let block_b1 = blockchain
            .build_payload(tpl_3)
            .expect("build_payload B+1 on EthrexDb v6")
            .payload;
        let block_b1_hash = block_b1.hash();
        let block_b1_root = block_b1.header.state_root;
        assert_ne!(block_b1_root, block_b_root);
        // Canonical head is still B before add_block(B+1)!
        assert_eq!(
            store.inline_merkle_v2_head_block(),
            Some((1, block_b_hash, block_b_root))
        );
        blockchain
            .add_block(block_b1)
            .expect("add_block B+1 must succeed with bit-identical state_root");
        assert_eq!(
            store.inline_merkle_v2_head_block(),
            Some((2, block_b1_hash, block_b1_root))
        );
        assert_eq!(
            store.ira_pin_counts(),
            (0, 0),
            "no IraReadArena pin leaks after EthrexDb v6 block execution"
        );
    }

    /// Verifies genuine end-to-end forced-OFF vs forced-ON EthrexDb v6 block execution on an
    /// identical transaction-bearing block (stateful SSTORE/SLOAD contract calls + EOA transfers +
    /// access lists) via `add_block_pipeline_bounded_verified`, plus single-worker Rayon pool
    /// deadlock safety (`warm_block`) and `(0, 0)` RAII pin accounting.
    #[cfg(feature = "ethrexdb")]
    #[tokio::test]
    async fn ethrexdb_v6_ira_arena_on_off_block_equivalence_and_zero_pin_leaks() {
        use ethrex_common::types::{
            Block, BlockBody, EIP1559Transaction, Genesis, GenesisAccount, Transaction, TxKind,
            Withdrawal,
        };
        use ethrex_crypto::NativeCrypto;
        use ethrex_storage::StoreConfig;
        use ethrex_vm::VmDatabase;
        use std::collections::BTreeMap;
        use std::path::Path;
        use std::sync::atomic::AtomicBool;

        let genesis_path = Path::new(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../fixtures/genesis/execution-api.json"
        ));
        let mut genesis =
            Genesis::try_from(genesis_path).expect("load execution-api genesis fixture");
        let chain_id = genesis.config.chain_id;

        // Stateful contract: reads slot 0, adds 1, writes back to slot 0 and slot 1.
        // PUSH1 0x00 SLOAD PUSH1 0x01 ADD DUP1 PUSH1 0x00 SSTORE PUSH1 0x01 SSTORE STOP
        let contract_addr = Address::from_low_u64_be(0xCAFE_BABE);
        let contract_code = Bytes::from_static(&[
            0x60, 0x00, 0x54, 0x60, 0x01, 0x01, 0x80, 0x60, 0x00, 0x55, 0x60, 0x01, 0x55, 0x00,
        ]);
        let mut initial_storage = BTreeMap::new();
        initial_storage.insert(U256::zero(), U256::from(10u64));
        genesis.alloc.insert(
            contract_addr,
            GenesisAccount {
                code: contract_code,
                storage: initial_storage,
                balance: U256::from(1_000_000u64),
                nonce: 1,
            },
        );

        let mut txs = Vec::with_capacity(12);
        for i in 0u64..12 {
            let is_contract = i % 2 == 0;
            let tx = Transaction::EIP1559Transaction(EIP1559Transaction {
                chain_id,
                nonce: 0,
                max_priority_fee_per_gas: U256::from(1_000_000_000u64),
                max_fee_per_gas: U256::from(100_000_000_000u64),
                gas_limit: 100_000,
                to: TxKind::Call(if is_contract {
                    contract_addr
                } else {
                    Address::from_low_u64_be(0x5000 + i)
                }),
                value: U256::from(100 + i),
                data: if is_contract {
                    Bytes::from_static(&[0xde, 0xad, 0xbe, 0xef])
                } else {
                    Bytes::new()
                },
                access_list: if is_contract {
                    vec![(contract_addr, vec![H256::zero(), H256::from_low_u64_be(1)])]
                } else {
                    Vec::new()
                },
                signature_y_parity: U256::zero(),
                signature_r: U256::from(1u64),
                signature_s: U256::from(1 + i),
                ..Default::default()
            });
            let sender = tx
                .sender(&NativeCrypto)
                .expect("synthetic ECDSA sender recovery");
            genesis.alloc.insert(
                sender,
                GenesisAccount {
                    code: Bytes::new(),
                    storage: BTreeMap::new(),
                    balance: U256::from(10_000_000_000_000_000_000u128),
                    nonce: 0,
                },
            );
            txs.push(tx);
        }

        let dir_off = tempfile::tempdir().expect("tempdir off");
        let dir_on = tempfile::tempdir().expect("tempdir on");
        let cfg = StoreConfig {
            history_cache_size: 32 * 1024 * 1024,
            ..Default::default()
        };
        let mut store_off =
            Store::new_with_config(dir_off.path(), EngineType::EthrexDbHybrid, cfg.clone())
                .expect("open store_off");
        let mut store_on = Store::new_with_config(dir_on.path(), EngineType::EthrexDbHybrid, cfg)
            .expect("open store_on");
        store_off
            .add_initial_state(genesis.clone())
            .await
            .expect("init store_off");
        store_on
            .add_initial_state(genesis)
            .await
            .expect("init store_on");

        // Force Ira OFF on store_off and forced ON + recommended on store_on.
        store_off.set_ira_arena_override(Some(false), Some(false));
        store_on.set_ira_arena_override(Some(true), Some(true));

        let bc_off = Blockchain::default_with_store(store_off.clone());
        let bc_on = Blockchain::default_with_store(store_on.clone());

        let genesis_header = store_off
            .get_block_header(0)
            .expect("header")
            .expect("genesis");
        let parent_hash = genesis_header.hash();

        for tx in &txs {
            bc_off
                .add_transaction_to_pool(tx.clone())
                .await
                .expect("add tx");
        }
        let fee_recipient = Address::from_slice(&[0x44; 20]);
        let withdrawal_addr = Address::from_slice(&[0x55; 20]);
        let args = BuildPayloadArgs {
            parent: parent_hash,
            timestamp: genesis_header.timestamp + 12,
            fee_recipient,
            random: H256::from([0x09; 32]),
            withdrawals: Some(vec![Withdrawal {
                index: 0,
                validator_index: 7,
                address: withdrawal_addr,
                amount: 4_200_000,
            }]),
            beacon_root: Some(H256::from([0xDD; 32])),
            slot_number: None,
            version: 1,
            elasticity_multiplier: ELASTICITY_MULTIPLIER,
            gas_ceil: DEFAULT_BUILDER_GAS_CEIL,
        };
        let tpl = create_payload(&args, &store_off, Bytes::new()).expect("tpl");
        let built = bc_off.build_payload(tpl).expect("build block").payload;
        assert_eq!(built.body.transactions.len(), 12, "all 12 txs included");

        // Verify direct IraReadArena view lifecycle & pin invariants on store_on.
        {
            let vm_db_off = crate::vm::StoreVmDatabase::new_with_unshared_state_view(
                store_off.clone(),
                genesis_header.clone(),
            )
            .expect("vm_db_off");
            let vm_db_on = crate::vm::StoreVmDatabase::new_with_unshared_state_view(
                store_on.clone(),
                genesis_header.clone(),
            )
            .expect("vm_db_on");
            assert!(!vm_db_off.supports_ira_read_arena());
            assert!(vm_db_on.supports_ira_read_arena());
            assert!(vm_db_on.ira_arena_recommended());

            let (pw0, mw0, ph0, dh0) = store_on.ira_detailed_activity_counts();
            let cancel = AtomicBool::new(false);
            vm_db_on
                .prepare_ira_primary(
                    &[contract_addr, fee_recipient],
                    &[(contract_addr, H256::zero())],
                    &cancel,
                )
                .expect("prepare_ira_primary");
            assert_eq!(store_on.ira_pin_counts(), (1, 1));
            let mixed = vm_db_on
                .get_mixed_state_batch_counted_with_root_hints(
                    &[contract_addr, fee_recipient],
                    &[(contract_addr, H256::zero())],
                    false,
                    Some(&cancel),
                )
                .expect("mixed");
            assert!(mixed.is_some());
            assert_eq!(
                vm_db_on.get_account_state(contract_addr).expect("on"),
                vm_db_off.get_account_state(contract_addr).expect("off")
            );
            let (pw1, mw1, ph1, dh1) = store_on.ira_detailed_activity_counts();
            assert!(
                pw1 > pw0 || mw1 > mw0,
                "prepare_ira_primary must record an Ira primary wave (before=({pw0},{mw0}), after=({pw1},{mw1}))"
            );
            assert!(
                ph1.saturating_add(dh1) > ph0.saturating_add(dh0),
                "reads after prepare_ira_primary must consume Ira arena hits (before=({ph0},{dh0}), after=({ph1},{dh1}))"
            );
            vm_db_on.cancel_ira_arena();
            assert!(vm_db_on.is_ira_arena_cancelled());
            assert_eq!(store_on.ira_pin_counts(), (0, 1));
        }
        assert_eq!(store_on.ira_pin_counts(), (0, 0));

        // Verify single-worker Rayon pool calling `LEVM::warm_block` with Ira forced ON never deadlocks.
        {
            let pool = rayon::ThreadPoolBuilder::new()
                .num_threads(1)
                .build()
                .expect("1-thread rayon pool");
            let vm_db = crate::vm::StoreVmDatabase::new_with_unshared_state_view(
                store_on.clone(),
                genesis_header.clone(),
            )
            .expect("vm_db 1t");
            let caching = std::sync::Arc::new(ethrex_levm::db::CachingDatabase::new(
                std::sync::Arc::new(Box::new(vm_db) as ethrex_vm::DynVmDatabase),
                false,
            ));
            let cancel = AtomicBool::new(false);
            let blk_ref = Block {
                header: built.header.clone(),
                body: BlockBody {
                    transactions: built.body.transactions.clone(),
                    ommers: built.body.ommers.clone(),
                    withdrawals: built.body.withdrawals.clone(),
                },
            };
            pool.install(|| {
                ethrex_vm::backends::levm::LEVM::warm_block(
                    &blk_ref,
                    caching,
                    ethrex_vm::backends::VMType::L1,
                    &NativeCrypto,
                    &cancel,
                    None,
                    None,
                    true,
                    None,
                    None,
                )
                .expect("1-thread rayon warm_block must not deadlock");
            });
            assert_eq!(store_on.ira_pin_counts(), (0, 0));
        }

        // Exercise the non-Rayon `LEVM::warm_block` concurrent `ira-feeder` + Wave-1 path (where
        // `ira-feeder` runs asynchronously alongside Wave-1 without blocking warm-store latency),
        // verifying clean completion and zero leaked pins under concurrent teardown.
        {
            let vm_db = crate::vm::StoreVmDatabase::new_with_unshared_state_view(
                store_on.clone(),
                genesis_header.clone(),
            )
            .expect("vm_db warm_block");
            let caching = std::sync::Arc::new(ethrex_levm::db::CachingDatabase::new(
                std::sync::Arc::new(Box::new(vm_db) as ethrex_vm::DynVmDatabase),
                false,
            ));
            let cancel = AtomicBool::new(false);
            let blk_ref = Block {
                header: built.header.clone(),
                body: BlockBody {
                    transactions: built.body.transactions.clone(),
                    ommers: built.body.ommers.clone(),
                    withdrawals: built.body.withdrawals.clone(),
                },
            };
            ethrex_vm::backends::levm::LEVM::warm_block(
                &blk_ref,
                caching,
                ethrex_vm::backends::VMType::L1,
                &NativeCrypto,
                &cancel,
                None,
                None,
                true,
                None,
                None,
            )
            .expect("non-rayon warm_block with Ira forced ON must succeed");
            assert_eq!(store_on.ira_pin_counts(), (0, 0));
        }

        assert_eq!(store_off.ira_detailed_activity_counts(), (0, 0, 0, 0));

        // Execute the EXACT same 12-tx block through the full production pipeline on both stores!
        bc_off
            .add_block_pipeline_bounded_verified(built.clone(), None, 64)
            .expect("pipeline off");
        bc_on
            .add_block_pipeline_bounded_verified(built.clone(), None, 64)
            .expect("pipeline on");
        let blk_hash_fcu = built.hash();
        store_off
            .wait_for_persistence_idle()
            .await
            .expect("idle off");
        store_on.wait_for_persistence_idle().await.expect("idle on");
        store_off
            .forkchoice_update(vec![], 1, blk_hash_fcu, None, None)
            .await
            .expect("fcu off");
        store_on
            .forkchoice_update(vec![], 1, blk_hash_fcu, None, None)
            .await
            .expect("fcu on");

        assert_eq!(
            store_off.ira_detailed_activity_counts(),
            (0, 0, 0, 0),
            "forced-OFF store must perform zero Ira arena activity"
        );

        // Compare canonical post-state: state_root, receipts, and contract storage slots!
        assert_eq!(
            store_off.inline_merkle_v2_head_block(),
            store_on.inline_merkle_v2_head_block(),
            "forced-ON and forced-OFF EthrexDb v6 pipeline must produce bit-identical state roots"
        );
        let blk_hash = built.hash();
        let post_off = crate::vm::StoreVmDatabase::new_with_unshared_state_view(
            store_off.clone(),
            built.header.clone(),
        )
        .expect("post_off");
        let post_on = crate::vm::StoreVmDatabase::new_with_unshared_state_view(
            store_on.clone(),
            built.header.clone(),
        )
        .expect("post_on");
        assert_eq!(
            post_off
                .get_storage_slot(contract_addr, H256::zero())
                .expect("s0 off"),
            Some(U256::from(16u64)),
            "6 stateful contract txs increment slot 0 from 10 -> 16"
        );
        assert_eq!(
            post_on
                .get_storage_slot(contract_addr, H256::zero())
                .expect("s0 on"),
            post_off
                .get_storage_slot(contract_addr, H256::zero())
                .expect("s0 off")
        );
        assert_eq!(
            post_on
                .get_storage_slot(contract_addr, H256::from_low_u64_be(1))
                .expect("s1 on"),
            post_off
                .get_storage_slot(contract_addr, H256::from_low_u64_be(1))
                .expect("s1 off")
        );
        for tx_idx in 0u64..12 {
            let r_on = store_on.get_receipt(1, tx_idx).await.expect("r on");
            let r_off = store_off.get_receipt(1, tx_idx).await.expect("r off");
            assert!(r_on.is_some(), "receipt {tx_idx} must exist");
            assert_eq!(r_on, r_off, "receipt {tx_idx} must match bit-identically");
        }
        assert_eq!(
            built.header.state_root,
            store_on
                .get_block_header_by_hash(blk_hash)
                .expect("h")
                .expect("h")
                .state_root
        );
        drop(post_off);
        drop(post_on);

        assert_eq!(store_off.ira_pin_counts(), (0, 0));
        assert_eq!(store_on.ira_pin_counts(), (0, 0));
    }

    /// Verifies end-to-end Amsterdam EIP-7928 BAL-enabled EthrexDb v6 pipeline execution with
    /// `IraReadArena` forced OFF vs forced ON (`prepare_ira_from_bal`):
    /// - OFF performs zero Ira arena waves/hits (`(0, 0, 0, 0)`).
    /// - ON synchronously prepares a primary wave from BAL (`primary_waves > 0`) AND actively
    ///   serves reads from it (`primary_hits > 0`).
    /// - Both produce 100% bit-identical state roots, all 12 receipts, post-state storage slots,
    ///   returned BALs, and `(0, 0)` RAII pin counts.
    #[cfg(feature = "ethrexdb")]
    #[tokio::test]
    async fn ethrexdb_v6_ira_arena_bal_on_off_equivalence_and_zero_pin_leaks() {
        use ethrex_common::types::{
            EIP1559Transaction, GenesisAccount, Transaction, TxKind, Withdrawal,
        };
        use ethrex_crypto::NativeCrypto;
        use ethrex_storage::StoreConfig;
        use ethrex_vm::VmDatabase;
        use std::collections::BTreeMap;

        let mut genesis = load_execution_api_genesis(true, false);
        let chain_id = genesis.config.chain_id;

        // Stateful contract: increments slot 0 by 1 and mirrors to slot 1.
        let contract_addr = Address::from_low_u64_be(0xCAFE_BA10);
        let contract_code = Bytes::from_static(&[
            0x60, 0x00, 0x54, 0x60, 0x01, 0x01, 0x80, 0x60, 0x00, 0x55, 0x60, 0x01, 0x55, 0x00,
        ]);
        let mut initial_storage = BTreeMap::new();
        initial_storage.insert(U256::zero(), U256::from(10u64));
        genesis.alloc.insert(
            contract_addr,
            GenesisAccount {
                code: contract_code,
                storage: initial_storage,
                balance: U256::from(1_000_000u64),
                nonce: 1,
            },
        );

        let mut txs = Vec::with_capacity(12);
        for i in 0u64..12 {
            let is_contract = i % 2 == 0;
            let tx = Transaction::EIP1559Transaction(EIP1559Transaction {
                chain_id,
                nonce: 0,
                max_priority_fee_per_gas: U256::from(1_000_000_000u64),
                max_fee_per_gas: U256::from(100_000_000_000u64),
                gas_limit: 500_000,
                to: TxKind::Call(if is_contract {
                    contract_addr
                } else {
                    Address::from_low_u64_be(0x6000 + i)
                }),
                value: U256::from(100 + i),
                data: if is_contract {
                    Bytes::from_static(&[0xba, 0x1a, 0xce, 0x55])
                } else {
                    Bytes::new()
                },
                access_list: Vec::new(),
                signature_y_parity: U256::zero(),
                signature_r: U256::from(1u64),
                signature_s: U256::from(101 + i),
                ..Default::default()
            });
            let sender = tx
                .sender(&NativeCrypto)
                .expect("synthetic ECDSA sender recovery");
            genesis.alloc.insert(
                sender,
                GenesisAccount {
                    code: Bytes::new(),
                    storage: BTreeMap::new(),
                    balance: U256::from(10_000_000_000_000_000_000u128),
                    nonce: 0,
                },
            );
            txs.push(tx);
        }

        let dir_off = tempfile::tempdir().expect("tempdir bal off");
        let dir_on = tempfile::tempdir().expect("tempdir bal on");
        let cfg = StoreConfig {
            history_cache_size: 32 * 1024 * 1024,
            ..Default::default()
        };
        let mut store_off =
            Store::new_with_config(dir_off.path(), EngineType::EthrexDbHybrid, cfg.clone())
                .expect("open store_off");
        let mut store_on = Store::new_with_config(dir_on.path(), EngineType::EthrexDbHybrid, cfg)
            .expect("open store_on");
        store_off
            .add_initial_state(genesis.clone())
            .await
            .expect("init store_off");
        store_on
            .add_initial_state(genesis)
            .await
            .expect("init store_on");

        store_off.set_ira_arena_override(Some(false), Some(false));
        store_on.set_ira_arena_override(Some(true), Some(true));

        let bc_off = Blockchain::default_with_store(store_off.clone());
        let bc_on = Blockchain::default_with_store(store_on.clone());

        let genesis_header = store_off
            .get_block_header(0)
            .expect("header")
            .expect("genesis");
        let parent_hash = genesis_header.hash();

        for tx in &txs {
            bc_off
                .add_transaction_to_pool(tx.clone())
                .await
                .expect("add tx");
        }
        let args = BuildPayloadArgs {
            parent: parent_hash,
            timestamp: genesis_header.timestamp + 12,
            fee_recipient: Address::from_slice(&[0x44; 20]),
            random: H256::from([0x19; 32]),
            withdrawals: Some(vec![Withdrawal {
                index: 0,
                validator_index: 9,
                address: Address::from_slice(&[0x55; 20]),
                amount: 3_100_000,
            }]),
            beacon_root: Some(H256::from([0xEE; 32])),
            slot_number: Some(1),
            version: 1,
            elasticity_multiplier: ELASTICITY_MULTIPLIER,
            gas_ceil: DEFAULT_BUILDER_GAS_CEIL,
        };
        let tpl = create_payload(&args, &store_off, Bytes::new()).expect("tpl");
        let built_res = bc_off.build_payload(tpl).expect("build amsterdam block");
        let built = built_res.payload;
        let bal = built_res
            .block_access_list
            .expect("Amsterdam block must produce an EIP-7928 BlockAccessList");
        assert_eq!(built.body.transactions.len(), 12);
        assert!(!bal.accounts().is_empty());

        let bal = std::sync::Arc::new(bal);
        let bal_off = bc_off
            .add_block_pipeline_bounded_verified(
                built.clone(),
                Some(std::sync::Arc::clone(&bal)),
                64,
            )
            .expect("bal pipeline off");
        let bal_on = bc_on
            .add_block_pipeline_bounded_verified(
                built.clone(),
                Some(std::sync::Arc::clone(&bal)),
                64,
            )
            .expect("bal pipeline on");
        let blk_hash = built.hash();
        store_off
            .wait_for_persistence_idle()
            .await
            .expect("idle off");
        store_on.wait_for_persistence_idle().await.expect("idle on");
        store_off
            .forkchoice_update(vec![], 1, blk_hash, None, None)
            .await
            .expect("fcu off");
        store_on
            .forkchoice_update(vec![], 1, blk_hash, None, None)
            .await
            .expect("fcu on");

        assert_eq!(
            store_off.ira_detailed_activity_counts(),
            (0, 0, 0, 0),
            "forced-OFF BAL store must perform zero Ira arena activity"
        );
        let (pw_on, _mw_on, ph_on, dh_on) = store_on.ira_detailed_activity_counts();
        assert!(
            pw_on > 0,
            "forced-ON BAL pipeline must install a primary wave via prepare_ira_from_bal (pw={pw_on})"
        );
        assert!(
            ph_on.saturating_add(dh_on) > 0,
            "forced-ON BAL pipeline must consume prepared Ira arena entries (ph={ph_on}, dh={dh_on})"
        );

        assert_eq!(bal_on, bal_off, "returned BALs must match identically");
        let stored_bal_off = store_off
            .get_block_access_list(blk_hash)
            .expect("get_block_access_list off")
            .expect("persisted BAL off must exist");
        let stored_bal_on = store_on
            .get_block_access_list(blk_hash)
            .expect("get_block_access_list on")
            .expect("persisted BAL on must exist");
        assert_eq!(
            stored_bal_on, stored_bal_off,
            "persisted BALs must match bit-identically across forced-ON and forced-OFF"
        );
        assert_eq!(
            stored_bal_on, *bal,
            "persisted BAL must match the original supplied EIP-7928 BAL"
        );
        assert_eq!(
            stored_bal_on.compute_hash(&NativeCrypto),
            built
                .header
                .block_access_list_hash
                .expect("amsterdam block_access_list_hash"),
            "persisted BAL hash must match block header commitment"
        );
        let hdr_on = store_on
            .get_block_header_by_hash(blk_hash)
            .expect("hdr on")
            .expect("hdr on present");
        let hdr_off = store_off
            .get_block_header_by_hash(blk_hash)
            .expect("hdr off")
            .expect("hdr off present");
        assert_eq!(
            hdr_on.block_access_list_hash,
            hdr_off.block_access_list_hash
        );
        assert!(hdr_on.block_access_list_hash.is_some());
        assert_eq!(
            store_off.inline_merkle_v2_head_block(),
            store_on.inline_merkle_v2_head_block(),
            "forced-ON and forced-OFF BAL pipeline must produce bit-identical state roots"
        );
        let post_off = crate::vm::StoreVmDatabase::new_with_unshared_state_view(
            store_off.clone(),
            built.header.clone(),
        )
        .expect("post_off");
        let post_on = crate::vm::StoreVmDatabase::new_with_unshared_state_view(
            store_on.clone(),
            built.header.clone(),
        )
        .expect("post_on");
        assert_eq!(
            post_off
                .get_storage_slot(contract_addr, H256::zero())
                .expect("s0 off"),
            Some(U256::from(16u64))
        );
        assert_eq!(
            post_on
                .get_storage_slot(contract_addr, H256::zero())
                .expect("s0 on"),
            post_off
                .get_storage_slot(contract_addr, H256::zero())
                .expect("s0 off")
        );
        assert_eq!(
            post_on
                .get_storage_slot(contract_addr, H256::from_low_u64_be(1))
                .expect("s1 on"),
            post_off
                .get_storage_slot(contract_addr, H256::from_low_u64_be(1))
                .expect("s1 off")
        );
        for tx_idx in 0u64..12 {
            let r_on = store_on.get_receipt(1, tx_idx).await.expect("r on");
            let r_off = store_off.get_receipt(1, tx_idx).await.expect("r off");
            assert!(r_on.is_some(), "BAL receipt {tx_idx} must exist");
            assert_eq!(
                r_on, r_off,
                "BAL receipt {tx_idx} must match bit-identically"
            );
        }
        drop(post_off);
        drop(post_on);

        assert_eq!(store_off.ira_pin_counts(), (0, 0));
        assert_eq!(store_on.ira_pin_counts(), (0, 0));
    }
}
