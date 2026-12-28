//! Mempool-driven state pre-warming.
//!
//! After each imported block, speculatively executes top-of-mempool
//! transactions against the new head state during the idle inter-slot gap,
//! refreshing as new transactions arrive until the next block lands or the
//! slot boundary passes. The warmth reaches the next block four ways: the
//! decoded per-slot `CachingDatabase` is handed to `execute_block_pipeline`
//! when the parent state and fork match (see `Blockchain::prewarmed`),
//! per-transaction speculative execution results are staged in
//! `PrewarmedTxMap` (reused only after validating the recorded read set,
//! including balance floors, against the block's actual committed state, and
//! discarded on any mismatch), the reads
//! populate the persistent caches underneath (RocksDB block cache, code
//! cache), and `warm_dirty_trie_nodes_chunked` prepares authenticated, owned
//! decoded trie nodes for the dirty accounts' and storage slots' trie paths
//! via `Store::prepare_decoded_trie_handoff` so the merkleizer consumes
//! decoded nodes directly. Strictly read-only against storage: speculative
//! writes never mutate persistent or canonical state, so a wrong prediction
//! costs wasted background CPU/I/O, never incorrect state.

#[cfg(feature = "rayon")]
use crate::PrewarmedEntry;
use crate::{Blockchain, BlockchainType};
#[cfg(feature = "rayon")]
use ethrex_common::H256;
use ethrex_common::seeded_hash::SeededHashMap;
#[cfg(feature = "rayon")]
use ethrex_common::seeded_hash::SeededHashSet;
#[cfg(any(feature = "rayon", test))]
use ethrex_common::types::Transaction;
use ethrex_common::types::{BlockHeader, MempoolTransaction};
use ethrex_common::{Address, U256};
#[cfg(feature = "rayon")]
use ethrex_crypto::NativeCrypto;
#[cfg(feature = "rayon")]
use std::ops::ControlFlow;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
#[cfg(feature = "rayon")]
use std::time::Instant;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
#[cfg(feature = "rayon")]
use tracing::info;
use tracing::warn;

/// Maximum idle grace after a slot's warming deadline before evicting an unconsumed
/// `PrewarmedEntry` (2 slots = 24 s covers normal arrival + a single missed slot while
/// guaranteeing pinned RocksDB snapshots never leak indefinitely if imports pause or
/// collect witnesses).
#[cfg(feature = "rayon")]
const PREWARM_IDLE_EVICT_GRACE_SECS: u64 = 2 * SLOT_DURATION_SECS;

/// Mainnet slot duration, used to compute the warming deadline (the next
/// slot boundary, one slot after the parent's timestamp).
const SLOT_DURATION_SECS: u64 = 12;

/// Warm up to this multiple of the parent block's gas limit worth of
/// mempool txs per warming snapshot (the initial pass and each delta).
/// 3x covers >99% of includable public mempool transactions while halving
/// inter-slot CPU/memory churn compared to 6x.
#[cfg_attr(not(feature = "rayon"), allow(dead_code))]
const GAS_BUDGET_MULTIPLIER: u64 = 3;

/// Stop warming this many seconds before the next slot boundary on hybrid/low-core
/// hosts (`effective_fast_cpus() <= 12`). Set to `0` to match larger servers:
/// `prewarm_pool_threads` is already bounded (`2` threads on 6-core hosts), the slot
/// boundary (`parent_timestamp + 12s`) precedes typical block arrival (~1–2s into the
/// slot), and `BlockWorkerChannel::send` cancels any in-flight pass upon payload enqueue.
const PREWARM_STOP_BEFORE_SLOT_SECS_NUC: u64 = 0;

/// Warming deadline for the child slot (`parent_timestamp + SLOT_DURATION_SECS` on all
/// hosts when `PREWARM_STOP_BEFORE_SLOT_SECS_NUC == 0`) so prewarming covers late-slot
/// mempool arrivals while still finishing before the block arrives (~1–2s into the slot)
/// and cancelling on payload enqueue via `BlockWorkerChannel::send`.
fn next_slot_deadline_unix(parent_timestamp: u64) -> u64 {
    let stop_before = if ethrex_common::utils::effective_fast_cpus() <= 12 {
        PREWARM_STOP_BEFORE_SLOT_SECS_NUC
    } else {
        0
    };
    parent_timestamp
        .saturating_add(SLOT_DURATION_SECS)
        .saturating_sub(stop_before)
}

/// Gas budget multiplier for the primary (highest-fee) prewarm tier (`1.25x` parent gas limit).
/// Warming and trie-sweeping this tier before the `1.25x..3x` overflow tier guarantees that
/// top-fee transactions likely to land in the next block get first claim on `PrewarmedTxMap`
/// and `PrewarmedTrieHandoff` budgets (`24,576` nodes / `40 MiB`) instead of being crowded
/// out by low-fee tail transactions.
#[cfg_attr(not(feature = "rayon"), allow(dead_code))]
const PRIMARY_TIER_GAS_NUMERATOR: u64 = 5;
#[cfg_attr(not(feature = "rayon"), allow(dead_code))]
const PRIMARY_TIER_GAS_DENOMINATOR: u64 = 4;

#[cfg(feature = "rayon")]
type WarmTxGroup = Vec<(MempoolTransaction, Address)>;

/// Splits a fee-ordered, sender-grouped `warm_set` into `(primary, overflow)` at the first
/// sender-group boundary whose cumulative gas limit reaches `primary_gas_budget`, never
/// splitting a sender's contiguous nonce chain across tiers.
#[cfg(feature = "rayon")]
fn split_warm_set_primary_tier(
    mut warm_set: WarmTxGroup,
    primary_gas_budget: u64,
) -> (WarmTxGroup, WarmTxGroup) {
    if warm_set.is_empty() || primary_gas_budget == 0 {
        return (warm_set, Vec::new());
    }
    let mut gas_acc: u64 = 0;
    let mut split_at = warm_set.len();
    let mut idx = 0usize;
    while idx < warm_set.len() {
        let sender = warm_set[idx].1;
        let mut end = idx + 1;
        while end < warm_set.len() && warm_set[end].1 == sender {
            end += 1;
        }
        for (mtx, _) in &warm_set[idx..end] {
            gas_acc = gas_acc.saturating_add(mtx.transaction().gas_limit());
        }
        if gas_acc >= primary_gas_budget {
            split_at = end;
            break;
        }
        idx = end;
    }
    if split_at >= warm_set.len() {
        (warm_set, Vec::new())
    } else {
        let overflow = warm_set.split_off(split_at);
        (warm_set, overflow)
    }
}

/// Picks the warm set from a mempool snapshot: sender groups in nonce order,
/// groups ordered by their head tx's effective tip, accumulating until
/// `gas_budget` (sum of gas limits) is crossed — the crossing tx is included
/// and the group it belongs to is truncated there. Ordering fidelity does
/// not matter for warming, only membership; senders are never interleaved.
/// Keeps `MempoolTransaction` (`Arc`-backed) rather than deep-cloning `Transaction`.
#[cfg_attr(not(feature = "rayon"), allow(dead_code))]
fn select_warm_set(
    txs_by_sender: SeededHashMap<Address, Vec<MempoolTransaction>>,
    base_fee: Option<u64>,
    gas_budget: u64,
) -> Vec<(MempoolTransaction, Address)> {
    let mut groups: Vec<(U256, Address, Vec<MempoolTransaction>)> = txs_by_sender
        .into_iter()
        .filter_map(|(sender, txs)| {
            let tip = txs.first()?.transaction().effective_gas_tip(base_fee)?;
            Some((tip, sender, txs))
        })
        .collect();
    groups.sort_by_key(|a| std::cmp::Reverse(a.0));

    let mut out = Vec::new();
    let mut gas_acc: u64 = 0;
    'outer: for (_, sender, txs) in groups {
        for mtx in txs {
            gas_acc = gas_acc.saturating_add(mtx.transaction().gas_limit());
            out.push((mtx, sender));
            if gas_acc >= gas_budget {
                break 'outer;
            }
        }
    }
    out
}

/// Per-pass cap on warmed txs per sender. Deep same-sender queues beyond
/// this depth cannot realistically land in the next block (they sit behind
/// their own predecessors), so warming them only inflates the warm volume.
/// This is a per-pass (per-snapshot) cap with no cross-pass accounting — see
/// [`cap_sender_depth`] — not a slot-level ceiling.
#[cfg_attr(not(feature = "rayon"), allow(dead_code))]
const MAX_WARMED_TXS_PER_SENDER_PER_PASS: usize = 16;

/// Keeps only a sender's ready contiguous nonce prefix starting at
/// `account_nonce`: drops stale txs (nonce below the account, e.g. mined but
/// not yet evicted) and stops at the first nonce gap, so every kept tx
/// validates in order against parent state. `txs` must be nonce-sorted
/// ascending (as `filter_transactions` returns them). Without this, the warm
/// set is padded with non-ready txs that all fail the nonce check — wasted
/// warming that never touches state.
#[cfg_attr(not(feature = "rayon"), allow(dead_code))]
fn trim_to_ready(txs: Vec<MempoolTransaction>, account_nonce: u64) -> Vec<MempoolTransaction> {
    let mut expected = account_nonce;
    let mut ready = Vec::new();
    for mtx in txs {
        let n = mtx.transaction().nonce();
        if n < expected {
            continue; // stale: at/below the account's current nonce
        }
        if n == expected {
            ready.push(mtx);
            expected += 1;
        } else {
            break; // nonce gap: remaining txs aren't executable yet
        }
    }
    ready
}

/// Chunk size for speculative batched RocksDB `multi_get` prefetch of unseen mempool sender
/// nonces in [`filter_ready_cached`]. Keeps each backend batch small enough to check
/// `should_stop()` frequently and admit on speculative shard queues so payload arrival is
/// never delayed behind prewarm reads.
#[cfg(feature = "rayon")]
const NONCE_PREFETCH_CHUNK_SIZE: usize = 64;

/// Trims each sender's snapshot to its ready contiguous prefix (see
/// [`trim_to_ready`]) using the account nonce from parent state, memoizing
/// immutable parent-state nonces (and unreadable-sender misses as `None`) across
/// delta ticks in `nonce_cache` so thousands of mempool senders — and any
/// transiently unreadable senders — are never re-probed on every tick.
///
/// When `db` supports cached batched account prefetches (e.g. [`CachingDatabase`]),
/// unseen senders are gathered incrementally in [`NONCE_PREFETCH_CHUNK_SIZE`] speculative
/// batches with `should_stop()` checked before each chunk before reading their nonces from
/// cache, replacing thousands of serial RocksDB point reads with sharded `multi_get` batches.
#[cfg(feature = "rayon")]
fn filter_ready_cached(
    mut txs_by_sender: SeededHashMap<Address, Vec<MempoolTransaction>>,
    db: &dyn ethrex_vm::backends::LevmDatabase,
    nonce_cache: &mut SeededHashMap<Address, Option<u64>>,
    should_stop: &dyn Fn() -> bool,
) -> SeededHashMap<Address, Vec<MempoolTransaction>> {
    use ethrex_vm::backends::LevmDatabase;

    if should_stop() {
        return SeededHashMap::default();
    }

    if db.caches_prefetched_accounts() && txs_by_sender.len() > 1 {
        let mut chunk = Vec::with_capacity(NONCE_PREFETCH_CHUNK_SIZE);
        for &sender in txs_by_sender.keys() {
            if should_stop() {
                return SeededHashMap::default();
            }
            if nonce_cache.contains_key(&sender) {
                continue;
            }
            chunk.push(sender);
            if chunk.len() == NONCE_PREFETCH_CHUNK_SIZE {
                // Best-effort speculative batch so foreground block-import reads always win
                // shard-read queue priority; transient chunk errors fall back to point reads.
                let _ = LevmDatabase::prefetch_accounts_batched(db, &chunk, true);
                chunk.clear();
            }
        }
        if chunk.len() > 1 && !should_stop() {
            let _ = LevmDatabase::prefetch_accounts_batched(db, &chunk, true);
        }
    }

    let mut cancelled = false;
    txs_by_sender.retain(|sender, txs| {
        if cancelled || should_stop() {
            cancelled = true;
            return false;
        }
        let nonce = if let Some(&cached) = nonce_cache.get(sender) {
            cached
        } else {
            let fetched = LevmDatabase::get_account_state(db, *sender)
                .ok()
                .map(|acc| acc.nonce);
            nonce_cache.insert(*sender, fetched);
            fetched
        };
        if let Some(account_nonce) = nonce {
            let taken = std::mem::take(txs);
            *txs = trim_to_ready(taken, account_nonce);
        }
        !txs.is_empty()
    });
    txs_by_sender
}

#[cfg(all(test, feature = "rayon"))]
fn filter_ready(
    txs_by_sender: SeededHashMap<Address, Vec<MempoolTransaction>>,
    db: &dyn ethrex_vm::backends::LevmDatabase,
) -> SeededHashMap<Address, Vec<MempoolTransaction>> {
    let mut nonce_cache = SeededHashMap::default();
    filter_ready_cached(txs_by_sender, db, &mut nonce_cache, &|| false)
}

/// Filters a selected `warm_set` down to sender groups whose selected tx-hash sequence differs
/// from what has already been warmed this slot (`warmed_senders`). Running after
/// `select_warm_set` guarantees that even a sender truncated by `gas_budget` is not re-warmed
/// repeatedly when its selected prefix is unchanged.
#[cfg(feature = "rayon")]
fn filter_delta_warm_set(
    warm_set: Vec<(MempoolTransaction, Address)>,
    warmed_senders: &SeededHashMap<Address, Vec<H256>>,
) -> Vec<(MempoolTransaction, Address)> {
    // `select_warm_set` emits each sender's txs contiguously, so group by runs of `sender`
    // and move retained entries out without cloning them again.
    let mut out = Vec::with_capacity(warm_set.len());
    let mut group: Vec<(MempoolTransaction, Address)> = Vec::new();
    let flush_group = |group: &mut Vec<(MempoolTransaction, Address)>,
                       out: &mut Vec<(MempoolTransaction, Address)>| {
        let Some(&(_, sender)) = group.first() else {
            return;
        };
        let unchanged = warmed_senders.get(&sender).is_some_and(|prev| {
            prev.len() == group.len()
                && group
                    .iter()
                    .zip(prev.iter())
                    .all(|((mtx, _), h)| mtx.transaction().hash(&NativeCrypto) == *h)
        });
        if unchanged {
            group.clear();
        } else {
            out.append(group);
        }
    };
    for item in warm_set {
        if group.first().is_some_and(|(_, s)| *s != item.1) {
            flush_group(&mut group, &mut out);
        }
        group.push(item);
    }
    flush_group(&mut group, &mut out);
    out
}

/// Records the exact ordered tx-hash prefix warmed for each sender in `warm_set`.
#[cfg(feature = "rayon")]
fn record_warmed_senders(
    warm_set: &[(MempoolTransaction, Address)],
    warmed_senders: &mut SeededHashMap<Address, Vec<H256>>,
) {
    let mut idx = 0usize;
    while idx < warm_set.len() {
        let sender = warm_set[idx].1;
        let mut end = idx + 1;
        while end < warm_set.len() && warm_set[end].1 == sender {
            end += 1;
        }
        let hashes: Vec<H256> = warm_set[idx..end]
            .iter()
            .map(|(mtx, _)| mtx.transaction().hash(&NativeCrypto))
            .collect();
        warmed_senders.insert(sender, hashes);
        idx = end;
    }
}

/// Truncates each sender's snapshot group to at most `cap` txs, preserving
/// nonce order. Every pass warms a sender's pending prefix from nonce 0, so
/// capping the per-snapshot group bounds the slot's per-sender depth with no
/// cross-pass accounting; senders left empty are removed.
#[cfg_attr(not(feature = "rayon"), allow(dead_code))]
fn cap_sender_depth(
    mut txs_by_sender: SeededHashMap<Address, Vec<MempoolTransaction>>,
    cap: usize,
) -> SeededHashMap<Address, Vec<MempoolTransaction>> {
    txs_by_sender.retain(|_, txs| {
        txs.truncate(cap);
        !txs.is_empty()
    });
    txs_by_sender
}

struct PrewarmCancel {
    cancelled: Arc<AtomicBool>,
    wait_mu: Mutex<()>,
    cvar: Condvar,
}

impl PrewarmCancel {
    fn new() -> Self {
        Self {
            cancelled: Arc::new(AtomicBool::new(false)),
            wait_mu: Mutex::new(()),
            cvar: Condvar::new(),
        }
    }

    #[cfg(feature = "rayon")]
    #[inline]
    fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Relaxed)
    }

    #[cfg(feature = "rayon")]
    fn cancel_flag(&self) -> Arc<AtomicBool> {
        self.cancelled.clone()
    }

    fn cancel(&self) {
        self.cancelled.store(true, Ordering::Release);
        let _guard = self.wait_mu.lock().unwrap_or_else(|e| e.into_inner());
        self.cvar.notify_all();
    }

    #[cfg(feature = "rayon")]
    fn sleep_or_cancel(&self, duration: Duration) {
        if self.is_cancelled() {
            return;
        }
        let guard = self.wait_mu.lock().unwrap_or_else(|e| e.into_inner());
        if self.is_cancelled() {
            return;
        }
        let _ = self.cvar.wait_timeout(guard, duration);
    }
}

// Fields are only read by `run_pass`, which is compiled out when the rayon
// feature is disabled; avoid a dead-code warning in
// that configuration, where the fields are still written by `trigger`.
#[cfg_attr(not(feature = "rayon"), allow(dead_code))]
struct PrewarmRequest {
    parent_header: BlockHeader,
    cancel: Arc<PrewarmCancel>,
    deadline_unix: u64,
}

/// What the handles of a [`MempoolPrewarmer`] tell its worker, and whether the worker still runs.
#[cfg_attr(not(feature = "rayon"), allow(dead_code))]
struct PrewarmState {
    /// The newest request the worker has not taken yet; a later one replaces it.
    request: Option<PrewarmRequest>,
    /// Cancel signal of the most recently triggered pass.
    current_cancel: Arc<PrewarmCancel>,
    /// Set once, for good: no pass is triggered afterwards.
    shutting_down: bool,
    worker_exited: bool,
}

/// State shared by the handles of a [`MempoolPrewarmer`] and its worker. One lock covers the
/// request, its cancel signal and the shutdown flag, so a pass triggered while shutdown begins
/// is either cancelled by it or never starts.
#[cfg_attr(not(feature = "rayon"), allow(dead_code))]
struct PrewarmControl {
    state: Mutex<PrewarmState>,
    /// Signalled when a request comes in, when shutdown begins and when the worker exits.
    changed: Condvar,
}

impl PrewarmControl {
    #[cfg(any(feature = "rayon", test))]
    fn new() -> Self {
        Self {
            state: Mutex::new(PrewarmState {
                request: None,
                current_cancel: Arc::new(PrewarmCancel::new()),
                shutting_down: false,
                worker_exited: false,
            }),
            changed: Condvar::new(),
        }
    }

    fn lock(&self) -> MutexGuard<'_, PrewarmState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Waits up to `idle` for a request, `None` if none comes in. Breaks once shutdown has begun.
    #[cfg(feature = "rayon")]
    fn next_request(&self, idle: Duration) -> ControlFlow<(), Option<PrewarmRequest>> {
        let (mut state, _) = self
            .changed
            .wait_timeout_while(self.lock(), idle, |state| {
                state.request.is_none() && !state.shutting_down
            })
            .unwrap_or_else(PoisonError::into_inner);
        if state.shutting_down {
            return ControlFlow::Break(());
        }
        ControlFlow::Continue(state.request.take())
    }

    /// Cancels the pass that runs, drops the one that waits and lets no other in.
    fn begin_shutdown(&self) -> MutexGuard<'_, PrewarmState> {
        let mut state = self.lock();
        state.shutting_down = true;
        state.request = None;
        state.current_cancel.cancel();
        self.changed.notify_all();
        state
    }
}

/// Reports the exit of the worker that holds it, however it exits.
#[cfg(feature = "rayon")]
struct PrewarmWorkerExit(Arc<PrewarmControl>);

#[cfg(feature = "rayon")]
impl Drop for PrewarmWorkerExit {
    fn drop(&mut self) {
        self.0.lock().worker_exited = true;
        self.0.changed.notify_all();
    }
}

/// Cloneable handle to cancel the passes of a [`MempoolPrewarmer`] and to stop it. It triggers no
/// pass, and keeping it alive does not keep the worker alive.
#[derive(Clone)]
pub struct PrewarmCancelHandle {
    control: Arc<PrewarmControl>,
}

impl std::fmt::Debug for PrewarmCancelHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PrewarmCancelHandle")
            .finish_non_exhaustive()
    }
}

impl PrewarmCancelHandle {
    /// Fires the cancel signal of the most recently triggered pass and wakes its
    /// idle poll sleep immediately so in-flight warming stops competing with an
    /// incoming payload.
    pub fn cancel_current(&self) {
        self.control.lock().current_cancel.cancel();
    }

    /// Stops the prewarmer for good: cancels the pass it runs, makes every later
    /// [`PrewarmHandle::trigger`] do nothing and has the worker drop the state it pins and exit.
    /// Does not wait for the worker (see [`Self::drain`]).
    pub fn begin_shutdown(&self) {
        drop(self.control.begin_shutdown());
    }

    /// Stops the prewarmer as [`Self::begin_shutdown`] does, and waits up to `timeout` for its
    /// worker to exit. Returns whether it has: the worker then holds no store and reads none.
    /// Blocks the calling thread.
    pub fn drain(&self, timeout: Duration) -> bool {
        let (state, _) = self
            .control
            .changed
            .wait_timeout_while(self.control.begin_shutdown(), timeout, |state| {
                !state.worker_exited
            })
            .unwrap_or_else(PoisonError::into_inner);
        state.worker_exited
    }
}

/// Triggers the passes of a [`MempoolPrewarmer`]. Dropping it stops the prewarmer, without
/// waiting for the worker to exit.
pub struct PrewarmHandle {
    control: Arc<PrewarmControl>,
}

impl Drop for PrewarmHandle {
    fn drop(&mut self) {
        drop(self.control.begin_shutdown());
    }
}

#[cfg_attr(not(feature = "rayon"), allow(dead_code))]
fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

impl PrewarmHandle {
    /// Returns a cloneable handle suitable for Auth-RPC ingress cancellation and for node
    /// shutdown, neither of which owns the prewarmer.
    pub fn cancel_handle(&self) -> PrewarmCancelHandle {
        PrewarmCancelHandle {
            control: Arc::clone(&self.control),
        }
    }

    /// Fires the cancel signal of the most recently triggered pass and wakes
    /// its idle poll sleep immediately so in-flight warming stops competing
    /// with execution and drops its `CachingDatabase` reference promptly.
    pub fn cancel_current(&self) {
        self.control.lock().current_cancel.cancel();
    }

    /// Queues a warming pass for the child of `parent_header` (the newly
    /// imported head), cancelling any previous pass and installing a fresh
    /// cancel signal as the current one. Does nothing once shutdown has begun.
    pub fn trigger(&self, parent_header: BlockHeader) {
        let cancel = Arc::new(PrewarmCancel::new());
        let deadline_unix = next_slot_deadline_unix(parent_header.timestamp);
        let mut state = self.control.lock();
        if state.shutting_down {
            return;
        }
        std::mem::replace(&mut state.current_cancel, cancel.clone()).cancel();
        state.request = Some(PrewarmRequest {
            parent_header,
            cancel,
            deadline_unix,
        });
        self.control.changed.notify_all();
    }
}

/// Sizes the inter-slot mempool prewarmer pool: kept compact (`<= 3` on hybrid/low-core NUCs for
/// PL1/turbo headroom, `<= 6` on high-core servers because prewarming runs across ~10s of idle
/// inter-slot time and finishes in <200 ms without spawning 16+ idle Rayon spin-wait threads).
#[cfg(feature = "rayon")]
fn prewarm_pool_threads(fast_cpus: usize) -> usize {
    if fast_cpus <= 12 {
        (fast_cpus / 3).clamp(1, 3)
    } else {
        (fast_cpus / 4).clamp(4, 6)
    }
}

pub struct MempoolPrewarmer;

impl MempoolPrewarmer {
    /// Spawns the prewarmer worker. Prewarming is L1-only: returns `None`
    /// silently on L2. Returns `None` with a warn when the build lacks rayon or
    /// the pool/worker-thread creation fails.
    pub fn spawn(blockchain: Arc<Blockchain>) -> Option<PrewarmHandle> {
        if !matches!(blockchain.options.r#type, BlockchainType::L1) {
            return None;
        }
        if !blockchain.options.mempool_prewarm_enabled {
            return None;
        }
        #[cfg(not(feature = "rayon"))]
        {
            warn!("Mempool prewarm requires the rayon feature; disabled");
            None
        }
        #[cfg(feature = "rayon")]
        {
            let max_workers = prewarm_pool_threads(ethrex_common::utils::effective_fast_cpus());
            Self::spawn_worker(blockchain, move |blockchain, req| {
                run_pass(blockchain, max_workers, req)
            })
        }
    }

    #[cfg(feature = "rayon")]
    fn spawn_worker(
        blockchain: Arc<Blockchain>,
        run_pass: impl Fn(&Blockchain, PrewarmRequest) + Send + 'static,
    ) -> Option<PrewarmHandle> {
        let control = Arc::new(PrewarmControl::new());
        let worker_control = Arc::clone(&control);
        std::thread::Builder::new()
            .name("mempool_prewarmer".to_string())
            .spawn(move || {
                // Reported once `run_worker` has returned, and so dropped its `Blockchain`.
                let _exit = PrewarmWorkerExit(Arc::clone(&worker_control));
                run_worker(&worker_control, blockchain, run_pass);
            })
            .inspect_err(|e| warn!("Mempool prewarm disabled: worker spawn failed: {e}"))
            .ok()?;
        Some(PrewarmHandle { control })
    }
}

/// Runs the requested passes one after another until shutdown.
#[cfg(feature = "rayon")]
fn run_worker(
    control: &PrewarmControl,
    blockchain: Arc<Blockchain>,
    run_pass: impl Fn(&Blockchain, PrewarmRequest),
) {
    let idle = Duration::from_secs(PREWARM_IDLE_EVICT_GRACE_SECS);
    while let ControlFlow::Continue(request) = control.next_request(idle) {
        let Some(req) = request else {
            blockchain
                .prewarmed
                .evict_expired(unix_now(), PREWARM_IDLE_EVICT_GRACE_SECS);
            continue;
        };
        // A panic inside a pass (speculating on arbitrary mempool txs) must not kill this
        // loop: the worker is the feature, and without it prewarming silently disables
        // itself for the rest of the process.
        if let Err(payload) =
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| run_pass(&blockchain, req)))
        {
            ethrex_vm::backends::levm::dispose_panic_payload(payload);
            warn!("Prewarm pass panicked; worker continuing");
        }
    }
    // Clear any retained entry off-lock so a `Blockchain` outliving the worker never keeps a
    // pinned RocksDB snapshot alive.
    blockchain.prewarmed.evict_expired(u64::MAX, 0);
}

#[cfg(feature = "rayon")]
fn run_pass(blockchain: &Blockchain, max_workers: usize, req: PrewarmRequest) {
    use crate::mempool::PendingTxFilter;
    use crate::vm::StoreVmDatabase;
    use ethrex_common::types::{
        ELASTICITY_MULTIPLIER, calc_excess_blob_gas, calculate_base_fee_per_gas,
    };
    use ethrex_vm::backends::CachingDatabase;
    use ethrex_vm::backends::VMType;
    use ethrex_vm::backends::levm::LEVM;
    use tracing::debug;

    if req.cancel.is_cancelled() || unix_now() >= req.deadline_unix {
        // Still evict any previously published expired entry off-lock so a stream of stale
        // requests (e.g. during catch-up or witness blocks) cannot keep an old snapshot pinned.
        blockchain
            .prewarmed
            .evict_expired(unix_now(), PREWARM_IDLE_EVICT_GRACE_SECS);
        debug!(
            "Prewarm pass for child of block {} skipped: stale at start",
            req.parent_header.number
        );
        return;
    }

    let start = Instant::now();
    let parent = &req.parent_header;

    // Predicted child base fee (same formula as the payload builder).
    let base_fee = calculate_base_fee_per_gas(
        parent.gas_limit,
        parent.gas_limit,
        parent.gas_used,
        parent.base_fee_per_gas.unwrap_or_default(),
        ELASTICITY_MULTIPLIER,
    );

    // Mempool snapshot filter. blob_fee: None on purpose — blob txs are
    // warmed like any other tx (the sidecar is not state), no fee gate needed.
    let filter = PendingTxFilter {
        base_fee,
        ..Default::default()
    };
    // Budget per warming snapshot; delta snapshots each get fresh headroom
    // (their size is naturally bounded by the slot's arrival rate).
    let gas_budget = GAS_BUDGET_MULTIPLIER.saturating_mul(parent.gas_limit);

    // Synthetic child header: clone the parent and override what the warm
    // path reads (fork selection by timestamp, base fee, blob fee inputs).
    // Approximation is fine — warming only needs plausible execution context.
    let config = blockchain.storage.get_chain_config();
    let mut header = parent.clone();
    // The clone carries the parent's cached hash; reset so any future
    // consumer recomputes it for the (different) synthetic child header.
    header.hash = Default::default();
    header.parent_hash = parent.hash();
    header.number = parent.number.saturating_add(1);
    header.timestamp = parent.timestamp.saturating_add(SLOT_DURATION_SECS);
    header.base_fee_per_gas = base_fee;
    header.gas_used = 0;
    if let Some(schedule) = config.get_fork_blob_schedule(header.timestamp) {
        let fork = config.fork(header.timestamp);
        let Some(excess_blob_gas) = calc_excess_blob_gas(parent, schedule, fork) else {
            debug!(
                "Prewarm pass for child of block {} skipped: no valid excess blob gas",
                parent.number
            );
            return;
        };
        header.excess_blob_gas = Some(excess_blob_gas);
        header.blob_gas_used = Some(0);
    }

    // DB stack pinned at the parent (head) state via an extendable snapshot view,
    // mirroring `add_block_pipeline_inner`: StoreVmDatabase(StateView) -> CachingDatabase.
    // Opening via `extendable_state_view` lets `add_block_pipeline_inner` reuse this exact
    // `Arc<StateView>` directly (skipping a throwaway RocksDB snapshot + `StoreVmDatabase` on
    // Core 0) whenever `(parent_hash, parent_state_root, fork)`, `commit_generation`, and flat-KV
    // generation still match and `can_extend_state_root` holds.
    // Capture the trie commit generation BEFORE any reads can populate `cache` so merkleization
    // and StateView reuse can verify no disk commit overlapped.
    let commit_generation = blockchain.storage.trie_commit_generation();
    let state_view = match blockchain.storage.extendable_state_view(parent.state_root) {
        Ok(Some(view)) => Arc::new(view),
        Ok(None) => {
            warn!("Prewarm pass skipped: state view unavailable");
            return;
        }
        Err(e) => {
            warn!("Prewarm pass skipped: state db unavailable: {e}");
            return;
        }
    };
    let vm_db = StoreVmDatabase::from_state_view(
        blockchain.storage.clone(),
        parent.clone(),
        Arc::clone(&state_view),
    );
    let inner: Arc<dyn ethrex_vm::backends::LevmDatabase> =
        Arc::new(Box::new(vm_db) as ethrex_vm::DynVmDatabase);
    // Concrete handle kept for `attach_flat_state`, `code_bytes`, and `PrewarmedEntry` handoff;
    // the erased clone feeds `warm_txs_capturing_with_writes`.
    let cache = Arc::new(CachingDatabase::new(
        inner,
        blockchain.options.precompile_cache_enabled,
    ));
    // Read through the flat state cache when it holds the parent state, filling it with
    // what the slot warms. The prewarmer never moves it: the next block's execution does.
    // Its hits are retained in the slot's own maps too so handoff to execution stays local.
    let warmed_fork = config.fork(header.timestamp);
    let flat_view =
        blockchain
            .flat_state
            .view_at_with_root(parent.hash(), parent.state_root, warmed_fork);
    if let Some(view) = &flat_view {
        cache.attach_flat_state(view.clone());
    }
    let cache_dyn: Arc<dyn ethrex_vm::backends::LevmDatabase> = cache.clone();

    // Publish the cache for handoff: `execute_block_pipeline` seeds the next
    // block's execution with it when the parent hash and fork match (see
    // `PrewarmedCache`). Re-check cancellation and deadline INSIDE the handoff
    // mutex so setup racing with `engine_newPayload` cannot publish a dead
    // pinned RocksDB snapshot, and drop any displaced entry strictly off-lock.
    if req.cancel.is_cancelled() || unix_now() >= req.deadline_unix {
        debug!(
            "Prewarm pass for child of block {} cancelled during setup; skipping publication",
            req.parent_header.number
        );
        return;
    }
    let prewarmed_txs = Arc::new(ethrex_vm::backends::levm::PrewarmedTxMap::new());
    let constrained_memory = ethrex_storage::detected_memory_limit_bytes()
        .is_some_and(|limit| limit <= ethrex_storage::CONSTRAINED_MEMORY_MAX_BYTES);
    // Reserve a bounded reclamation permit BEFORE publishing a trie handoff so neither
    // prewarm slot replacement nor block import can ever drop a populated handoff inline
    // when the reclamation worker is saturated.
    let published_handoff =
        crate::try_create_published_trie_handoff(parent.state_root, constrained_memory);
    let prewarmed_trie_nodes = published_handoff.as_ref().map(|p| p.handoff());
    let consumed_flag = Arc::new(AtomicBool::new(false));
    let (published, displaced) = if let Ok(mut slot) = blockchain.prewarmed.0.lock() {
        if req.cancel.is_cancelled() || unix_now() >= req.deadline_unix {
            (false, None)
        } else {
            let prev = slot.replace(PrewarmedEntry {
                parent_hash: parent.hash(),
                parent_state_root: parent.state_root,
                fork: warmed_fork,
                deadline_unix: req.deadline_unix,
                state_view: Some(state_view),
                cache: cache.clone(),
                flat_view,
                commit_generation,
                #[cfg(feature = "rayon")]
                prewarmed_txs: prewarmed_txs.clone(),
                #[cfg(feature = "rayon")]
                prewarmed_trie_nodes: published_handoff,
                #[cfg(feature = "rayon")]
                consumed: crate::PrewarmConsumedGuard(consumed_flag.clone()),
            });
            (true, prev)
        }
    } else {
        (false, None)
    };
    // Dropping `displaced` outside the slot lock runs `PublishedTrieHandoff::drop`, which
    // seals and submits any non-empty previous handoff via its pre-reserved permit.
    drop(displaced);
    if !published {
        debug!(
            "Prewarm pass for child of block {} cancelled during setup; skipping publication",
            req.parent_header.number
        );
        return;
    }

    let cancel = req.cancel.clone();
    let deadline = req.deadline_unix;
    // Full-resolution monotonic deadline matching `deadline_unix` so synchronous storage shard
    // admission, queue purging, and loop checks observe slot expiry at sub-second precision
    // without rounding up to the next whole second.
    let now_since_epoch = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or(Duration::ZERO);
    let remaining = Duration::from_secs(deadline).saturating_sub(now_since_epoch);
    let now = Instant::now();
    let sweep_policy = PrewarmTrieSweepPolicy::default();
    let (deadline_instant, sweep_deadline) = sweep_policy.deadlines(now, remaining);
    let deadline_reached =
        move || deadline_instant.map_or_else(|| unix_now() >= deadline, |dl| Instant::now() >= dl);
    // End the slot once its cache holds as much bytecode as the node's code cache is
    // configured to keep.
    let code_budget = blockchain.storage.code_cache_budget_bytes();
    let budget_cache = cache.clone();
    // Coarse stop check used between passes/ticks (checks cancel, import takeover/eviction,
    // deadline, and code budget).
    let consumed_coarse = consumed_flag.clone();
    let should_stop = move || {
        cancel.is_cancelled()
            || consumed_coarse.load(Ordering::Acquire)
            || deadline_reached()
            || budget_cache.code_bytes() >= code_budget
    };
    // Low-overhead stop check passed to LEVM's per-JUMP cancel hook: checks the cancel
    // flag, takeover flag, and code-byte budget on every jump (three atomic loads, ~1ns) and
    // samples the slot deadline every 1024 jumps via a thread-local counter so long speculative
    // transactions still honor all limits promptly without invoking the clock on every jump.
    thread_local! {
        static VM_JUMP_TICKS: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
    }
    let cancel_vm = req.cancel.clone();
    let consumed_vm = consumed_flag.clone();
    let budget_cache_vm = cache.clone();
    let vm_should_stop = move || {
        if cancel_vm.is_cancelled()
            || consumed_vm.load(Ordering::Relaxed)
            || budget_cache_vm.code_bytes() >= code_budget
        {
            return true;
        }
        let tick = VM_JUMP_TICKS.with(|c| {
            let next = c.get().wrapping_add(1);
            c.set(next);
            next
        });
        (tick & 1023) == 0 && deadline_reached()
    };

    // Per-sender ordered tx hashes already warmed this slot so delta ticks only execute
    // senders whose ready prefix actually changed (new tx arrival or replacement).
    let mut warmed_senders: SeededHashMap<Address, Vec<H256>> = Default::default();
    // Bounded slot-local cache of cryptographically verified `(tx_hash, sender)` records so
    // newly selected active transactions are promoted once into `GLOBAL_SIGNER_CACHE`'s
    // protected tier (`24,960` entries, immune to probationary gossip churn) and periodically
    // refreshed in a single shard-batched pass (at most 64 mutex locks every 4 s instead of
    // up to 4,096 locks on every poll tick).
    const MAX_PREWARM_SIGNER_RECORDS: usize = 4_096;
    const PREWARM_SIGNER_REFRESH_INTERVAL: Duration = Duration::from_secs(4);
    const PREWARM_POLL_INTERVAL: Duration = Duration::from_millis(150);
    let mut verified_signers: SeededHashMap<
        H256,
        Option<ethrex_common::types::VerifiedSignerRecord>,
    > = Default::default();
    let mut active_signer_keys: Vec<H256> = Vec::new();
    let mut last_signer_refresh = Instant::now();
    // Parent-state nonces are immutable for the entire slot; memoize (including unreadable
    // `None` lookups) to avoid re-probing `CachingDatabase` on every delta tick.
    let mut sender_nonces: SeededHashMap<Address, Option<u64>> = Default::default();
    // Log-only tally of the slot's distinct warmed txs and their total gas,
    // keyed by tx hash to dedup across the re-warming delta passes. Not
    // load-bearing for warming control.
    let mut warmed_union: SeededHashMap<H256, u64> = SeededHashMap::default();
    // Slot-level dedup and cap for dirty trie-path warming (see `warm_dirty_trie_nodes`).
    // `walked_*` tracks keys whose RocksDB walk succeeded (used for `trie_warmed` coverage);
    // `attempted_*` tracks every key already attempted on a fresh pass so failed backend keys
    // are budgeted once and routed exclusively through the bounded retry queue rather than
    // being re-admitted by later mempool deltas.
    let mut sweep_state = PrewarmTrieSweepState::new(sweep_policy);
    let cancel_flag = req.cancel.cancel_flag();
    let sweep_should_stop = || {
        should_stop()
            || consumed_flag.load(Ordering::Acquire)
            || sweep_deadline.is_some_and(|dl| Instant::now() >= dl)
    };
    let mut merkle_paths: u64 = 0;
    let mut passes: u32 = 0;
    let mut any_err = false;
    // `None` forces the first snapshot regardless of the counter's value.
    let mut last_seq: Option<u64> = None;

    loop {
        if should_stop() {
            break;
        }
        if sweep_should_stop() {
            sweep_state.handle_quiet_window(&should_stop);
        }
        // Retry previously failed trie-warm keys with finer chunk granularity, exponential
        // backoff, and a hard slot-wide cap so persistent read errors never replay healthy
        // prefixes or repeatedly consume the slot's speculative I/O budget.
        if let Some(ref prewarmed_trie_nodes) = prewarmed_trie_nodes
            && blockchain.storage.has_read_cache()
            && !sweep_should_stop()
            && !prewarmed_trie_nodes.is_sealed()
            && prewarmed_trie_nodes.has_budget()
        {
            merkle_paths += sweep_state.try_flush_retry(
                Instant::now(),
                &should_stop,
                &sweep_should_stop,
                |slots, accounts, slot_chunk, acct_chunk, walked_s, walked_a| {
                    let (nodes, ok) = warm_dirty_trie_nodes_chunked(
                        &blockchain.storage,
                        parent.state_root,
                        prewarmed_trie_nodes,
                        slots,
                        accounts,
                        slot_chunk,
                        acct_chunk,
                        walked_s,
                        walked_a,
                        &cancel_flag,
                        sweep_deadline,
                        &sweep_should_stop,
                    );
                    (nodes, ok, Instant::now())
                },
            );
        }
        let seq = blockchain.mempool.tx_seq();
        if last_seq != Some(seq) {
            last_seq = Some(seq);
            let txs_by_sender = match blockchain.mempool.filter_transactions(&filter) {
                Ok(txs_by_sender) => txs_by_sender,
                Err(e) => {
                    warn!("Prewarm pass aborted: mempool snapshot failed: {e}");
                    break;
                }
            };
            // Keep only each sender's ready contiguous prefix (drops stale +
            // gapped txs that would fail the nonce check and warm nothing), then
            // skip any sender whose selected prefix was already warmed this slot.
            let ready = filter_ready_cached(
                txs_by_sender,
                cache_dyn.as_ref(),
                &mut sender_nonces,
                &should_stop,
            );
            if should_stop() {
                break;
            }
            let capped = cap_sender_depth(ready, MAX_WARMED_TXS_PER_SENDER_PER_PASS);
            let selected = select_warm_set(capped, base_fee, gas_budget);
            // Promote only newly unseen top-priority transactions into `GLOBAL_SIGNER_CACHE`'s
            // protected tier right away (so an incoming payload that interrupts EVM warming still
            // hits protected signers), without re-locking already-verified records on every tick.
            // Existing verified records are refreshed in one shard-batched pass every
            // `PREWARM_SIGNER_REFRESH_INTERVAL` (at most 64 locks) below, even when the pool is
            // quiet.
            let mut pruned_signers_this_tick = false;
            let mut next_active_signer_keys: Vec<H256> =
                Vec::with_capacity(selected.len().min(MAX_PREWARM_SIGNER_RECORDS));
            for (idx, (mtx, _)) in selected.iter().take(MAX_PREWARM_SIGNER_RECORDS).enumerate() {
                if idx & 63 == 0 && should_stop() {
                    break;
                }
                let tx = mtx.transaction();
                let key = tx.hash(&NativeCrypto);
                next_active_signer_keys.push(key);
                if verified_signers.contains_key(&key) {
                    continue;
                }
                if !pruned_signers_this_tick && verified_signers.len() >= MAX_PREWARM_SIGNER_RECORDS
                {
                    pruned_signers_this_tick = true;
                    let mut active_keys: SeededHashSet<H256> = SeededHashSet::default();
                    for (p_idx, (p_mtx, _)) in
                        selected.iter().take(MAX_PREWARM_SIGNER_RECORDS).enumerate()
                    {
                        if p_idx & 63 == 0 && should_stop() {
                            break;
                        }
                        active_keys.insert(p_mtx.transaction().hash(&NativeCrypto));
                    }
                    if should_stop() {
                        break;
                    }
                    verified_signers.retain(|k, _| active_keys.contains(k));
                }
                let rec = tx.verify_signer_record(&NativeCrypto);
                if verified_signers.len() < MAX_PREWARM_SIGNER_RECORDS {
                    verified_signers.insert(key, rec);
                }
            }
            if !should_stop() {
                active_signer_keys = next_active_signer_keys;
            }
            if should_stop() {
                break;
            }
            // Split the full fee-ordered selection into primary (`<= 1.25x` parent gas limit)
            // and overflow (`1.25x..3x`) tiers BEFORE delta-filtering so unchanged high-fee
            // senders consume their rightful share of the primary budget on later delta ticks
            // and overflow senders cannot crowd out changed primary senders.
            let primary_gas_budget = parent.gas_limit.saturating_mul(PRIMARY_TIER_GAS_NUMERATOR)
                / PRIMARY_TIER_GAS_DENOMINATOR;
            let (primary_selected, overflow_selected) =
                split_warm_set_primary_tier(selected, primary_gas_budget);
            let primary_tier = filter_delta_warm_set(primary_selected, &warmed_senders);
            let overflow_tier = filter_delta_warm_set(overflow_selected, &warmed_senders);
            if !primary_tier.is_empty() || !overflow_tier.is_empty() {
                for (tier_idx, tier_set) in [primary_tier, overflow_tier].into_iter().enumerate() {
                    if tier_set.is_empty() || should_stop() {
                        continue;
                    }
                    let view: Vec<(&Transaction, Address)> = tier_set
                        .iter()
                        .map(|(mtx, s)| (mtx.transaction(), *s))
                        .collect();
                    let warm_trie = blockchain.storage.has_read_cache()
                        && !sweep_should_stop()
                        && prewarmed_trie_nodes
                            .as_ref()
                            .is_some_and(|h| !h.is_sealed() && h.has_budget());
                    let dirty_sink = blockchain
                        .storage
                        .has_read_cache()
                        .then(|| sweep_state.make_pass_sink(warm_trie));
                    let writes_sink: Option<&dyn ethrex_vm::backends::levm::WarmWritesSink> =
                        dirty_sink
                            .as_ref()
                            .map(|s| s as &dyn ethrex_vm::backends::levm::WarmWritesSink);
                    let result = LEVM::warm_txs_capturing_with_writes_and_dirty_hints(
                        &view,
                        &header,
                        cache_dyn.clone(),
                        VMType::L1,
                        &NativeCrypto,
                        &should_stop,
                        &vm_should_stop,
                        Some(&prewarmed_txs),
                        Some(max_workers),
                        writes_sink,
                        blockchain.storage.has_read_cache(),
                    );
                    match &result {
                        Ok(()) if !should_stop() => {
                            for (mtx, _) in &tier_set {
                                let tx = mtx.transaction();
                                let tx_hash = tx.hash(&NativeCrypto);
                                warmed_union.insert(tx_hash, tx.gas_limit());
                            }
                            record_warmed_senders(&tier_set, &mut warmed_senders);
                        }
                        Ok(()) => {}
                        Err(e) => {
                            any_err = true;
                            warn!("Prewarm pass EVM warming failed: {e}");
                        }
                    }
                    passes += 1;
                    if let Some(dirty_sink) = dirty_sink
                        && let Some(buf) = dirty_sink.take_keys()
                    {
                        sweep_state.ingest_pass_keys(buf, &should_stop, &sweep_should_stop);
                    }
                    // Immediately flush Tier-1 dirty trie keys into `PrewarmedTrieHandoff`
                    // before running Tier-2 overflow so top-fee includable txs always win the
                    // bounded decoded handoff budget. Once the handoff budget is full, stop
                    // sweeping trie nodes completely to avoid flooding RocksDB with cold reads.
                    if tier_idx == 0
                        && let Some(ref prewarmed_trie_nodes) = prewarmed_trie_nodes
                        && blockchain.storage.has_read_cache()
                        && !sweep_should_stop()
                        && !prewarmed_trie_nodes.is_sealed()
                        && prewarmed_trie_nodes.has_budget()
                    {
                        merkle_paths += sweep_state.try_flush_pending(
                            Instant::now(),
                            &should_stop,
                            &sweep_should_stop,
                            |slots, accounts, slot_chunk, acct_chunk, walked_s, walked_a| {
                                let (nodes, ok) = warm_dirty_trie_nodes_chunked(
                                    &blockchain.storage,
                                    parent.state_root,
                                    prewarmed_trie_nodes,
                                    slots,
                                    accounts,
                                    slot_chunk,
                                    acct_chunk,
                                    walked_s,
                                    walked_a,
                                    &cancel_flag,
                                    sweep_deadline,
                                    &sweep_should_stop,
                                );
                                (nodes, ok, Instant::now())
                            },
                        );
                    }
                }
            }
        }
        // Periodically refresh currently active verified signer records in a single shard-batched
        // pass (at most 64 mutex locks every 4 s), yielding between shards on cancellation,
        // skipping superseded/replaced transactions, and running even when `tx_seq` has not
        // advanced.
        if !should_stop()
            && !active_signer_keys.is_empty()
            && last_signer_refresh.elapsed() >= PREWARM_SIGNER_REFRESH_INTERVAL
        {
            ethrex_common::types::VerifiedSignerRecord::refresh_batch_in_global_cache_until(
                active_signer_keys
                    .iter()
                    .filter_map(|k| verified_signers.get(k).and_then(|opt| opt.as_ref())),
                &should_stop,
            );
            last_signer_refresh = Instant::now();
        }
        // If all newly captured keys were already walked earlier in this slot, mark their weak
        // handles covered immediately without waiting for the sweep cooldown.
        sweep_state.mark_pending_handles_if_empty(&should_stop, &sweep_should_stop);
        // Flush any newly collected or cooldown-buffered dirty trie keys into the bounded
        // `PrewarmedTrieHandoff` in one throttled, cancellable sweep once `min_sweep_interval`
        // has elapsed and while outside the pre-payload quiet window. Once the decoded handoff
        // budget is exhausted, stop sweeping trie nodes completely instead of issuing unbounded
        // RocksDB fallback reads that evict hot canonical state from `HyperClockCache`.
        if let Some(ref prewarmed_trie_nodes) = prewarmed_trie_nodes
            && blockchain.storage.has_read_cache()
            && !sweep_should_stop()
            && !prewarmed_trie_nodes.is_sealed()
            && prewarmed_trie_nodes.has_budget()
        {
            merkle_paths += sweep_state.try_flush_pending(
                Instant::now(),
                &should_stop,
                &sweep_should_stop,
                |slots, accounts, slot_chunk, acct_chunk, walked_s, walked_a| {
                    let (nodes, ok) = warm_dirty_trie_nodes_chunked(
                        &blockchain.storage,
                        parent.state_root,
                        prewarmed_trie_nodes,
                        slots,
                        accounts,
                        slot_chunk,
                        acct_chunk,
                        walked_s,
                        walked_a,
                        &cancel_flag,
                        sweep_deadline,
                        &sweep_should_stop,
                    );
                    (nodes, ok, Instant::now())
                },
            );
        }
        if should_stop() {
            break;
        }
        // Arrival-poll cadence: 150ms clamped to the remaining deadline preserves arrival
        // coalescing (never spinning on continuous arrivals) while cutting average arrival-to-warm
        // latency and never sleeping past the final sub-interval before slot expiry.
        let sleep_dur = deadline_instant.map_or(PREWARM_POLL_INTERVAL, |dl| {
            dl.saturating_duration_since(Instant::now())
                .min(PREWARM_POLL_INTERVAL)
        });
        if sleep_dur.is_zero() {
            break;
        }
        req.cancel.sleep_or_cancel(sleep_dur);
    }

    if passes == 0 {
        debug!("Prewarm pass: nothing to warm this slot");
        return;
    }

    let stop_reason = if req.cancel.is_cancelled() {
        "cancelled"
    } else if deadline_reached() {
        "deadline"
    } else if cache.code_bytes() >= code_budget {
        "code-budget"
    } else {
        // The refresh loop only exits early on a snapshot error (warned above).
        "aborted"
    };
    let total_gas: u64 = warmed_union.values().sum();
    info!(
        "Prewarm pass for block {}: {} txs, {} gas, passes={}, merkle_paths={}, code_bytes={}, {:?}, stop={}, err={}",
        header.number,
        warmed_union.len(),
        total_gas,
        passes,
        merkle_paths,
        cache.code_bytes(),
        start.elapsed(),
        stop_reason,
        any_err,
    );
}

/// Per-slot state for deduplicating, budgeting, sweeping, and retrying dirty trie-node prefetches
/// discovered by the inter-slot mempool prewarmer.
#[cfg(feature = "rayon")]
struct PrewarmTrieSweepState {
    policy: PrewarmTrieSweepPolicy,
    walked_accounts: SeededHashSet<Address>,
    walked_slots: SeededHashSet<(Address, H256)>,
    attempted_accounts: SeededHashSet<Address>,
    attempted_slots: SeededHashSet<(Address, H256)>,
    pending_slots: SeededHashSet<(Address, H256)>,
    pending_accounts: SeededHashSet<Address>,
    pending_handles: Vec<std::sync::Weak<ethrex_vm::backends::levm::PrewarmDirtyKeys>>,
    last_sweep_at: Option<Instant>,
    retry_slots: Vec<(Address, H256)>,
    retry_accounts: Vec<Address>,
    retry_handles: Vec<std::sync::Weak<ethrex_vm::backends::levm::PrewarmDirtyKeys>>,
    retry_attempts: u32,
    next_retry_at: Option<Instant>,
}

#[cfg(feature = "rayon")]
impl PrewarmTrieSweepState {
    fn new(policy: PrewarmTrieSweepPolicy) -> Self {
        Self {
            policy,
            walked_accounts: Default::default(),
            walked_slots: Default::default(),
            attempted_accounts: Default::default(),
            attempted_slots: Default::default(),
            pending_slots: Default::default(),
            pending_accounts: Default::default(),
            pending_handles: Vec::new(),
            last_sweep_at: None,
            retry_slots: Vec::new(),
            retry_accounts: Vec::new(),
            retry_handles: Vec::new(),
            retry_attempts: 0,
            next_retry_at: None,
        }
    }

    fn remaining_budget(&self, warm_trie: bool) -> (usize, usize) {
        if !warm_trie {
            return (0, 0);
        }
        let rem_slots = self.policy.max_slots.saturating_sub(
            self.attempted_slots
                .len()
                .saturating_add(self.pending_slots.len()),
        );
        let rem_accounts = self.policy.max_accounts.saturating_sub(
            self.attempted_accounts
                .len()
                .saturating_add(self.pending_accounts.len()),
        );
        (rem_slots, rem_accounts)
    }

    fn make_pass_sink(&self, warm_trie: bool) -> PassDirtyTrieSink<'_> {
        let (rem_slots, rem_accounts) = self.remaining_budget(warm_trie);
        PassDirtyTrieSink::new(
            &self.attempted_slots,
            &self.attempted_accounts,
            &self.pending_slots,
            &self.pending_accounts,
            rem_slots,
            rem_accounts,
        )
    }

    fn handle_quiet_window(&mut self, should_stop: &(dyn Fn() -> bool + Sync)) {
        // Even after entering the pre-payload quiet window (zero further RocksDB sweeps),
        // check any buffered handles against already-walked sets in memory so captures whose
        // dirty keys were swept earlier in this slot still get `trie_warmed = true`.
        if !should_stop() {
            if !self.pending_handles.is_empty() {
                let mut handles = std::mem::take(&mut self.pending_handles);
                ethrex_vm::backends::levm::PrewarmDirtyKeys::mark_weak_if_covered_and_retain(
                    &mut handles,
                    &self.walked_slots,
                    &self.walked_accounts,
                    should_stop,
                );
            }
            if !self.retry_handles.is_empty() {
                let mut handles = std::mem::take(&mut self.retry_handles);
                ethrex_vm::backends::levm::PrewarmDirtyKeys::mark_weak_if_covered_and_retain(
                    &mut handles,
                    &self.walked_slots,
                    &self.walked_accounts,
                    should_stop,
                );
            }
        }
        self.pending_slots.clear();
        self.pending_accounts.clear();
        self.pending_handles.clear();
        self.retry_slots.clear();
        self.retry_accounts.clear();
        self.retry_handles.clear();
    }

    fn ingest_pass_keys(
        &mut self,
        mut buf: PassDirtyTrieKeys,
        should_stop: &(dyn Fn() -> bool + Sync),
        sweep_should_stop: &dyn Fn() -> bool,
    ) {
        if !sweep_should_stop() {
            let slot_cap = self
                .policy
                .max_slots
                .saturating_sub(self.attempted_slots.len());
            for slot in buf.slots.drain() {
                if self.pending_slots.len() >= slot_cap {
                    break;
                }
                if !self.attempted_slots.contains(&slot) {
                    self.pending_slots.insert(slot);
                }
            }
            let acct_cap = self
                .policy
                .max_accounts
                .saturating_sub(self.attempted_accounts.len());
            for acct in buf.accounts.drain() {
                if self.pending_accounts.len() >= acct_cap {
                    break;
                }
                if !self.attempted_accounts.contains(&acct) {
                    self.pending_accounts.insert(acct);
                }
            }
            const MAX_PENDING_HANDLES: usize = 4_096;
            let handle_room = MAX_PENDING_HANDLES.saturating_sub(self.pending_handles.len());
            self.pending_handles
                .extend(buf.captured_handles.into_iter().take(handle_room));
        } else if !should_stop() && !buf.captured_handles.is_empty() {
            // Even during the quiet window (zero RocksDB sweeps), mark newly captured handles
            // covered immediately if all their dirty keys were already walked earlier in this
            // slot (purely in-memory hash lookups).
            ethrex_vm::backends::levm::PrewarmDirtyKeys::mark_weak_if_covered_and_retain(
                &mut buf.captured_handles,
                &self.walked_slots,
                &self.walked_accounts,
                should_stop,
            );
        }
    }

    fn mark_pending_handles_if_empty(
        &mut self,
        should_stop: &(dyn Fn() -> bool + Sync),
        sweep_should_stop: &dyn Fn() -> bool,
    ) {
        if self.pending_slots.is_empty()
            && self.pending_accounts.is_empty()
            && !self.pending_handles.is_empty()
            && !should_stop()
        {
            let mut handles = std::mem::take(&mut self.pending_handles);
            ethrex_vm::backends::levm::PrewarmDirtyKeys::mark_weak_if_covered_and_retain(
                &mut handles,
                &self.walked_slots,
                &self.walked_accounts,
                should_stop,
            );
            if !handles.is_empty()
                && !sweep_should_stop()
                && self.retry_attempts < self.policy.max_retries
                && (!self.retry_slots.is_empty() || !self.retry_accounts.is_empty())
            {
                const MAX_RETRY_HANDLES: usize = 4_096;
                self.retry_handles
                    .retain(|w| w.upgrade().is_some_and(|h| !h.is_trie_warmed()));
                let h_room = MAX_RETRY_HANDLES.saturating_sub(self.retry_handles.len());
                self.retry_handles.extend(handles.into_iter().take(h_room));
            }
        }
    }

    fn try_flush_retry<F>(
        &mut self,
        now: Instant,
        should_stop: &(dyn Fn() -> bool + Sync),
        sweep_should_stop: &dyn Fn() -> bool,
        mut run_sweep: F,
    ) -> u64
    where
        F: FnMut(
            &[(Address, H256)],
            &[Address],
            usize,
            usize,
            &mut SeededHashSet<(Address, H256)>,
            &mut SeededHashSet<Address>,
        ) -> (u64, bool, Instant),
    {
        if (self.retry_slots.is_empty() && self.retry_accounts.is_empty())
            || sweep_should_stop()
            || self.retry_attempts >= self.policy.max_retries
            || self.next_retry_at.is_some_and(|at| now < at)
            || self.last_sweep_at.is_some_and(|at| {
                now.saturating_duration_since(at) < self.policy.min_sweep_interval
            })
        {
            return 0;
        }
        self.retry_attempts = self.retry_attempts.saturating_add(1);
        let pending_retry_slots = std::mem::take(&mut self.retry_slots);
        let pending_retry_accounts = std::mem::take(&mut self.retry_accounts);
        let (mut new_slots, new_accounts, _) = filter_unwalked_dirty_trie_keys_capped(
            pending_retry_slots,
            pending_retry_accounts,
            &self.walked_slots,
            &self.walked_accounts,
            self.policy.max_slots,
            self.policy.max_accounts,
        );
        new_slots.sort_unstable();
        let mut nodes = 0u64;
        if !new_slots.is_empty() || !new_accounts.is_empty() {
            let (swept_nodes, prefetch_ok, completed_at) = run_sweep(
                &new_slots,
                &new_accounts,
                PREWARM_TRIE_RETRY_CHUNK_SLOTS,
                PREWARM_TRIE_RETRY_CHUNK_ACCOUNTS,
                &mut self.walked_slots,
                &mut self.walked_accounts,
            );
            self.last_sweep_at = Some(completed_at);
            nodes = swept_nodes;
            prune_walked_pending_keys(
                &mut self.pending_slots,
                &mut self.pending_accounts,
                &self.walked_slots,
                &self.walked_accounts,
            );
            if !prefetch_ok && !sweep_should_stop() {
                if self.retry_attempts < self.policy.max_retries {
                    self.retry_slots.extend(
                        new_slots
                            .into_iter()
                            .filter(|s| !self.walked_slots.contains(s)),
                    );
                    self.retry_accounts.extend(
                        new_accounts
                            .into_iter()
                            .filter(|a| !self.walked_accounts.contains(a)),
                    );
                    let backoff = PREWARM_TRIE_RETRY_BASE_COOLDOWN
                        .saturating_mul(1u32 << self.retry_attempts.min(3));
                    self.next_retry_at = completed_at.checked_add(backoff);
                } else {
                    self.next_retry_at = None;
                }
            } else {
                self.next_retry_at = None;
            }
        } else {
            self.next_retry_at = None;
        }
        if !should_stop() && !self.retry_handles.is_empty() {
            ethrex_vm::backends::levm::PrewarmDirtyKeys::mark_weak_if_covered_and_retain(
                &mut self.retry_handles,
                &self.walked_slots,
                &self.walked_accounts,
                should_stop,
            );
            if (self.retry_slots.is_empty() && self.retry_accounts.is_empty())
                || self.retry_attempts >= self.policy.max_retries
            {
                self.retry_handles.clear();
            }
        }
        nodes
    }

    fn try_flush_pending<F>(
        &mut self,
        now: Instant,
        should_stop: &(dyn Fn() -> bool + Sync),
        sweep_should_stop: &dyn Fn() -> bool,
        mut run_sweep: F,
    ) -> u64
    where
        F: FnMut(
            &[(Address, H256)],
            &[Address],
            usize,
            usize,
            &mut SeededHashSet<(Address, H256)>,
            &mut SeededHashSet<Address>,
        ) -> (u64, bool, Instant),
    {
        if (self.pending_slots.is_empty() && self.pending_accounts.is_empty())
            || sweep_should_stop()
            || self.last_sweep_at.is_some_and(|at| {
                now.saturating_duration_since(at) < self.policy.min_sweep_interval
            })
        {
            return 0;
        }
        let raw_slots: Vec<(Address, H256)> = self.pending_slots.drain().collect();
        let raw_accounts: Vec<Address> = self.pending_accounts.drain().collect();
        let mut captured_handles = std::mem::take(&mut self.pending_handles);
        let (mut new_slots, new_accounts, _cap_hit) = filter_unwalked_dirty_trie_keys_capped(
            raw_slots,
            raw_accounts,
            &self.attempted_slots,
            &self.attempted_accounts,
            self.policy.max_slots,
            self.policy.max_accounts,
        );
        // Group dirty storage slots by contract address before chunked prefetch so each 128-slot
        // chunk deduplicates shared upper storage-trie branches once and issues SST-locality-friendly
        // batched RocksDB reads. (Account trie keys are hashed by `keccak(address)` inside the
        // backend, so sorting raw account addresses is unnecessary.)
        new_slots.sort_unstable();
        let mut prefetch_ok = true;
        let mut nodes = 0u64;
        if !new_slots.is_empty() || !new_accounts.is_empty() {
            self.attempted_slots.extend(new_slots.iter().copied());
            self.attempted_accounts.extend(new_accounts.iter().copied());
            let (swept_nodes, ok, completed_at) = run_sweep(
                &new_slots,
                &new_accounts,
                self.policy.slot_chunk_size,
                self.policy.acct_chunk_size,
                &mut self.walked_slots,
                &mut self.walked_accounts,
            );
            self.last_sweep_at = Some(completed_at);
            nodes = swept_nodes;
            prefetch_ok = ok;
            if !ok && !sweep_should_stop() && self.retry_attempts < self.policy.max_retries {
                let s_room = self.policy.max_slots.saturating_sub(self.retry_slots.len());
                self.retry_slots.extend(
                    new_slots
                        .into_iter()
                        .filter(|s| !self.walked_slots.contains(s))
                        .take(s_room),
                );
                let a_room = self
                    .policy
                    .max_accounts
                    .saturating_sub(self.retry_accounts.len());
                self.retry_accounts.extend(
                    new_accounts
                        .into_iter()
                        .filter(|a| !self.walked_accounts.contains(a))
                        .take(a_room),
                );
                if (!self.retry_slots.is_empty() || !self.retry_accounts.is_empty())
                    && self.next_retry_at.is_none()
                {
                    let backoff = PREWARM_TRIE_RETRY_BASE_COOLDOWN
                        .saturating_mul(1u32 << self.retry_attempts.min(3));
                    self.next_retry_at = completed_at.checked_add(backoff);
                }
            }
        }
        // Mark each captured entry `trie_warmed` completely lock-free using the
        // `Weak<PrewarmDirtyKeys>` handles returned at insertion time — never locking
        // `PrewarmedTxMap::inner` so `newPayload` seeding can never be blocked, and pruning
        // expired or covered handles so retries never pin evicted summaries.
        if !should_stop() && !captured_handles.is_empty() {
            ethrex_vm::backends::levm::PrewarmDirtyKeys::mark_weak_if_covered_and_retain(
                &mut captured_handles,
                &self.walked_slots,
                &self.walked_accounts,
                should_stop,
            );
            if (!prefetch_ok || !self.retry_slots.is_empty() || !self.retry_accounts.is_empty())
                && !captured_handles.is_empty()
                && !sweep_should_stop()
                && self.retry_attempts < self.policy.max_retries
            {
                const MAX_RETRY_HANDLES: usize = 4_096;
                self.retry_handles
                    .retain(|w| w.upgrade().is_some_and(|h| !h.is_trie_warmed()));
                let h_room = MAX_RETRY_HANDLES.saturating_sub(self.retry_handles.len());
                self.retry_handles
                    .extend(captured_handles.into_iter().take(h_room));
            }
        }
        nodes
    }
}

/// Slot-wide caps on deduplicated dirty keys prefetched by the inter-slot mempool prewarmer
/// before prefix expansion.
#[cfg(feature = "rayon")]
const MAX_PREWARM_TRIE_SLOTS: usize = 4_096;
#[cfg(feature = "rayon")]
const MAX_PREWARM_TRIE_ACCOUNTS: usize = 2_048;

/// Chunk sizes for cancellable inter-slot trie-node prefetch batches (slots and accounts are
/// prefetched in separate chunks so a failure in one table never unmarks healthy keys in the
/// other), plus finer retry chunk sizes and slot-wide retry limits / backoff.
#[cfg(feature = "rayon")]
const PREWARM_TRIE_CHUNK_SLOTS: usize = 128;
#[cfg(feature = "rayon")]
const PREWARM_TRIE_CHUNK_ACCOUNTS: usize = 64;
#[cfg(feature = "rayon")]
const PREWARM_TRIE_RETRY_CHUNK_SLOTS: usize = 16;
#[cfg(feature = "rayon")]
const PREWARM_TRIE_RETRY_CHUNK_ACCOUNTS: usize = 16;
#[cfg(feature = "rayon")]
const MAX_PREWARM_TRIE_RETRIES_PER_SLOT: u32 = 3;
#[cfg(feature = "rayon")]
const PREWARM_TRIE_RETRY_BASE_COOLDOWN: Duration = Duration::from_secs(1);

/// Slot-wide budget and scheduling policy for raw RocksDB inter-slot trie-prefix sweeps.
///
/// Uses the full `4_096`-slot / `2_048`-account budget with `128`/`64` cancellable chunks and
/// zero inter-sweep cooldown or pre-deadline quiet window across all hosts. Hosts below
/// `WARM_STORE_TRIE_PREFETCH_MIN_FAST_CPUS` have no in-block trie-prefetch fallback on warm
/// stores during `engine_newPayload`, so throttling or stopping inter-slot sweeps early leaves
/// late-arriving dirty trie branches cold on NVMe during `merkle_drain`.
#[cfg(feature = "rayon")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PrewarmTrieSweepPolicy {
    max_slots: usize,
    max_accounts: usize,
    slot_chunk_size: usize,
    acct_chunk_size: usize,
    min_sweep_interval: Duration,
    quiet_before_deadline: Duration,
    max_retries: u32,
}

#[cfg(feature = "rayon")]
impl PrewarmTrieSweepPolicy {
    fn deadlines(self, now: Instant, remaining: Duration) -> (Option<Instant>, Option<Instant>) {
        let deadline = now.checked_add(remaining);
        let sweep_deadline = now.checked_add(remaining.saturating_sub(self.quiet_before_deadline));
        (deadline, sweep_deadline)
    }
}

#[cfg(feature = "rayon")]
impl Default for PrewarmTrieSweepPolicy {
    fn default() -> Self {
        Self {
            max_slots: MAX_PREWARM_TRIE_SLOTS,
            max_accounts: MAX_PREWARM_TRIE_ACCOUNTS,
            slot_chunk_size: PREWARM_TRIE_CHUNK_SLOTS,
            acct_chunk_size: PREWARM_TRIE_CHUNK_ACCOUNTS,
            min_sweep_interval: Duration::ZERO,
            quiet_before_deadline: Duration::ZERO,
            max_retries: MAX_PREWARM_TRIE_RETRIES_PER_SLOT,
        }
    }
}

#[cfg(feature = "rayon")]
#[derive(Default)]
struct PassDirtyTrieKeys {
    slots: SeededHashSet<(Address, H256)>,
    accounts: SeededHashSet<Address>,
    captured_handles: Vec<std::sync::Weak<ethrex_vm::backends::levm::PrewarmDirtyKeys>>,
}

/// Lock-free budget-reporting [`WarmWritesSink`](ethrex_vm::backends::levm::WarmWritesSink) for
/// an inter-slot prewarm pass so speculative workers stop scanning as soon as the slot's
/// remaining `(slots, accounts)` trie-warm budget is exhausted.
#[cfg(feature = "rayon")]
struct PassDirtyTrieSink<'a> {
    buf: Mutex<PassDirtyTrieKeys>,
    walked_slots: &'a SeededHashSet<(Address, H256)>,
    walked_accounts: &'a SeededHashSet<Address>,
    pending_slots: &'a SeededHashSet<(Address, H256)>,
    pending_accounts: &'a SeededHashSet<Address>,
    slot_cap: usize,
    account_cap: usize,
    remaining_slots: std::sync::atomic::AtomicUsize,
    remaining_accounts: std::sync::atomic::AtomicUsize,
}

#[cfg(feature = "rayon")]
impl<'a> PassDirtyTrieSink<'a> {
    fn new(
        walked_slots: &'a SeededHashSet<(Address, H256)>,
        walked_accounts: &'a SeededHashSet<Address>,
        pending_slots: &'a SeededHashSet<(Address, H256)>,
        pending_accounts: &'a SeededHashSet<Address>,
        slot_cap: usize,
        account_cap: usize,
    ) -> Self {
        Self {
            buf: Mutex::new(PassDirtyTrieKeys::default()),
            walked_slots,
            walked_accounts,
            pending_slots,
            pending_accounts,
            slot_cap,
            account_cap,
            remaining_slots: std::sync::atomic::AtomicUsize::new(slot_cap),
            remaining_accounts: std::sync::atomic::AtomicUsize::new(account_cap),
        }
    }

    fn take_keys(self) -> Option<PassDirtyTrieKeys> {
        self.buf.into_inner().ok()
    }
}

#[cfg(feature = "rayon")]
impl ethrex_vm::backends::levm::WarmWritesSink for PassDirtyTrieSink<'_> {
    fn on_event(&self, event: ethrex_vm::backends::levm::WarmWritesEvent) {
        match event {
            ethrex_vm::backends::levm::WarmWritesEvent::Batch { slots, accounts } => {
                if let Ok(mut buf) = self.buf.lock() {
                    for slot in slots {
                        if buf.slots.len() >= self.slot_cap {
                            break;
                        }
                        if !self.walked_slots.contains(&slot) && !self.pending_slots.contains(&slot)
                        {
                            buf.slots.insert(slot);
                        }
                    }
                    for account in accounts {
                        if buf.accounts.len() >= self.account_cap {
                            break;
                        }
                        if !self.walked_accounts.contains(&account)
                            && !self.pending_accounts.contains(&account)
                        {
                            buf.accounts.insert(account);
                        }
                    }
                    self.remaining_slots.store(
                        self.slot_cap.saturating_sub(buf.slots.len()),
                        Ordering::Relaxed,
                    );
                    self.remaining_accounts.store(
                        self.account_cap.saturating_sub(buf.accounts.len()),
                        Ordering::Relaxed,
                    );
                }
            }
            ethrex_vm::backends::levm::WarmWritesEvent::CapturedDirty(handles) => {
                if let Ok(mut buf) = self.buf.lock() {
                    const MAX_CAPTURED_HANDLES_PER_PASS: usize = 8_192;
                    let room =
                        MAX_CAPTURED_HANDLES_PER_PASS.saturating_sub(buf.captured_handles.len());
                    buf.captured_handles.extend(handles.into_iter().take(room));
                }
            }
            ethrex_vm::backends::levm::WarmWritesEvent::Flush => {}
        }
    }

    fn remaining_budget(&self) -> (usize, usize) {
        (
            self.remaining_slots.load(Ordering::Relaxed),
            self.remaining_accounts.load(Ordering::Relaxed),
        )
    }
}

/// Removes keys that were already walked (e.g. after a successful retry chunk) from the
/// cooldown-buffered pending sets so the next pass's remaining budget never double-counts them.
#[cfg(feature = "rayon")]
fn prune_walked_pending_keys(
    pending_slots: &mut SeededHashSet<(Address, H256)>,
    pending_accounts: &mut SeededHashSet<Address>,
    walked_slots: &SeededHashSet<(Address, H256)>,
    walked_accounts: &SeededHashSet<Address>,
) {
    pending_slots.retain(|s| !walked_slots.contains(s));
    pending_accounts.retain(|a| !walked_accounts.contains(a));
}

/// Deduplicates and caps newly discovered dirty `(address, slot)` pairs and accounts against the
/// slot's already-walked sets before prefix expansion without mutating `walked_slots` /
/// `walked_accounts` until each prefetch chunk actually succeeds. Returns `(new_slots,
/// new_accounts, truncated)`, where `truncated` is `true` iff any unseen key had to be dropped
/// due to the cap.
#[cfg(feature = "rayon")]
fn filter_unwalked_dirty_trie_keys_capped(
    raw_slots: Vec<(Address, H256)>,
    raw_accounts: Vec<Address>,
    walked_slots: &SeededHashSet<(Address, H256)>,
    walked_accounts: &SeededHashSet<Address>,
    max_slots: usize,
    max_accounts: usize,
) -> (Vec<(Address, H256)>, Vec<Address>, bool) {
    let slot_budget = max_slots.saturating_sub(walked_slots.len());
    let mut seen_slots: SeededHashSet<(Address, H256)> = SeededHashSet::default();
    let mut new_slots = Vec::new();
    let mut truncated = false;
    for slot in raw_slots {
        if walked_slots.contains(&slot) || seen_slots.contains(&slot) {
            continue;
        }
        if new_slots.len() >= slot_budget {
            truncated = true;
            break;
        }
        seen_slots.insert(slot);
        new_slots.push(slot);
    }
    let account_budget = max_accounts.saturating_sub(walked_accounts.len());
    let mut seen_accounts: SeededHashSet<Address> = SeededHashSet::default();
    let mut new_accounts = Vec::new();
    for account in raw_accounts {
        if walked_accounts.contains(&account) || seen_accounts.contains(&account) {
            continue;
        }
        if new_accounts.len() >= account_budget {
            truncated = true;
            break;
        }
        seen_accounts.insert(account);
        new_accounts.push(account);
    }
    (new_slots, new_accounts, truncated)
}

#[cfg(all(test, feature = "rayon"))]
fn filter_unwalked_dirty_trie_keys(
    raw_slots: Vec<(Address, H256)>,
    raw_accounts: Vec<Address>,
    walked_slots: &SeededHashSet<(Address, H256)>,
    walked_accounts: &SeededHashSet<Address>,
) -> (Vec<(Address, H256)>, Vec<Address>, bool) {
    filter_unwalked_dirty_trie_keys_capped(
        raw_slots,
        raw_accounts,
        walked_slots,
        walked_accounts,
        MAX_PREWARM_TRIE_SLOTS,
        MAX_PREWARM_TRIE_ACCOUNTS,
    )
}

/// Prepares authenticated, owned decoded trie nodes for dynamically discovered dirty mempool
/// writes in bounded, cancellable and deadline-bounded chunks via
/// `Store::prepare_decoded_trie_handoff`.
///
/// Walks state-trie accounts before storage slots so one storage-heavy contract cannot exhaust
/// the decoded handoff budget before state-trie nodes are prepared. Records only keys whose
/// traversal reached a proven terminal state cleanly into `walked_accounts` / `walked_slots`.
/// Capacity exhaustion and handoff sealing stop further work without flagging retriable backend
/// errors (while leaving unwalked keys unmarked so `trie_warmed` is never falsely asserted).
/// Returns `(admitted_nodes, retriable_ok)`.
#[cfg(all(test, feature = "rayon"))]
#[allow(clippy::too_many_arguments)]
fn warm_dirty_trie_nodes(
    storage: &ethrex_storage::Store,
    parent_state_root: H256,
    handoff: &ethrex_storage::PrewarmedTrieHandoff,
    slots: &[(Address, H256)],
    accounts: &[Address],
    walked_slots: &mut SeededHashSet<(Address, H256)>,
    walked_accounts: &mut SeededHashSet<Address>,
    cancel_flag: &Arc<AtomicBool>,
    deadline: Option<Instant>,
    should_stop: &(dyn Fn() -> bool + Sync),
) -> (u64, bool) {
    warm_dirty_trie_nodes_chunked(
        storage,
        parent_state_root,
        handoff,
        slots,
        accounts,
        PREWARM_TRIE_CHUNK_SLOTS,
        PREWARM_TRIE_CHUNK_ACCOUNTS,
        walked_slots,
        walked_accounts,
        cancel_flag,
        deadline,
        should_stop,
    )
}

#[cfg(feature = "rayon")]
#[allow(clippy::too_many_arguments)]
fn warm_dirty_trie_nodes_chunked(
    storage: &ethrex_storage::Store,
    parent_state_root: H256,
    handoff: &ethrex_storage::PrewarmedTrieHandoff,
    slots: &[(Address, H256)],
    accounts: &[Address],
    _slot_chunk_size: usize,
    _acct_chunk_size: usize,
    walked_slots: &mut SeededHashSet<(Address, H256)>,
    walked_accounts: &mut SeededHashSet<Address>,
    cancel_flag: &Arc<AtomicBool>,
    deadline: Option<Instant>,
    should_stop: &(dyn Fn() -> bool + Sync),
) -> (u64, bool) {
    if should_stop() || deadline.is_some_and(|d| Instant::now() >= d) {
        return (0, false);
    }
    if handoff.is_sealed() || !handoff.has_budget() {
        return (0, true);
    }
    if slots.is_empty() && accounts.is_empty() {
        return (0, true);
    }
    if storage.is_inline_merkle_v2() {
        let acct_chunk = _acct_chunk_size.max(64);
        let slot_chunk = _slot_chunk_size.max(256);
        let mut total_warmed: u64 = 0;
        let mut acct_idx = 0usize;
        let mut slot_idx = 0usize;
        while acct_idx < accounts.len() || slot_idx < slots.len() {
            if should_stop() || deadline.is_some_and(|d| Instant::now() >= d) {
                return (total_warmed, false);
            }
            let acct_end = (acct_idx + acct_chunk).min(accounts.len());
            let slot_end = (slot_idx + slot_chunk).min(slots.len());
            let acct_slice = &accounts[acct_idx..acct_end];
            let slot_slice = &slots[slot_idx..slot_end];
            let hashed_accts: Vec<[u8; 32]> = acct_slice
                .iter()
                .map(|a| ethrex_common::utils::keccak(*a).0)
                .collect();
            let mut hashed_slots: Vec<([u8; 32], [u8; 32])> = Vec::with_capacity(slot_slice.len());
            let mut last_addr: Option<(Address, [u8; 32])> = None;
            for &(addr, slot) in slot_slice {
                let ah = match last_addr {
                    Some((prev, h)) if prev == addr => h,
                    _ => {
                        let h = ethrex_common::utils::keccak(addr).0;
                        last_addr = Some((addr, h));
                        h
                    }
                };
                hashed_slots.push((ah, ethrex_common::utils::keccak(slot).0));
            }
            let (warmed, completed) = storage.prewarm_merkle_working_set(
                &hashed_accts,
                &hashed_slots,
                Some(cancel_flag.as_ref()),
            );
            total_warmed = total_warmed.saturating_add(warmed);
            if !completed || should_stop() {
                return (total_warmed, false);
            }
            for &acct in acct_slice {
                walked_accounts.insert(acct);
            }
            for &slot in slot_slice {
                walked_slots.insert(slot);
            }
            acct_idx = acct_end;
            slot_idx = slot_end;
        }
        return (total_warmed, !should_stop());
    }
    // Run one unified authenticated state-then-storage BFS over one short-lived non-blocking
    // snapshot bind so upper trie levels are visited once and disk misses batch across all
    // pending accounts and contracts while honoring cancel/seal/deadline on every BFS level
    // and speculative read shard.
    match storage.prepare_decoded_trie_handoff(
        parent_state_root,
        handoff,
        slots,
        accounts,
        Some(cancel_flag),
        deadline,
    ) {
        Ok(outcome) => {
            let admitted_nodes = outcome.admitted_nodes as u64;
            if !should_stop() {
                for acct in outcome.walked_accounts {
                    walked_accounts.insert(acct);
                }
                for slot in outcome.walked_slots {
                    walked_slots.insert(slot);
                }
            }
            if outcome.budget_exhausted || outcome.sealed || !handoff.has_budget() {
                return (admitted_nodes, !should_stop());
            }
            (admitted_nodes, outcome.completed && !should_stop())
        }
        Err(_) => (0, false),
    }
}

/// Deterministically executes one synchronous prewarm pass for offline PGO training:
/// runs `txs` under LEVM's `CANCEL_CALLBACK` warming path, populates `PrewarmedTxMap`
/// and `PrewarmedTrieHandoff` via `Store::prepare_decoded_trie_handoff`, and publishes
/// the resulting [`PrewarmedEntry`] into `blockchain.prewarmed` for consumption by the
/// very next block.
///
/// Never called on production paths; uses no wall-clock deadlines so PGO training stays
/// 100% deterministic across builders and architectures.
#[cfg(feature = "rayon")]
pub fn prewarm_block_for_pgo_training(
    blockchain: &Blockchain,
    parent: &BlockHeader,
    next_header: &BlockHeader,
    txs: &[Transaction],
) {
    use crate::vm::StoreVmDatabase;
    use ethrex_vm::backends::{CachingDatabase, VMType, levm::LEVM};

    let commit_generation = blockchain.storage.trie_commit_generation();
    let Ok(Some(state_view)) = blockchain.storage.extendable_state_view(parent.state_root) else {
        return;
    };
    let state_view = Arc::new(state_view);
    let vm_db = StoreVmDatabase::from_state_view(
        blockchain.storage.clone(),
        parent.clone(),
        Arc::clone(&state_view),
    );
    let inner: Arc<dyn ethrex_vm::backends::LevmDatabase> =
        Arc::new(Box::new(vm_db) as ethrex_vm::DynVmDatabase);
    let cache = Arc::new(CachingDatabase::new(
        inner,
        blockchain.options.precompile_cache_enabled,
    ));
    let config = blockchain.storage.get_chain_config();
    let warmed_fork = config.fork(next_header.timestamp);
    let flat_view =
        blockchain
            .flat_state
            .view_at_with_root(parent.hash(), parent.state_root, warmed_fork);
    if let Some(view) = &flat_view {
        cache.attach_flat_state(view.clone());
    }
    let cache_dyn: Arc<dyn ethrex_vm::backends::LevmDatabase> = cache.clone();

    let prewarmed_txs = Arc::new(ethrex_vm::backends::levm::PrewarmedTxMap::new());
    // Always use unconstrained handoff sizing during PGO training so builder RAM
    // does not vary the profiled PrewarmedTrieHandoff code path across CI hosts.
    let published_handoff = crate::try_create_published_trie_handoff(parent.state_root, false);
    let prewarmed_trie_nodes = published_handoff.as_ref().map(|p| p.handoff());

    let view: Vec<(&Transaction, Address)> = txs
        .iter()
        .filter_map(|tx| tx.sender(&NativeCrypto).ok().map(|s| (tx, s)))
        .collect();
    if view.is_empty() {
        return;
    }

    let should_stop = || false;
    let vm_should_stop = || false;
    let cancel_flag = Arc::new(AtomicBool::new(false));
    let mut sweep_state = PrewarmTrieSweepState::new(PrewarmTrieSweepPolicy::default());
    let warm_trie = blockchain.storage.has_read_cache();
    let dirty_sink = warm_trie.then(|| sweep_state.make_pass_sink(true));
    let writes_sink: Option<&dyn ethrex_vm::backends::levm::WarmWritesSink> = dirty_sink
        .as_ref()
        .map(|s| s as &dyn ethrex_vm::backends::levm::WarmWritesSink);

    let _ = LEVM::warm_txs_capturing_with_writes_and_dirty_hints(
        &view,
        next_header,
        cache_dyn,
        VMType::L1,
        &NativeCrypto,
        &should_stop,
        &vm_should_stop,
        Some(&prewarmed_txs),
        Some(4),
        writes_sink,
        warm_trie,
    );

    if let Some(dirty_sink) = dirty_sink
        && let Some(buf) = dirty_sink.take_keys()
    {
        sweep_state.ingest_pass_keys(buf, &should_stop, &should_stop);
    }

    if let Some(ref handoff) = prewarmed_trie_nodes
        && warm_trie
        && !handoff.is_sealed()
        && handoff.has_budget()
    {
        let _ = sweep_state.try_flush_pending(
            Instant::now(),
            &should_stop,
            &should_stop,
            |slots, accounts, slot_chunk, acct_chunk, walked_s, walked_a| {
                let (nodes, ok) = warm_dirty_trie_nodes_chunked(
                    &blockchain.storage,
                    parent.state_root,
                    handoff,
                    slots,
                    accounts,
                    slot_chunk,
                    acct_chunk,
                    walked_s,
                    walked_a,
                    &cancel_flag,
                    None,
                    &should_stop,
                );
                (nodes, ok, Instant::now())
            },
        );
    }

    let displaced = blockchain.prewarmed.0.lock().ok().and_then(|mut slot| {
        slot.replace(PrewarmedEntry {
            parent_hash: parent.hash(),
            parent_state_root: parent.state_root,
            fork: warmed_fork,
            deadline_unix: u64::MAX,
            state_view: Some(state_view),
            cache,
            flat_view,
            commit_generation,
            prewarmed_txs,
            prewarmed_trie_nodes: published_handoff,
            consumed: crate::PrewarmConsumedGuard(Arc::new(AtomicBool::new(false))),
        })
    });
    drop(displaced);
}

#[cfg(not(feature = "rayon"))]
pub fn prewarm_block_for_pgo_training(
    _blockchain: &Blockchain,
    _parent: &BlockHeader,
    _next_header: &BlockHeader,
    _txs: &[ethrex_common::types::Transaction],
) {
}

#[cfg(test)]
mod tests {
    use super::*;
    use ethrex_common::Address;
    use ethrex_common::types::{EIP1559Transaction, MempoolTransaction, Transaction};

    fn make_tx(
        sender_byte: u8,
        nonce: u64,
        max_fee: u64,
        tip: u64,
        gas_limit: u64,
    ) -> (Address, MempoolTransaction) {
        let sender = Address::repeat_byte(sender_byte);
        let tx = Transaction::EIP1559Transaction(EIP1559Transaction {
            nonce,
            gas_limit,
            max_fee_per_gas: U256::from(max_fee),
            max_priority_fee_per_gas: U256::from(tip),
            ..Default::default()
        });
        (sender, MempoolTransaction::new(tx, sender))
    }

    #[test]
    fn cap_sender_depth_truncates_to_cap_and_drops_empty() {
        let (a, a0) = make_tx(0xaa, 0, 100, 50, 21_000);
        let (_, a1) = make_tx(0xaa, 1, 100, 50, 21_000);
        let (_, a2) = make_tx(0xaa, 2, 100, 50, 21_000);
        let (b, b0) = make_tx(0xbb, 0, 100, 50, 21_000);
        let mut map = SeededHashMap::default();
        map.insert(a, vec![a0, a1, a2]);
        map.insert(b, vec![b0]);
        let capped = cap_sender_depth(map, 2);
        // Sender a truncated to the cap; nonce order (the pending prefix) preserved.
        assert_eq!(capped[&a].len(), 2);
        assert_eq!(capped[&a][0].transaction().nonce(), 0);
        assert_eq!(capped[&a][1].transaction().nonce(), 1);
        // Sender under the cap is untouched.
        assert_eq!(capped[&b].len(), 1);
        // An empty group is dropped.
        let mut empty = SeededHashMap::default();
        empty.insert(a, Vec::<MempoolTransaction>::new());
        assert!(cap_sender_depth(empty, 2).is_empty());
    }

    #[test]
    fn trim_to_ready_drops_stale_and_stops_at_gap() {
        // Account is at nonce 5. Mempool holds stale (3,4), ready (5,6),
        // then a gap (7 missing) with 9 queued behind it.
        let (_, t3) = make_tx(0xaa, 3, 100, 50, 21_000);
        let (_, t4) = make_tx(0xaa, 4, 100, 50, 21_000);
        let (_, t5) = make_tx(0xaa, 5, 100, 50, 21_000);
        let (_, t6) = make_tx(0xaa, 6, 100, 50, 21_000);
        let (_, t9) = make_tx(0xaa, 9, 100, 50, 21_000);
        let ready = trim_to_ready(vec![t3, t4, t5, t6, t9], 5);
        assert_eq!(ready.len(), 2);
        assert_eq!(ready[0].transaction().nonce(), 5);
        assert_eq!(ready[1].transaction().nonce(), 6);
    }

    #[test]
    fn trim_to_ready_empty_when_head_is_gapped() {
        // Account at nonce 5 but the lowest pending nonce is 7 -> nothing ready.
        let (_, t7) = make_tx(0xaa, 7, 100, 50, 21_000);
        let (_, t8) = make_tx(0xaa, 8, 100, 50, 21_000);
        assert!(trim_to_ready(vec![t7, t8], 5).is_empty());
    }

    #[test]
    fn deadline_stops_at_or_before_slot_boundary() {
        assert_eq!(PREWARM_STOP_BEFORE_SLOT_SECS_NUC, 0);
        assert_eq!(
            next_slot_deadline_unix(1_700_000_000),
            1_700_000_000 + SLOT_DURATION_SECS
        );
    }

    #[test]
    fn select_prefers_higher_tip_sender_and_respects_budget() {
        let (a, tx_a) = make_tx(0xaa, 0, 100, 50, 21_000); // high tip
        let (b, tx_b) = make_tx(0xbb, 0, 100, 10, 21_000); // low tip
        let mut map = SeededHashMap::default();
        map.insert(a, vec![tx_a]);
        map.insert(b, vec![tx_b]);
        // Budget only fits one tx: the high-tip sender must win.
        let set = select_warm_set(map, Some(1), 21_000);
        assert_eq!(set.len(), 1);
        assert_eq!(set[0].1, a);
    }

    #[test]
    fn select_keeps_nonce_order_within_sender() {
        let (a, tx0) = make_tx(0xaa, 0, 100, 50, 21_000);
        let (_, tx1) = make_tx(0xaa, 1, 100, 50, 21_000);
        let mut map = SeededHashMap::default();
        map.insert(a, vec![tx0, tx1]);
        let set = select_warm_set(map, Some(1), 1_000_000);
        assert_eq!(set.len(), 2);
        assert_eq!(set[0].0.transaction().nonce(), 0);
        assert_eq!(set[1].0.transaction().nonce(), 1);
    }

    #[test]
    fn select_includes_budget_crossing_tx_then_stops() {
        let (a, tx0) = make_tx(0xaa, 0, 100, 50, 30_000);
        let (_, tx1) = make_tx(0xaa, 1, 100, 50, 30_000);
        let (_, tx2) = make_tx(0xaa, 2, 100, 50, 30_000);
        let mut map = SeededHashMap::default();
        map.insert(a, vec![tx0, tx1, tx2]);
        // Budget 40k: tx0 (30k) is under, tx1 crosses to 60k and is included, tx2 is not.
        let set = select_warm_set(map, Some(1), 40_000);
        assert_eq!(set.len(), 2);
    }

    // A `Database` whose `get_account_state` succeeds for one sender (returning
    // a fixed nonce) and fails for everyone else, to exercise `filter_ready`'s
    // read-error branch. Every other method is unreachable from `filter_ready`.
    #[cfg(feature = "rayon")]
    struct OneReadableSenderDb {
        ok_sender: Address,
        nonce: u64,
    }

    #[cfg(feature = "rayon")]
    impl ethrex_levm::db::Database for OneReadableSenderDb {
        fn get_account_state(
            &self,
            address: Address,
        ) -> Result<ethrex_common::types::AccountState, ethrex_levm::errors::DatabaseError>
        {
            if address == self.ok_sender {
                Ok(ethrex_common::types::AccountState {
                    nonce: self.nonce,
                    balance: U256::zero(),
                    storage_root: H256::zero(),
                    code_hash: H256::zero(),
                })
            } else {
                Err(ethrex_levm::errors::DatabaseError::Custom(
                    "state read failed".into(),
                ))
            }
        }
        fn get_storage_value(
            &self,
            _: Address,
            _: H256,
        ) -> Result<U256, ethrex_levm::errors::DatabaseError> {
            unreachable!("filter_ready only reads account state")
        }
        fn get_block_hash(&self, _: u64) -> Result<H256, ethrex_levm::errors::DatabaseError> {
            unreachable!("filter_ready only reads account state")
        }
        fn get_chain_config(
            &self,
        ) -> Result<ethrex_common::types::ChainConfig, ethrex_levm::errors::DatabaseError> {
            unreachable!("filter_ready only reads account state")
        }
        fn get_account_code(
            &self,
            _: H256,
        ) -> Result<ethrex_common::types::Code, ethrex_levm::errors::DatabaseError> {
            unreachable!("filter_ready only reads account state")
        }
        fn get_code_metadata(
            &self,
            _: H256,
        ) -> Result<ethrex_common::types::CodeMetadata, ethrex_levm::errors::DatabaseError>
        {
            unreachable!("filter_ready only reads account state")
        }
    }

    #[cfg(feature = "rayon")]
    #[test]
    fn filter_ready_trims_readable_and_keeps_unreadable_sender() {
        // Readable sender at account nonce 5: stale (4) dropped, ready (5,6) kept.
        let (ok, ok4) = make_tx(0xaa, 4, 100, 50, 21_000);
        let (_, ok5) = make_tx(0xaa, 5, 100, 50, 21_000);
        let (_, ok6) = make_tx(0xaa, 6, 100, 50, 21_000);
        // Unreadable sender: state read fails, so its txs must be left unfiltered.
        let (bad, bad7) = make_tx(0xbb, 7, 100, 50, 21_000);
        let (_, bad8) = make_tx(0xbb, 8, 100, 50, 21_000);

        let mut map = SeededHashMap::default();
        map.insert(ok, vec![ok4, ok5, ok6]);
        map.insert(bad, vec![bad7, bad8]);

        let db = OneReadableSenderDb {
            ok_sender: ok,
            nonce: 5,
        };
        let filtered = filter_ready(map, &db);

        // Readable sender is trimmed to its ready prefix (5, 6).
        let ok_txs = &filtered[&ok];
        assert_eq!(ok_txs.len(), 2);
        assert_eq!(ok_txs[0].transaction().nonce(), 5);
        assert_eq!(ok_txs[1].transaction().nonce(), 6);

        // Unreadable sender is left untouched: nothing dropped despite the gap
        // (nonce 7 with no account nonce to validate against).
        let bad_txs = &filtered[&bad];
        assert_eq!(bad_txs.len(), 2);
        assert_eq!(bad_txs[0].transaction().nonce(), 7);
        assert_eq!(bad_txs[1].transaction().nonce(), 8);
    }

    #[cfg(feature = "rayon")]
    #[test]
    fn filter_delta_warm_set_skips_unchanged_and_keeps_new_or_replaced() {
        let (a, a0) = make_tx(0x01, 0, 100, 50, 21_000);
        let (_, a0_bumped) = make_tx(0x01, 0, 120, 60, 21_000);
        let (_, a1) = make_tx(0x01, 1, 100, 50, 21_000);
        let (b, b0) = make_tx(0x02, 0, 100, 50, 21_000);

        let mut warmed: SeededHashMap<Address, Vec<H256>> = Default::default();
        record_warmed_senders(&[(a0.clone(), a)], &mut warmed);

        // Unchanged sender `a` is skipped; new sender `b` is kept.
        let delta1 = filter_delta_warm_set(vec![(a0.clone(), a), (b0, b)], &warmed);
        assert_eq!(delta1.len(), 1);
        assert_eq!(delta1[0].1, b);

        // Appending a second tx for `a` re-includes `a`.
        let delta2 = filter_delta_warm_set(vec![(a0, a), (a1, a)], &warmed);
        assert_eq!(delta2.len(), 2);
        assert_eq!(delta2[0].1, a);

        // Replacing `a0` with a fee-bumped tx re-includes `a`.
        let delta3 = filter_delta_warm_set(vec![(a0_bumped, a)], &warmed);
        assert_eq!(delta3.len(), 1);
        assert_eq!(delta3[0].1, a);
    }

    #[cfg(feature = "rayon")]
    #[test]
    fn prewarm_pool_threads_stays_compact() {
        assert_eq!(prewarm_pool_threads(1), 1);
        assert_eq!(prewarm_pool_threads(6), 2);
        assert_eq!(prewarm_pool_threads(12), 3);
        assert_eq!(prewarm_pool_threads(16), 4);
        assert_eq!(prewarm_pool_threads(32), 6);
        assert_eq!(prewarm_pool_threads(128), 6);
    }

    #[cfg(feature = "rayon")]
    #[test]
    fn dedup_dirty_trie_keys_dedups_and_caps_before_expansion() {
        let mut walked_slots = SeededHashSet::default();
        let mut walked_accounts = SeededHashSet::default();
        let c = Address::from_low_u64_be(0x100);
        let s0 = H256::from_low_u64_be(1);
        let s1 = H256::from_low_u64_be(2);

        // Pass 1 deduplicates duplicates within the same pass without truncating.
        let (slots1, accts1, trunc1) = filter_unwalked_dirty_trie_keys(
            vec![(c, s0), (c, s0), (c, s1)],
            vec![c, c],
            &walked_slots,
            &walked_accounts,
        );
        assert_eq!(slots1, vec![(c, s0), (c, s1)]);
        assert_eq!(accts1, vec![c]);
        assert!(!trunc1);
        // Simulate successful chunk completion recording walked keys.
        walked_slots.extend(slots1);
        walked_accounts.extend(accts1);

        // Pass 2 skips already-walked keys, enforces slot-wide caps, and reports truncation.
        let overflow_slots: Vec<(Address, H256)> = (0..=(MAX_PREWARM_TRIE_SLOTS + 32))
            .map(|i| (c, H256::from_low_u64_be(i as u64 + 10)))
            .collect();
        let overflow_accounts: Vec<Address> = (0..=(MAX_PREWARM_TRIE_ACCOUNTS + 32))
            .map(|i| Address::from_low_u64_be(i as u64 + 200))
            .collect();
        let (slots2, accts2, trunc2) = filter_unwalked_dirty_trie_keys(
            overflow_slots,
            overflow_accounts,
            &walked_slots,
            &walked_accounts,
        );
        assert_eq!(slots2.len(), MAX_PREWARM_TRIE_SLOTS - 2);
        assert_eq!(accts2.len(), MAX_PREWARM_TRIE_ACCOUNTS - 1);
        assert!(trunc2);
    }

    #[cfg(feature = "rayon")]
    #[test]
    fn warm_dirty_trie_nodes_warms_storage_and_honors_cancel() {
        use ethrex_common::constants::EMPTY_TRIE_HASH;
        use ethrex_storage::{EngineType, PrewarmedTrieHandoff, Store};
        let store = Store::new("", EngineType::InMemory).unwrap();
        let handoff = PrewarmedTrieHandoff::for_host(*EMPTY_TRIE_HASH, false);
        let cancel = PrewarmCancel::new();
        let cancel_flag = cancel.cancel_flag();
        let mut walked_slots = SeededHashSet::default();
        let mut walked_accounts = SeededHashSet::default();
        let c = Address::from_low_u64_be(0x200);
        let s = H256::from_low_u64_be(9);

        // Active pass executes cleanly (0 hits on empty in-memory store), reports completion,
        // and records keys as walked only after completion.
        let (warmed, ok) = warm_dirty_trie_nodes(
            &store,
            *EMPTY_TRIE_HASH,
            &handoff,
            &[(c, s)],
            &[c],
            &mut walked_slots,
            &mut walked_accounts,
            &cancel_flag,
            None,
            &|| false,
        );
        assert_eq!(warmed, 0);
        assert!(ok);
        assert!(walked_slots.contains(&(c, s)));
        assert!(walked_accounts.contains(&c));

        // Pre-cancelled pass returns immediately with `ok == false` and does not mark new keys.
        let s2 = H256::from_low_u64_be(10);
        cancel.cancel();
        assert!(cancel.is_cancelled());
        let (cancelled, cancelled_ok) = warm_dirty_trie_nodes(
            &store,
            *EMPTY_TRIE_HASH,
            &handoff,
            &[(c, s2)],
            &[],
            &mut walked_slots,
            &mut walked_accounts,
            &cancel_flag,
            None,
            &|| cancel.is_cancelled(),
        );
        assert_eq!(cancelled, 0);
        assert!(!cancelled_ok);
        assert!(!walked_slots.contains(&(c, s2)));

        // Already-expired deadline also returns immediately with `ok == false`.
        let active_cancel = PrewarmCancel::new();
        let active_flag = active_cancel.cancel_flag();
        let (expired_hits, expired_ok) = warm_dirty_trie_nodes(
            &store,
            *EMPTY_TRIE_HASH,
            &handoff,
            &[(c, s2)],
            &[],
            &mut walked_slots,
            &mut walked_accounts,
            &active_flag,
            Some(Instant::now()),
            &|| false,
        );
        assert_eq!(expired_hits, 0);
        assert!(!expired_ok);
        assert!(!walked_slots.contains(&(c, s2)));
    }

    #[cfg(feature = "rayon")]
    #[test]
    fn prewarm_trie_sweep_policy_defaults_and_scheduling() {
        let default_policy = PrewarmTrieSweepPolicy::default();
        assert_eq!(default_policy.max_slots, 4_096);
        assert_eq!(default_policy.max_accounts, 2_048);
        assert_eq!(default_policy.slot_chunk_size, 128);
        assert_eq!(default_policy.acct_chunk_size, 64);
        assert_eq!(default_policy.min_sweep_interval, Duration::ZERO);
        assert_eq!(default_policy.quiet_before_deadline, Duration::ZERO);
        assert_eq!(default_policy.max_retries, 3);

        // Full caps are strictly enforced by `filter_unwalked_dirty_trie_keys_capped`.
        let c = Address::from_low_u64_be(0x300);
        let many_slots: Vec<(Address, H256)> = (0..(MAX_PREWARM_TRIE_SLOTS + 64))
            .map(|i| (c, H256::from_low_u64_be(i as u64 + 1)))
            .collect();
        let many_accts: Vec<Address> = (0..(MAX_PREWARM_TRIE_ACCOUNTS + 64))
            .map(|i| Address::from_low_u64_be(i as u64 + 1000))
            .collect();
        let empty_s = SeededHashSet::default();
        let empty_a = SeededHashSet::default();
        let (capped_s, capped_a, trunc) = filter_unwalked_dirty_trie_keys_capped(
            many_slots,
            many_accts,
            &empty_s,
            &empty_a,
            default_policy.max_slots,
            default_policy.max_accounts,
        );
        assert_eq!(capped_s.len(), MAX_PREWARM_TRIE_SLOTS);
        assert_eq!(capped_a.len(), MAX_PREWARM_TRIE_ACCOUNTS);
        assert!(trunc);

        // Default policy flushes consecutive 250ms mempool deltas immediately with zero cooldown
        // and full 128/64 chunk sizes.
        use ethrex_vm::backends::levm::{WarmWritesEvent, WarmWritesSink};
        let never_stop = || false;
        let t_default = Instant::now();
        let mut default_sched = PrewarmTrieSweepState::new(default_policy);
        let d_slot1 = (c, H256::from_low_u64_be(10));
        let d_slot2 = (c, H256::from_low_u64_be(11));
        let d_acct1 = Address::from_low_u64_be(0x310);
        let d_acct2 = Address::from_low_u64_be(0x311);
        for (idx, (slot, acct, ts)) in [
            (d_slot1, d_acct1, t_default),
            (d_slot2, d_acct2, t_default + Duration::from_millis(250)),
        ]
        .into_iter()
        .enumerate()
        {
            let buf = {
                let sink = default_sched.make_pass_sink(true);
                sink.on_event(WarmWritesEvent::Batch {
                    slots: vec![slot],
                    accounts: vec![acct],
                });
                sink.take_keys().unwrap()
            };
            default_sched.ingest_pass_keys(buf, &never_stop, &never_stop);
            let mut ran = false;
            default_sched.try_flush_pending(
                ts,
                &never_stop,
                &never_stop,
                |slots, accounts, s_chunk, a_chunk, walked_s, walked_a| {
                    ran = true;
                    assert_eq!(slots, &[slot]);
                    assert_eq!(accounts, &[acct]);
                    assert_eq!(s_chunk, PREWARM_TRIE_CHUNK_SLOTS);
                    assert_eq!(a_chunk, PREWARM_TRIE_CHUNK_ACCOUNTS);
                    walked_s.extend(slots.iter().copied());
                    walked_a.extend(accounts.iter().copied());
                    (1, true, ts + Duration::from_millis(5))
                },
            );
            assert!(
                ran,
                "default policy must flush mempool delta {} without cooldown",
                idx + 1
            );
        }
        assert!(default_sched.walked_slots.contains(&d_slot1));
        assert!(default_sched.walked_slots.contains(&d_slot2));
        assert!(default_sched.walked_accounts.contains(&d_acct1));
        assert!(default_sched.walked_accounts.contains(&d_acct2));

        // `PassDirtyTrieSink` filters already-pending keys as well as walked keys so repeated
        // delta keys do not consume remaining pass budget and crowd out brand-new keys.
        let mut walked_s = SeededHashSet::default();
        let mut walked_a = SeededHashSet::default();
        let mut pending_s = SeededHashSet::default();
        let mut pending_a = SeededHashSet::default();
        let s_walked = (c, H256::from_low_u64_be(1));
        let s_pending = (c, H256::from_low_u64_be(2));
        let s_new = (c, H256::from_low_u64_be(3));
        let a_pending = Address::from_low_u64_be(0x301);
        let a_new = Address::from_low_u64_be(0x302);
        walked_s.insert(s_walked);
        walked_a.insert(c);
        pending_s.insert(s_pending);
        pending_a.insert(a_pending);
        let sink = PassDirtyTrieSink::new(&walked_s, &walked_a, &pending_s, &pending_a, 1, 1);
        sink.on_event(WarmWritesEvent::Batch {
            slots: vec![s_walked, s_pending, s_new],
            accounts: vec![c, a_pending, a_new],
        });
        let collected = sink.take_keys().unwrap();
        assert_eq!(collected.slots.len(), 1);
        assert!(collected.slots.contains(&s_new));
        assert_eq!(collected.accounts.len(), 1);
        assert!(collected.accounts.contains(&a_new));

        // Production scheduling test: drive `PrewarmTrieSweepState` through a failed sweep, a
        // subsequent mempool delta (overlapping the failed key + adding a fresh key), cooldown
        // gating, retry-before-pending ordering, retry cap enforcement, and quiet-window cleanup.
        let tight_policy = PrewarmTrieSweepPolicy {
            max_slots: 2,
            max_accounts: 2,
            slot_chunk_size: 2,
            acct_chunk_size: 2,
            min_sweep_interval: Duration::from_secs(2),
            quiet_before_deadline: Duration::from_secs(2),
            max_retries: 1,
        };
        let mut sched = PrewarmTrieSweepState::new(tight_policy);
        let failed_slot = (c, H256::from_low_u64_be(42));
        let fresh_slot = (c, H256::from_low_u64_be(43));
        let overflow_slot = (c, H256::from_low_u64_be(44));
        let failed_acct = Address::from_low_u64_be(0x401);
        let fresh_acct = Address::from_low_u64_be(0x402);
        let t0 = Instant::now();

        // Pass 1: ingest initial delta and fail a SLOW first sweep (`ok = false`, finishing
        // 5 s after `t0` — longer than the 2 s cooldown/backoff). Both `last_sweep_at` and
        // `next_retry_at` must be anchored at completion (`t_done`), not start (`t0`), so slow
        // failed sweeps never retry immediately on the next poll.
        let t_done = t0 + Duration::from_secs(5);
        let buf1 = {
            let sink1 = sched.make_pass_sink(true);
            assert_eq!(sink1.remaining_budget(), (2, 2));
            sink1.on_event(WarmWritesEvent::Batch {
                slots: vec![failed_slot],
                accounts: vec![failed_acct],
            });
            sink1.take_keys().unwrap()
        };
        sched.ingest_pass_keys(buf1, &never_stop, &never_stop);
        let mut sweep_calls = 0usize;
        sched.try_flush_pending(
            t0,
            &never_stop,
            &never_stop,
            |slots, accounts, _, _, _, _| {
                sweep_calls += 1;
                assert_eq!(slots, &[failed_slot]);
                assert_eq!(accounts, &[failed_acct]);
                (0, false, t_done)
            },
        );
        assert_eq!(sweep_calls, 1);
        assert!(sched.attempted_slots.contains(&failed_slot));
        assert!(!sched.walked_slots.contains(&failed_slot));
        assert_eq!(sched.retry_slots, vec![failed_slot]);
        assert_eq!(sched.retry_accounts, vec![failed_acct]);

        // Pass 2 (during post-completion cooldown): mempool delta repeats `failed_slot` + adds
        // `fresh_slot` and `overflow_slot`. Remaining budget charges `attempted` (`2 - 1 = 1`),
        // excludes the already-attempted key from `pending`, and admits only `fresh_slot`.
        let buf2 = {
            let sink2 = sched.make_pass_sink(true);
            assert_eq!(sink2.remaining_budget(), (1, 1));
            sink2.on_event(WarmWritesEvent::Batch {
                slots: vec![failed_slot, fresh_slot, overflow_slot],
                accounts: vec![failed_acct, fresh_acct],
            });
            sink2.take_keys().unwrap()
        };
        sched.ingest_pass_keys(buf2, &never_stop, &never_stop);
        assert_eq!(sched.pending_slots.len(), 1);
        assert!(sched.pending_slots.contains(&fresh_slot));
        assert!(!sched.pending_slots.contains(&failed_slot));
        assert_eq!(sched.pending_accounts.len(), 1);
        assert!(sched.pending_accounts.contains(&fresh_acct));

        // Even though `t_done + 500 ms` is well past `t0 + 2 s`, neither retry nor pending fires
        // until a full cooldown after sweep *completion* (`t_done + 2 s`).
        let t_early = t_done + Duration::from_millis(500);
        sched.try_flush_retry(t_early, &never_stop, &never_stop, |_, _, _, _, _, _| {
            panic!("retry must respect completion-anchored cooldown after a slow failed sweep");
        });
        sched.try_flush_pending(t_early, &never_stop, &never_stop, |_, _, _, _, _, _| {
            panic!("pending sweep must respect completion-anchored cooldown");
        });

        // Once post-completion cooldown elapses, retry runs first with finer retry chunks and
        // marks the failed key walked; pending must wait another cooldown after retry completion.
        let t_retry = t_done + Duration::from_secs(2);
        let t_retry_done = t_retry + Duration::from_millis(250);
        let mut retry_ran = false;
        sched.try_flush_retry(
            t_retry,
            &never_stop,
            &never_stop,
            |slots, accounts, s_chunk, a_chunk, walked_s, walked_a| {
                retry_ran = true;
                assert_eq!(slots, &[failed_slot]);
                assert_eq!(accounts, &[failed_acct]);
                assert_eq!(s_chunk, PREWARM_TRIE_RETRY_CHUNK_SLOTS);
                assert_eq!(a_chunk, PREWARM_TRIE_RETRY_CHUNK_ACCOUNTS);
                walked_s.extend(slots.iter().copied());
                walked_a.extend(accounts.iter().copied());
                (1, true, t_retry_done)
            },
        );
        assert!(retry_ran);
        assert_eq!(sched.retry_attempts, 1);
        assert!(sched.walked_slots.contains(&failed_slot));
        assert!(sched.retry_slots.is_empty());
        // Right after retry completes, pending stays throttled for one cooldown from `t_retry_done`.
        sched.try_flush_pending(
            t_retry_done + Duration::from_millis(500),
            &never_stop,
            &never_stop,
            |_, _, _, _, _, _| {
                panic!("pending sweep must wait one cooldown after retry completion");
            },
        );

        // Quiet-window entry clears pending queues and stops all further disk sweeps while
        // keeping zero-budget sinks collecting `CapturedDirty` handles.
        sched.handle_quiet_window(&never_stop);
        assert!(sched.pending_slots.is_empty());
        assert!(sched.pending_accounts.is_empty());
        let zero_sink = sched.make_pass_sink(false);
        assert_eq!(zero_sink.remaining_budget(), (0, 0));
        zero_sink.on_event(WarmWritesEvent::Batch {
            slots: vec![fresh_slot],
            accounts: vec![fresh_acct],
        });
        zero_sink.on_event(WarmWritesEvent::CapturedDirty(vec![std::sync::Weak::new()]));
        let zero_keys = zero_sink.take_keys().unwrap();
        assert!(zero_keys.slots.is_empty());
        assert!(zero_keys.accounts.is_empty());
        assert_eq!(zero_keys.captured_handles.len(), 1);
    }

    #[cfg(feature = "rayon")]
    #[test]
    fn prewarm_trie_sweep_default_policy_deadline_and_three_retry_backoff() {
        use ethrex_vm::backends::levm::{WarmWritesEvent, WarmWritesSink};

        let policy = PrewarmTrieSweepPolicy::default();
        let t0 = Instant::now();
        let remaining = Duration::from_secs(11);
        let (deadline, sweep_deadline) = policy.deadlines(t0, remaining);
        assert_eq!(
            deadline,
            Some(t0 + remaining),
            "pass deadline must equal now + remaining"
        );
        assert_eq!(
            sweep_deadline, deadline,
            "default policy must not apply an extra quiet window before the pass deadline"
        );
        let dl = deadline.unwrap();

        // Late mempool delta arriving 100ms before the pass deadline is still admitted and
        // flushed; once the deadline passes, a pending key queued before expiry is not flushed
        // and stays unmarked.
        let c = Address::from_low_u64_be(0x500);
        let late_slot = (c, H256::from_low_u64_be(1));
        let post_deadline_slot = (c, H256::from_low_u64_be(2));
        let late_acct = Address::from_low_u64_be(0x501);
        let mut late_sched = PrewarmTrieSweepState::new(policy);
        let before_dl = dl - Duration::from_millis(100);
        let stop_before_dl = || before_dl >= dl;
        let late_buf = {
            let sink = late_sched.make_pass_sink(!stop_before_dl());
            sink.on_event(WarmWritesEvent::Batch {
                slots: vec![late_slot],
                accounts: vec![late_acct],
            });
            sink.take_keys().unwrap()
        };
        late_sched.ingest_pass_keys(late_buf, &stop_before_dl, &stop_before_dl);
        let mut late_flushed = false;
        late_sched.try_flush_pending(
            before_dl,
            &stop_before_dl,
            &stop_before_dl,
            |slots, accounts, _, _, walked_s, walked_a| {
                late_flushed = true;
                walked_s.extend(slots.iter().copied());
                walked_a.extend(accounts.iter().copied());
                (1, true, before_dl + Duration::from_millis(10))
            },
        );
        assert!(late_flushed);
        assert!(late_sched.walked_slots.contains(&late_slot));

        // Queue a fresh key just before the deadline, then attempt to flush at `dl` (expired):
        // `pending_slots` is non-empty so `try_flush_pending` must honor `sweep_should_stop()`,
        // skip the sweep, and leave the key unmarked.
        let queued_before_dl_buf = {
            let sink = late_sched.make_pass_sink(!stop_before_dl());
            sink.on_event(WarmWritesEvent::Batch {
                slots: vec![post_deadline_slot],
                accounts: vec![],
            });
            sink.take_keys().unwrap()
        };
        late_sched.ingest_pass_keys(queued_before_dl_buf, &stop_before_dl, &stop_before_dl);
        assert!(late_sched.pending_slots.contains(&post_deadline_slot));
        let stop_at_dl = || dl >= sweep_deadline.unwrap();
        assert!(stop_at_dl());
        late_sched.try_flush_pending(dl, &stop_at_dl, &stop_at_dl, |_, _, _, _, _, _| {
            panic!("expired deadline must not start another sweep chunk");
        });
        assert!(!late_sched.walked_slots.contains(&post_deadline_slot));

        // Persistent + partial failure test under the default 3-retry policy:
        // verifies 1s -> 2s -> 4s completion-anchored backoff, partial progress pruning, no 4th
        // retry, and no re-admission of persistently failing keys from later mempool deltas.
        let never_stop = || false;
        let mut sched = PrewarmTrieSweepState::new(policy);
        let s_partial = (c, H256::from_low_u64_be(10));
        let s_perm_fail = (c, H256::from_low_u64_be(11));
        let a_perm_fail = Address::from_low_u64_be(0x502);

        let initial_buf = {
            let sink = sched.make_pass_sink(true);
            sink.on_event(WarmWritesEvent::Batch {
                slots: vec![s_partial, s_perm_fail],
                accounts: vec![a_perm_fail],
            });
            sink.take_keys().unwrap()
        };
        sched.ingest_pass_keys(initial_buf, &never_stop, &never_stop);
        let t_initial_done = t0 + Duration::from_millis(50);
        sched.try_flush_pending(t0, &never_stop, &never_stop, |_, _, _, _, _, _| {
            (0, false, t_initial_done)
        });
        assert_eq!(sched.retry_attempts, 0);
        assert_eq!(
            sched.next_retry_at,
            Some(t_initial_done + Duration::from_secs(1))
        );

        // Before 1s backoff: retry must not fire.
        sched.try_flush_retry(
            t_initial_done + Duration::from_millis(999),
            &never_stop,
            &never_stop,
            |_, _, _, _, _, _| panic!("retry 1 must wait full 1s backoff"),
        );

        // Retry 1 (at +1s): partially succeeds on `s_partial`, fails on `s_perm_fail` / `a_perm_fail`
        // -> schedules retry 2 with 2s completion-anchored backoff.
        let t_r1 = t_initial_done + Duration::from_secs(1);
        let t_r1_done = t_r1 + Duration::from_millis(200);
        let mut r1_ran = false;
        sched.try_flush_retry(
            t_r1,
            &never_stop,
            &never_stop,
            |slots, accounts, _, _, walked_s, _| {
                r1_ran = true;
                assert!(slots.contains(&s_partial) && slots.contains(&s_perm_fail));
                assert_eq!(accounts, &[a_perm_fail]);
                walked_s.insert(s_partial);
                (1, false, t_r1_done)
            },
        );
        assert!(r1_ran);
        assert_eq!(sched.retry_attempts, 1);
        assert!(sched.walked_slots.contains(&s_partial));
        assert_eq!(sched.retry_slots, vec![s_perm_fail]);
        assert_eq!(
            sched.next_retry_at,
            Some(t_r1_done + Duration::from_secs(2))
        );

        // Before 2s completion-anchored backoff: retry 2 must not fire.
        sched.try_flush_retry(
            t_r1_done + Duration::from_millis(1_999),
            &never_stop,
            &never_stop,
            |_, _, _, _, _, _| panic!("retry 2 must wait full 2s completion-anchored backoff"),
        );

        // Retry 2 (at +2s): fails again -> schedules retry 3 with 4s completion-anchored backoff.
        let t_r2 = t_r1_done + Duration::from_secs(2);
        let t_r2_done = t_r2 + Duration::from_millis(150);
        let mut r2_ran = false;
        sched.try_flush_retry(
            t_r2,
            &never_stop,
            &never_stop,
            |slots, accounts, _, _, _, _| {
                r2_ran = true;
                assert_eq!(slots, &[s_perm_fail]);
                assert_eq!(accounts, &[a_perm_fail]);
                (0, false, t_r2_done)
            },
        );
        assert!(r2_ran);
        assert_eq!(sched.retry_attempts, 2);
        assert_eq!(
            sched.next_retry_at,
            Some(t_r2_done + Duration::from_secs(4))
        );

        // Before 4s completion-anchored backoff: retry 3 must not fire.
        sched.try_flush_retry(
            t_r2_done + Duration::from_millis(3_999),
            &never_stop,
            &never_stop,
            |_, _, _, _, _, _| panic!("retry 3 must wait full 4s completion-anchored backoff"),
        );

        // Retry 3 (at +4s): final allowed retry fails -> clears retry queues and `next_retry_at`.
        let t_r3 = t_r2_done + Duration::from_secs(4);
        let t_r3_done = t_r3 + Duration::from_millis(100);
        let mut r3_ran = false;
        sched.try_flush_retry(
            t_r3,
            &never_stop,
            &never_stop,
            |slots, accounts, _, _, _, _| {
                r3_ran = true;
                assert_eq!(slots, &[s_perm_fail]);
                assert_eq!(accounts, &[a_perm_fail]);
                (0, false, t_r3_done)
            },
        );
        assert!(r3_ran);
        assert_eq!(sched.retry_attempts, 3);
        assert!(sched.retry_slots.is_empty());
        assert!(sched.retry_accounts.is_empty());
        assert!(sched.next_retry_at.is_none());

        // No 4th retry fires even much later.
        sched.try_flush_retry(
            t_r3_done + Duration::from_secs(30),
            &never_stop,
            &never_stop,
            |_, _, _, _, _, _| panic!("must not execute a 4th retry beyond max_retries=3"),
        );

        // A later mempool delta repeating the permanently failing keys must not re-admit them
        // into `pending_*` because they remain recorded in `attempted_*`.
        let repeat_buf = {
            let sink = sched.make_pass_sink(true);
            sink.on_event(WarmWritesEvent::Batch {
                slots: vec![s_perm_fail],
                accounts: vec![a_perm_fail],
            });
            sink.take_keys().unwrap()
        };
        assert!(repeat_buf.slots.is_empty());
        assert!(repeat_buf.accounts.is_empty());
        sched.ingest_pass_keys(repeat_buf, &never_stop, &never_stop);
        assert!(sched.pending_slots.is_empty());
        assert!(sched.pending_accounts.is_empty());
    }

    #[cfg(feature = "rayon")]
    #[test]
    fn filter_ready_cached_memoizes_unreadable_sender_failures() {
        use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};

        struct CountingFailingDb {
            ok_sender: Address,
            calls: AtomicUsize,
        }

        impl ethrex_levm::db::Database for CountingFailingDb {
            fn get_account_state(
                &self,
                address: Address,
            ) -> Result<ethrex_common::types::AccountState, ethrex_levm::errors::DatabaseError>
            {
                self.calls.fetch_add(1, AtomicOrdering::Relaxed);
                if address == self.ok_sender {
                    Ok(ethrex_common::types::AccountState {
                        nonce: 2,
                        balance: U256::zero(),
                        storage_root: H256::zero(),
                        code_hash: H256::zero(),
                    })
                } else {
                    Err(ethrex_levm::errors::DatabaseError::Custom(
                        "transient read error".into(),
                    ))
                }
            }
            fn get_storage_value(
                &self,
                _: Address,
                _: H256,
            ) -> Result<U256, ethrex_levm::errors::DatabaseError> {
                unreachable!()
            }
            fn get_block_hash(&self, _: u64) -> Result<H256, ethrex_levm::errors::DatabaseError> {
                unreachable!()
            }
            fn get_chain_config(
                &self,
            ) -> Result<ethrex_common::types::ChainConfig, ethrex_levm::errors::DatabaseError>
            {
                unreachable!()
            }
            fn get_account_code(
                &self,
                _: H256,
            ) -> Result<ethrex_common::types::Code, ethrex_levm::errors::DatabaseError>
            {
                unreachable!()
            }
            fn get_code_metadata(
                &self,
                _: H256,
            ) -> Result<ethrex_common::types::CodeMetadata, ethrex_levm::errors::DatabaseError>
            {
                unreachable!()
            }
        }

        let (ok, ok2) = make_tx(0x01, 2, 100, 50, 21_000);
        let (bad, bad7) = make_tx(0x02, 7, 100, 50, 21_000);
        let db = CountingFailingDb {
            ok_sender: ok,
            calls: AtomicUsize::new(0),
        };
        let mut nonce_cache = SeededHashMap::default();

        for _ in 0..3 {
            let mut txs = SeededHashMap::default();
            txs.insert(ok, vec![ok2.clone()]);
            txs.insert(bad, vec![bad7.clone()]);
            let ready = filter_ready_cached(txs, &db, &mut nonce_cache, &|| false);
            assert_eq!(ready.len(), 2);
        }
        assert_eq!(
            db.calls.load(AtomicOrdering::Relaxed),
            2,
            "both readable and unreadable senders must be memoized across delta ticks"
        );
    }

    #[cfg(feature = "rayon")]
    #[test]
    fn filter_ready_cached_batch_prefetches_unseen_senders_with_exact_prefixes() {
        use ethrex_common::constants::EMPTY_KECCAK_HASH;
        use ethrex_levm::db::CachingDatabase;
        use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};

        fn make_tx_for(sender: Address, nonce: u64) -> MempoolTransaction {
            let tx = Transaction::EIP1559Transaction(EIP1559Transaction {
                nonce,
                gas_limit: 21_000,
                max_fee_per_gas: U256::from(100u64),
                max_priority_fee_per_gas: U256::from(50u64),
                ..Default::default()
            });
            MempoolTransaction::new(tx, sender)
        }

        struct BatchCountingDb {
            nonces: SeededHashMap<Address, u64>,
            point_calls: AtomicUsize,
            batch_calls: AtomicUsize,
            batch_sizes: Mutex<Vec<usize>>,
        }

        impl BatchCountingDb {
            fn state_for(&self, address: Address) -> ethrex_common::types::AccountState {
                ethrex_common::types::AccountState {
                    nonce: self.nonces.get(&address).copied().unwrap_or(0),
                    balance: U256::zero(),
                    storage_root: H256::zero(),
                    code_hash: *EMPTY_KECCAK_HASH,
                }
            }
        }

        impl ethrex_levm::db::Database for BatchCountingDb {
            fn get_account_state(
                &self,
                address: Address,
            ) -> Result<ethrex_common::types::AccountState, ethrex_levm::errors::DatabaseError>
            {
                self.point_calls.fetch_add(1, AtomicOrdering::Relaxed);
                Ok(self.state_for(address))
            }
            fn get_account_states_batch(
                &self,
                addresses: &[Address],
            ) -> Result<Vec<ethrex_common::types::AccountState>, ethrex_levm::errors::DatabaseError>
            {
                self.batch_calls.fetch_add(1, AtomicOrdering::Relaxed);
                self.batch_sizes.lock().unwrap().push(addresses.len());
                Ok(addresses.iter().map(|a| self.state_for(*a)).collect())
            }
            fn get_storage_value(
                &self,
                _: Address,
                _: H256,
            ) -> Result<U256, ethrex_levm::errors::DatabaseError> {
                unreachable!()
            }
            fn get_block_hash(&self, _: u64) -> Result<H256, ethrex_levm::errors::DatabaseError> {
                unreachable!()
            }
            fn get_chain_config(
                &self,
            ) -> Result<ethrex_common::types::ChainConfig, ethrex_levm::errors::DatabaseError>
            {
                unreachable!()
            }
            fn get_account_code(
                &self,
                _: H256,
            ) -> Result<ethrex_common::types::Code, ethrex_levm::errors::DatabaseError>
            {
                unreachable!()
            }
            fn get_code_metadata(
                &self,
                _: H256,
            ) -> Result<ethrex_common::types::CodeMetadata, ethrex_levm::errors::DatabaseError>
            {
                unreachable!()
            }
        }

        let total_senders = NONCE_PREFETCH_CHUNK_SIZE + 50;
        let mut nonces = SeededHashMap::default();
        let mut txs_batched = SeededHashMap::default();
        let mut txs_serial = SeededHashMap::default();
        for i in 1..=(total_senders as u64) {
            let sender = Address::from_low_u64_be(i);
            let account_nonce = (i % 7) + 1;
            nonces.insert(sender, account_nonce);
            let txs = match i % 4 {
                // Stale + ready prefix + gap
                0 => vec![
                    make_tx_for(sender, account_nonce - 1),
                    make_tx_for(sender, account_nonce),
                    make_tx_for(sender, account_nonce + 1),
                    make_tx_for(sender, account_nonce + 3),
                ],
                // Purely stale (dropped completely)
                1 => vec![make_tx_for(sender, account_nonce - 1)],
                // Purely gapped (dropped completely)
                2 => vec![make_tx_for(sender, account_nonce + 1)],
                // Exact ready single tx
                _ => vec![make_tx_for(sender, account_nonce)],
            };
            txs_batched.insert(sender, txs.clone());
            txs_serial.insert(sender, txs);
        }

        let inner = Arc::new(BatchCountingDb {
            nonces: nonces.clone(),
            point_calls: AtomicUsize::new(0),
            batch_calls: AtomicUsize::new(0),
            batch_sizes: Mutex::new(Vec::new()),
        });
        let cache = CachingDatabase::new(inner.clone(), false);
        let mut nonce_cache = SeededHashMap::default();

        let ready_batched = filter_ready_cached(txs_batched, &cache, &mut nonce_cache, &|| false);

        // Compare against serial non-caching path to verify exact identical ready prefixes.
        let serial_db = BatchCountingDb {
            nonces,
            point_calls: AtomicUsize::new(0),
            batch_calls: AtomicUsize::new(0),
            batch_sizes: Mutex::new(Vec::new()),
        };
        let mut serial_cache = SeededHashMap::default();
        let ready_serial =
            filter_ready_cached(txs_serial, &serial_db, &mut serial_cache, &|| false);

        assert_eq!(ready_batched.len(), ready_serial.len());
        for (sender, expected_txs) in &ready_serial {
            let got_nonces: Vec<u64> = ready_batched[sender]
                .iter()
                .map(|t| t.transaction().nonce())
                .collect();
            let expected_nonces: Vec<u64> = expected_txs
                .iter()
                .map(|t| t.transaction().nonce())
                .collect();
            assert_eq!(got_nonces, expected_nonces);
        }

        // All 306 unseen senders were prefetched in two batches (256 + 50), zero point reads.
        assert_eq!(inner.point_calls.load(AtomicOrdering::Relaxed), 0);
        assert_eq!(inner.batch_calls.load(AtomicOrdering::Relaxed), 2);
        assert_eq!(
            *inner.batch_sizes.lock().unwrap(),
            vec![NONCE_PREFETCH_CHUNK_SIZE, 50]
        );

        // Second tick with the same senders + 20 new senders prefetches only the 20 unseen.
        let mut tick2 = SeededHashMap::default();
        for i in 1..=((total_senders + 20) as u64) {
            let sender = Address::from_low_u64_be(i);
            tick2.insert(sender, vec![make_tx_for(sender, 0)]);
        }
        let _ = filter_ready_cached(tick2, &cache, &mut nonce_cache, &|| false);
        assert_eq!(inner.point_calls.load(AtomicOrdering::Relaxed), 0);
        assert_eq!(inner.batch_calls.load(AtomicOrdering::Relaxed), 3);
        assert_eq!(
            *inner.batch_sizes.lock().unwrap(),
            vec![NONCE_PREFETCH_CHUNK_SIZE, 50, 20]
        );
    }

    #[cfg(feature = "rayon")]
    #[test]
    fn filter_ready_cached_stops_between_prefetch_chunks_on_cancellation() {
        use ethrex_common::constants::EMPTY_KECCAK_HASH;
        use ethrex_levm::db::CachingDatabase;
        use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};

        struct CancelAfterFirstBatchDb {
            stop_flag: Arc<AtomicBool>,
            batch_calls: AtomicUsize,
            point_calls: AtomicUsize,
        }

        impl ethrex_levm::db::Database for CancelAfterFirstBatchDb {
            fn get_account_state(
                &self,
                _: Address,
            ) -> Result<ethrex_common::types::AccountState, ethrex_levm::errors::DatabaseError>
            {
                self.point_calls.fetch_add(1, AtomicOrdering::Relaxed);
                Ok(ethrex_common::types::AccountState {
                    nonce: 0,
                    balance: U256::zero(),
                    storage_root: H256::zero(),
                    code_hash: *EMPTY_KECCAK_HASH,
                })
            }
            fn get_account_states_batch(
                &self,
                addresses: &[Address],
            ) -> Result<Vec<ethrex_common::types::AccountState>, ethrex_levm::errors::DatabaseError>
            {
                self.batch_calls.fetch_add(1, AtomicOrdering::Relaxed);
                self.stop_flag.store(true, AtomicOrdering::Release);
                Ok(vec![
                    ethrex_common::types::AccountState {
                        nonce: 0,
                        balance: U256::zero(),
                        storage_root: H256::zero(),
                        code_hash: *EMPTY_KECCAK_HASH,
                    };
                    addresses.len()
                ])
            }
            fn get_storage_value(
                &self,
                _: Address,
                _: H256,
            ) -> Result<U256, ethrex_levm::errors::DatabaseError> {
                unreachable!()
            }
            fn get_block_hash(&self, _: u64) -> Result<H256, ethrex_levm::errors::DatabaseError> {
                unreachable!()
            }
            fn get_chain_config(
                &self,
            ) -> Result<ethrex_common::types::ChainConfig, ethrex_levm::errors::DatabaseError>
            {
                unreachable!()
            }
            fn get_account_code(
                &self,
                _: H256,
            ) -> Result<ethrex_common::types::Code, ethrex_levm::errors::DatabaseError>
            {
                unreachable!()
            }
            fn get_code_metadata(
                &self,
                _: H256,
            ) -> Result<ethrex_common::types::CodeMetadata, ethrex_levm::errors::DatabaseError>
            {
                unreachable!()
            }
        }

        let stop_flag = Arc::new(AtomicBool::new(false));
        let inner = Arc::new(CancelAfterFirstBatchDb {
            stop_flag: stop_flag.clone(),
            batch_calls: AtomicUsize::new(0),
            point_calls: AtomicUsize::new(0),
        });
        let cache = CachingDatabase::new(inner.clone(), false);

        let mut txs = SeededHashMap::default();
        for i in 1..=((NONCE_PREFETCH_CHUNK_SIZE * 3) as u64) {
            let sender = Address::from_low_u64_be(i);
            let tx = Transaction::EIP1559Transaction(EIP1559Transaction {
                nonce: 0,
                gas_limit: 21_000,
                max_fee_per_gas: U256::from(100u64),
                max_priority_fee_per_gas: U256::from(50u64),
                ..Default::default()
            });
            txs.insert(sender, vec![MempoolTransaction::new(tx, sender)]);
        }

        let mut nonce_cache = SeededHashMap::default();
        let ready = filter_ready_cached(txs, &cache, &mut nonce_cache, &|| {
            stop_flag.load(AtomicOrdering::Acquire)
        });

        assert!(ready.is_empty(), "cancelled prefetch must return empty");
        assert_eq!(
            inner.batch_calls.load(AtomicOrdering::Relaxed),
            1,
            "must stop immediately after the first chunk when should_stop() fires"
        );
        assert_eq!(inner.point_calls.load(AtomicOrdering::Relaxed), 0);
    }

    #[cfg(feature = "rayon")]
    #[test]
    fn trie_sweep_sorts_dirty_slots_by_contract_for_locality() {
        use ethrex_vm::backends::levm::{WarmWritesEvent, WarmWritesSink};

        let mut sched = PrewarmTrieSweepState::new(PrewarmTrieSweepPolicy::default());
        let c1 = Address::from_low_u64_be(0x10);
        let c2 = Address::from_low_u64_be(0x20);
        let c3 = Address::from_low_u64_be(0x30);
        let s_a = H256::from_low_u64_be(1);
        let s_b = H256::from_low_u64_be(2);
        let buf = {
            let sink = sched.make_pass_sink(true);
            sink.on_event(WarmWritesEvent::Batch {
                slots: vec![(c3, s_b), (c1, s_b), (c2, s_a), (c1, s_a)],
                accounts: vec![c1],
            });
            sink.take_keys().unwrap()
        };
        let never_stop = || false;
        sched.ingest_pass_keys(buf, &never_stop, &never_stop);
        let t0 = Instant::now();
        let mut observed_slots = Vec::new();
        sched.try_flush_pending(
            t0,
            &never_stop,
            &never_stop,
            |slots, accounts, _, _, walked_s, walked_a| {
                observed_slots = slots.to_vec();
                walked_s.extend(slots.iter().copied());
                walked_a.extend(accounts.iter().copied());
                (1, true, t0)
            },
        );
        assert_eq!(
            observed_slots,
            vec![(c1, s_a), (c1, s_b), (c2, s_a), (c3, s_b)]
        );
    }

    #[cfg(feature = "rayon")]
    #[test]
    fn prewarmed_cache_preserves_live_mismatch_and_evicts_expired_mismatch() {
        use crate::PrewarmedCache;
        use ethrex_common::types::Fork;
        use ethrex_vm::backends::CachingDatabase;

        let parent_a = H256::repeat_byte(0xaa);
        let parent_b = H256::repeat_byte(0xbb);
        let db: Arc<dyn ethrex_vm::backends::LevmDatabase> = Arc::new(OneReadableSenderDb {
            ok_sender: Address::zero(),
            nonce: 0,
        });
        let make_entry = |parent_hash: H256, fork: Fork, deadline_unix: u64| PrewarmedEntry {
            parent_hash,
            parent_state_root: H256::zero(),
            fork,
            deadline_unix,
            state_view: None,
            cache: Arc::new(CachingDatabase::new(Arc::clone(&db), false)),
            flat_view: None,
            commit_generation: 0,
            prewarmed_txs: Arc::new(ethrex_vm::backends::levm::PrewarmedTxMap::new()),
            prewarmed_trie_nodes: None,
            consumed: crate::PrewarmConsumedGuard(Arc::new(AtomicBool::new(false))),
        };

        let slot = PrewarmedCache::default();
        *slot.0.lock().unwrap() = Some(make_entry(parent_a, Fork::Prague, 1_000));

        // 1. Live non-matching parent/fork must NOT destroy the cached entry.
        assert!(
            slot.take_matching_or_evict_expired(parent_b, Fork::Prague, 999)
                .is_none()
        );
        assert!(slot.0.lock().unwrap().is_some());
        assert!(
            slot.take_matching_or_evict_expired(parent_a, Fork::Osaka, 999)
                .is_none()
        );
        assert!(slot.0.lock().unwrap().is_some());

        // 2. Matching parent + fork consumes the preserved entry.
        let taken = slot.take_matching_or_evict_expired(parent_a, Fork::Prague, 999);
        assert!(taken.is_some());
        assert!(slot.0.lock().unwrap().is_none());

        // 3. Expired non-matching entry IS evicted so pinned snapshots cannot leak.
        *slot.0.lock().unwrap() = Some(make_entry(parent_a, Fork::Prague, 1_000));
        assert!(
            slot.take_matching_or_evict_expired(parent_b, Fork::Prague, 1_000)
                .is_none()
        );
        assert!(
            slot.0.lock().unwrap().is_none(),
            "expired mismatched entry must be evicted"
        );

        // 4. Idle grace eviction preserves an entry within the grace window (for child/missed-slot
        // reuse) and evicts it once grace elapses even without block arrivals.
        *slot.0.lock().unwrap() = Some(make_entry(parent_a, Fork::Prague, 1_000));
        slot.evict_expired(1_023, 24);
        assert!(slot.0.lock().unwrap().is_some());
        slot.evict_expired(1_024, 24);
        assert!(slot.0.lock().unwrap().is_none());
    }

    #[test]
    fn a_cancel_handle_cancels_the_newest_pass() {
        let handle = PrewarmHandle {
            control: Arc::new(PrewarmControl::new()),
        };
        let cancelled = || {
            let state = handle.control.lock();
            let request = state.request.as_ref().unwrap();
            request.cancel.cancelled.load(Ordering::Acquire)
        };
        handle.trigger(BlockHeader::default());
        let replaced = handle.control.lock().current_cancel.clone();
        handle.trigger(BlockHeader::default());
        assert!(replaced.cancelled.load(Ordering::Acquire));
        assert!(!cancelled());

        handle.cancel_handle().cancel_current();
        assert!(cancelled());
    }

    /// A chain at the state of its genesis, and a head to prewarm the child of. The child is due
    /// long after any test ends, so only a cancellation ends a pass for it.
    #[cfg(feature = "rayon")]
    async fn chain_and_head() -> (Arc<Blockchain>, BlockHeader) {
        use ethrex_storage::{EngineType, Store};

        let genesis = include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../fixtures/genesis/l1.json"
        ));
        let genesis: ethrex_common::types::Genesis = serde_json::from_str(genesis).unwrap();
        let mut store = Store::new("", EngineType::InMemory).unwrap();
        store.add_initial_state(genesis.clone()).await.unwrap();
        let mut head = genesis.get_block().header;
        head.hash = Default::default();
        head.timestamp = unix_now() + 3_600;
        let blockchain = Blockchain::new(store, crate::BlockchainOptions::default());
        (Arc::new(blockchain), head)
    }

    #[cfg(feature = "rayon")]
    fn wait_until(what: &str, done: impl Fn() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(20);
        while !done() {
            assert!(Instant::now() < deadline, "timed out waiting until {what}");
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    /// Draining SHALL cancel the pass that runs, drop the state it pins and end the worker, and
    /// no pass SHALL start afterwards.
    #[cfg(feature = "rayon")]
    #[tokio::test]
    async fn draining_ends_a_running_pass_and_its_worker_for_good() {
        let (blockchain, head) = chain_and_head().await;
        let handle = MempoolPrewarmer::spawn(blockchain.clone()).expect("prewarming is enabled");
        let pins_state = || {
            let slot = blockchain.prewarmed.0.lock().unwrap();
            slot.as_ref()
                .is_some_and(|entry| entry.state_view.is_some())
        };
        handle.trigger(head.clone());
        wait_until("the pass pins the state it warms", pins_state);
        assert_eq!(Arc::strong_count(&blockchain), 2, "the worker holds one");

        let stop = handle.cancel_handle();
        assert!(stop.drain(Duration::from_secs(20)));
        assert!(!pins_state());
        assert_eq!(Arc::strong_count(&blockchain), 1, "no worker is left");

        handle.trigger(head);
        assert!(handle.control.lock().request.is_none());
        assert!(stop.drain(Duration::ZERO), "draining twice changes nothing");
    }

    /// A pass that does not stop SHALL make a drain fail once its time is up, not hang it.
    #[cfg(feature = "rayon")]
    #[tokio::test]
    async fn draining_gives_up_on_a_pass_that_ignores_its_cancellation() {
        use std::sync::mpsc;

        let (blockchain, head) = chain_and_head().await;
        let (started, has_started) = mpsc::channel();
        let (release, released) = mpsc::channel::<()>();
        let handle = MempoolPrewarmer::spawn_worker(blockchain, move |_, req| {
            started.send(req.cancel).unwrap();
            let _ = released.recv();
        })
        .unwrap();
        handle.trigger(head);
        let cancel = has_started.recv_timeout(Duration::from_secs(20)).unwrap();
        assert!(!cancel.is_cancelled());

        let stop = handle.cancel_handle();
        assert!(!stop.drain(Duration::from_millis(50)));
        assert!(cancel.is_cancelled());

        drop(release);
        assert!(stop.drain(Duration::from_secs(20)));
    }

    /// Dropping the handle that triggers the passes SHALL end an idle worker at once, also while
    /// a cancel handle is kept.
    #[cfg(feature = "rayon")]
    #[tokio::test]
    async fn dropping_the_handle_ends_an_idle_worker() {
        let (blockchain, _) = chain_and_head().await;
        let handle = MempoolPrewarmer::spawn(blockchain).expect("prewarming is enabled");
        let kept = handle.cancel_handle();
        assert!(!kept.control.lock().worker_exited);
        drop(handle);
        wait_until("the worker exits", || kept.control.lock().worker_exited);
    }

    #[cfg(feature = "rayon")]
    #[test]
    fn split_warm_set_primary_tier_preserves_sender_chains_and_tip_order() {
        let (s1, t1a) = make_tx(1, 0, 100, 50, 200_000);
        let (_, t1b) = make_tx(1, 1, 100, 50, 200_000);
        let (s2, t2a) = make_tx(2, 0, 100, 30, 300_000);
        let (_, t2b) = make_tx(2, 1, 100, 30, 300_000);
        let (s3, t3a) = make_tx(3, 0, 100, 10, 500_000);

        let warm_set = vec![(t1a, s1), (t1b, s1), (t2a, s2), (t2b, s2), (t3a, s3)];
        // Primary budget = 500_000: s1 (400k) < 500k, adding s2 (600k -> 1_000k >= 500k) keeps
        // s2's whole contiguous sender chain in primary and routes s3 to overflow.
        let (primary, overflow) = split_warm_set_primary_tier(warm_set, 500_000);
        let primary_senders: Vec<Address> = primary.iter().map(|(_, s)| *s).collect();
        let overflow_senders: Vec<Address> = overflow.iter().map(|(_, s)| *s).collect();
        assert_eq!(primary_senders, vec![s1, s1, s2, s2]);
        assert_eq!(overflow_senders, vec![s3]);

        // Splitting BEFORE delta-filtering preserves the primary boundary on later ticks:
        // when s1 and s2 were already warmed, s3 stays in overflow instead of getting promoted.
        let mut warmed_senders: SeededHashMap<Address, Vec<H256>> = Default::default();
        record_warmed_senders(&primary, &mut warmed_senders);
        let delta_primary = filter_delta_warm_set(primary, &warmed_senders);
        let delta_overflow = filter_delta_warm_set(overflow, &warmed_senders);
        assert!(delta_primary.is_empty());
        assert_eq!(
            delta_overflow.iter().map(|(_, s)| *s).collect::<Vec<_>>(),
            vec![s3]
        );
    }

    #[cfg(feature = "rayon")]
    #[test]
    fn warm_dirty_trie_nodes_stops_without_rocksdb_fallback_when_budget_exhausted() {
        use ethrex_common::constants::EMPTY_TRIE_HASH;
        let store = ethrex_storage::Store::new("", ethrex_storage::EngineType::InMemory).unwrap();
        let cancel = Arc::new(AtomicBool::new(false));
        let consumed = Arc::new(AtomicBool::new(false));
        let slots = vec![
            (Address::from_low_u64_be(1), H256::from_low_u64_be(2)),
            (Address::from_low_u64_be(4), H256::from_low_u64_be(5)),
        ];
        let accounts = vec![Address::from_low_u64_be(3), Address::from_low_u64_be(6)];

        // 1. Sealed handoff returns immediately without walking or issuing fallback reads.
        let sealed_handoff =
            ethrex_storage::PrewarmedTrieHandoff::with_limits(*EMPTY_TRIE_HASH, 4, 4096);
        sealed_handoff.seal();
        let mut walked_s = SeededHashSet::default();
        let mut walked_a = SeededHashSet::default();
        let (nodes, ok) = warm_dirty_trie_nodes_chunked(
            &store,
            *EMPTY_TRIE_HASH,
            &sealed_handoff,
            &slots,
            &accounts,
            1,
            1,
            &mut walked_s,
            &mut walked_a,
            &cancel,
            None,
            &|| consumed.load(Ordering::Acquire),
        );
        assert_eq!(nodes, 0);
        assert!(ok);
        assert!(walked_s.is_empty());
        assert!(walked_a.is_empty());

        // 2. Exhausted handoff (`!has_budget()`) stops trie sweeping completely with ZERO
        // RocksDB fallback reads (does not walk remaining slots or accounts and returns `ok = true`
        // so callers do not schedule futile retries).
        let exhausted_handoff =
            ethrex_storage::PrewarmedTrieHandoff::with_limits(*EMPTY_TRIE_HASH, 0, 0);
        assert!(!exhausted_handoff.has_budget());
        let (nodes_ex, ok_ex) = warm_dirty_trie_nodes_chunked(
            &store,
            *EMPTY_TRIE_HASH,
            &exhausted_handoff,
            &slots,
            &accounts,
            1,
            1,
            &mut walked_s,
            &mut walked_a,
            &cancel,
            None,
            &|| consumed.load(Ordering::Acquire),
        );
        assert_eq!(nodes_ex, 0);
        assert!(ok_ex);
        assert!(
            walked_s.is_empty(),
            "exhausted handoff must not fall back to walking remaining slots"
        );
        assert!(
            walked_a.is_empty(),
            "exhausted handoff must not fall back to walking remaining accounts"
        );

        // 3. Consumed takeover stop signal halts bounded handoff sweeps immediately even when
        // the handoff still has budget and `cancel` has not fired.
        let budgeted_handoff =
            ethrex_storage::PrewarmedTrieHandoff::with_limits(*EMPTY_TRIE_HASH, 16, 16_384);
        assert!(budgeted_handoff.has_budget());
        consumed.store(true, Ordering::Release);
        let (nodes_c, ok_c) = warm_dirty_trie_nodes_chunked(
            &store,
            *EMPTY_TRIE_HASH,
            &budgeted_handoff,
            &slots,
            &accounts,
            1,
            1,
            &mut walked_s,
            &mut walked_a,
            &cancel,
            None,
            &|| consumed.load(Ordering::Acquire),
        );
        assert_eq!(nodes_c, 0);
        assert!(!ok_c);
        assert!(walked_s.is_empty());
        assert!(walked_a.is_empty());

        // 4. With active budget and no stop signal, bounded sweep completes cleanly and records
        // walked keys.
        consumed.store(false, Ordering::Release);
        let (nodes_ok, ok_active) = warm_dirty_trie_nodes_chunked(
            &store,
            *EMPTY_TRIE_HASH,
            &budgeted_handoff,
            &slots,
            &accounts,
            1,
            1,
            &mut walked_s,
            &mut walked_a,
            &cancel,
            None,
            &|| consumed.load(Ordering::Acquire),
        );
        assert_eq!(nodes_ok, 0);
        assert!(ok_active);
        assert_eq!(walked_s.len(), slots.len());
        assert_eq!(walked_a.len(), accounts.len());
    }
}
