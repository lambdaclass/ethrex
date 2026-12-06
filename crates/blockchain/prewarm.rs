//! Mempool-driven state pre-warming.
//!
//! After each imported block, speculatively executes top-of-mempool
//! transactions against the new head state during the idle inter-slot gap,
//! refreshing as new transactions arrive until the next block lands or the
//! slot boundary passes. The warmth reaches the next block three ways: the
//! decoded per-slot `CachingDatabase` is handed to `execute_block_pipeline`
//! when the parent state and fork match (see `Blockchain::prewarmed`), the
//! reads populate the persistent caches underneath (RocksDB block cache,
//! code cache), and `warm_dirty_trie_nodes` prefetches the dirty accounts' and
//! storage slots' trie paths via `Store::prefetch_trie_nodes_with_depth_ranges` so
//! the merkleizer finds interior nodes warm. Strictly read-only:
//! speculative execution results are discarded and never reach shared
//! state, so a wrong prediction costs wasted I/O, never incorrect state.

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
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, mpsc};
#[cfg(feature = "rayon")]
use std::time::{Duration, Instant};
use std::time::{SystemTime, UNIX_EPOCH};
#[cfg(feature = "rayon")]
use tracing::info;
use tracing::warn;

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
/// hosts (`effective_fast_cpus() <= 12`) so the CPU exits sustained PL1/thermal load,
/// refills turbo headroom, and finishes before `engine_newPayload` arrives.
const PREWARM_STOP_BEFORE_SLOT_SECS_NUC: u64 = 1;

/// Warming deadline for the child slot. On hybrid/low-core hosts (`<= 12` fast CPUs)
/// stops 1s before the slot boundary to preserve PL2 turbo headroom; on larger servers
/// stops at the slot boundary (`parent_timestamp + SLOT_DURATION_SECS`) so prewarming
/// is finished before the block arrives (~1–2s into the slot).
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

/// Trims each sender's snapshot to its ready contiguous prefix (see
/// [`trim_to_ready`]) using the account nonce from parent state, memoizing
/// immutable parent-state nonces across delta ticks in `nonce_cache` so
/// thousands of mempool senders are not re-probed on every tick.
#[cfg(feature = "rayon")]
fn filter_ready_cached(
    mut txs_by_sender: SeededHashMap<Address, Vec<MempoolTransaction>>,
    db: &dyn ethrex_vm::backends::LevmDatabase,
    nonce_cache: &mut SeededHashMap<Address, u64>,
    should_stop: &dyn Fn() -> bool,
) -> SeededHashMap<Address, Vec<MempoolTransaction>> {
    use ethrex_vm::backends::LevmDatabase;
    let mut cancelled = false;
    txs_by_sender.retain(|sender, txs| {
        if cancelled || should_stop() {
            cancelled = true;
            return false;
        }
        let nonce = if let Some(&cached) = nonce_cache.get(sender) {
            Some(cached)
        } else if let Ok(acc) = LevmDatabase::get_account_state(db, *sender) {
            nonce_cache.insert(*sender, acc.nonce);
            Some(acc.nonce)
        } else {
            None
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
                    .all(|((mtx, _), h)| mtx.tx_hash() == *h)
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
            .map(|(mtx, _)| mtx.tx_hash())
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

pub struct PrewarmHandle {
    sender: mpsc::Sender<PrewarmRequest>,
    /// Cancel signal of the most recently triggered pass. `trigger` replaces
    /// it, `cancel_current` fires it. Both are called only from the single
    /// block-executor thread, so replace/fire cannot race.
    current_cancel: Mutex<Arc<PrewarmCancel>>,
}

#[cfg_attr(not(feature = "rayon"), allow(dead_code))]
fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

impl PrewarmHandle {
    /// Fires the cancel signal of the most recently triggered pass and wakes
    /// its idle poll sleep immediately so in-flight warming stops competing
    /// with execution and drops its `CachingDatabase` reference promptly.
    pub fn cancel_current(&self) {
        if let Ok(flag) = self.current_cancel.lock() {
            flag.cancel();
        }
    }

    /// Queues a warming pass for the child of `parent_header` (the newly
    /// imported head), cancelling any previous pass and installing a fresh
    /// cancel signal as the current one.
    pub fn trigger(&self, parent_header: BlockHeader) {
        let cancel = Arc::new(PrewarmCancel::new());
        if let Ok(mut current) = self.current_cancel.lock() {
            let prev = std::mem::replace(&mut *current, cancel.clone());
            prev.cancel();
        }
        let deadline_unix = next_slot_deadline_unix(parent_header.timestamp);
        let _ = self.sender.send(PrewarmRequest {
            parent_header,
            cancel,
            deadline_unix,
        });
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
            let (sender, receiver) = mpsc::channel::<PrewarmRequest>();
            std::thread::Builder::new()
                .name("mempool_prewarmer".to_string())
                .spawn(move || {
                    while let Ok(mut req) = receiver.recv() {
                        // Drain to the newest request; stale ones are already cancelled.
                        while let Ok(next) = receiver.try_recv() {
                            req = next;
                        }
                        // A panic inside a pass (speculating on arbitrary
                        // mempool txs) must not kill this loop: the worker is
                        // the feature — if it dies, every later trigger sends
                        // to a dropped receiver and prewarming silently
                        // disables itself for the rest of the process.
                        if let Err(payload) =
                            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                                run_pass(&blockchain, max_workers, req)
                            }))
                        {
                            ethrex_vm::backends::levm::dispose_panic_payload(payload);
                            warn!("Prewarm pass panicked; worker continuing");
                        }
                    }
                })
                .inspect_err(|e| warn!("Mempool prewarm disabled: worker spawn failed: {e}"))
                .ok()?;
            Some(PrewarmHandle {
                sender,
                current_cancel: Mutex::new(Arc::new(PrewarmCancel::new())),
            })
        }
    }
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
        header.excess_blob_gas = Some(calc_excess_blob_gas(parent, schedule, fork));
        header.blob_gas_used = Some(0);
    }

    // DB stack pinned at the parent (head) state via an unshared snapshot view,
    // mirroring execute_block_pipeline: StoreVmDatabase(StateView) -> CachingDatabase.
    // Pinning ensures a concurrent commit or reorg cannot expose newer disk state if
    // execution later wraps this cache in `DirectFlatView` and a flat entry evicts.
    // Capture the trie commit generation BEFORE any reads can populate `cache` so merkleization
    // can verify no disk commit overlapped the live point reads handed over in `PrewarmedEntry`.
    let commit_generation = blockchain.storage.trie_commit_generation();
    let vm_db = match StoreVmDatabase::new_with_unshared_state_view(
        blockchain.storage.clone(),
        parent.clone(),
    ) {
        Ok(vm_db) => vm_db,
        Err(e) => {
            warn!("Prewarm pass skipped: state db unavailable: {e}");
            return;
        }
    };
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
    let flat_view = blockchain.flat_state.view_at(parent.hash(), warmed_fork);
    if let Some(view) = &flat_view {
        cache.attach_flat_state(view.clone());
    }
    let cache_dyn: Arc<dyn ethrex_vm::backends::LevmDatabase> = cache.clone();

    // Publish the cache for handoff: `execute_block_pipeline` seeds the next
    // block's execution with it when the parent hash and fork match (see
    // `PrewarmedCache`). Published at slot start so even a cut-short pass
    // hands over whatever it warmed; entries written by an in-flight delta
    // after cancellation are still valid parent-state reads.
    let prewarmed_txs = Arc::new(ethrex_vm::backends::levm::PrewarmedTxMap::new());
    if let Ok(mut slot) = blockchain.prewarmed.0.lock() {
        *slot = Some(PrewarmedEntry {
            parent_hash: parent.hash(),
            fork: warmed_fork,
            cache: cache.clone(),
            flat_view,
            commit_generation,
            #[cfg(feature = "rayon")]
            prewarmed_txs: prewarmed_txs.clone(),
        });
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
    let deadline_instant = Instant::now().checked_add(remaining);
    let deadline_reached =
        move || deadline_instant.map_or_else(|| unix_now() >= deadline, |dl| Instant::now() >= dl);
    // End the slot once its cache holds as much bytecode as the node's code cache is
    // configured to keep.
    let code_budget = blockchain.storage.code_cache_budget_bytes();
    let budget_cache = cache.clone();
    // Coarse stop check used between passes/ticks (checks deadline & code budget).
    let should_stop = move || {
        cancel.is_cancelled() || deadline_reached() || budget_cache.code_bytes() >= code_budget
    };
    // Low-overhead stop check passed to LEVM's per-JUMP cancel hook: checks the cancel
    // flag and code-byte budget on every jump (two relaxed atomic loads, ~1ns) and samples
    // the slot deadline every 1024 jumps via a thread-local counter so long speculative
    // transactions still honor both limits promptly without invoking the clock on every jump.
    thread_local! {
        static VM_JUMP_TICKS: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
    }
    let cancel_vm = req.cancel.clone();
    let budget_cache_vm = cache.clone();
    let vm_should_stop = move || {
        if cancel_vm.is_cancelled() || budget_cache_vm.code_bytes() >= code_budget {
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
    // repeated ticks restore evicted active signers into `GLOBAL_SIGNER_CACHE`'s protected tier
    // in O(1) without re-encoding or rehashing unchanged transactions.
    const MAX_PREWARM_SIGNER_RECORDS: usize = 4_096;
    let mut verified_signers: SeededHashMap<
        H256,
        Option<ethrex_common::types::VerifiedSignerRecord>,
    > = Default::default();
    // Parent-state nonces are immutable for the entire slot; memoize to avoid probing
    // `CachingDatabase` for thousands of senders on every delta tick.
    let mut sender_nonces: SeededHashMap<Address, u64> = Default::default();
    // Log-only tally of the slot's distinct warmed txs and their total gas,
    // keyed by tx hash to dedup across the re-warming delta passes. Not
    // load-bearing for warming control.
    let mut warmed_union: SeededHashMap<H256, u64> = SeededHashMap::default();
    // Slot-wide monotonic first-attempt admission sets capping total distinct keys admitted
    // during this slot (never cleared on commit transitions so mempool churn after commits
    // cannot reopen first-attempt capacity).
    let mut admitted_accounts: SeededHashSet<Address> = Default::default();
    let mut admitted_slots: SeededHashSet<(Address, H256)> = Default::default();
    let mut trie_coverage = IdleTrieCoverage::default();
    // Track generation changes separately from `walked_commit_gen` (which stays `None` if every
    // chunk failed), while enforcing a hard slot-wide retry cap that generation changes never
    // reset.
    let mut last_seen_commit_gen: u64 = blockchain.storage.trie_commit_generation();
    let mut gen_retry_attempts: u32 = 0;
    let mut total_retry_attempts: u32 = 0;
    let mut next_retry_at: Option<Instant> = None;
    let cancel_flag = req.cancel.cancel_flag();
    let mut merkle_paths: u64 = 0;
    let mut passes: u32 = 0;
    let mut any_err = false;
    // `None` forces the first snapshot regardless of the counter's value.
    let mut last_seq: Option<u64> = None;

    loop {
        if should_stop() {
            break;
        }
        // When the commit generation advances past `walked_commit_gen`, move invalidated walked
        // keys into the bounded retry sets and restore bounded weak handles for previously covered
        // captures back into `partial_handles` so a successful replay re-publishes fresh coverage
        // while `admitted_*` and `total_retry_attempts` stay strictly monotonic for the slot.
        let cur_commit_gen = blockchain.storage.trie_commit_generation();
        trie_coverage.invalidate_if_stale(cur_commit_gen);
        if cur_commit_gen != last_seen_commit_gen {
            last_seen_commit_gen = cur_commit_gen;
            gen_retry_attempts = 0;
            next_retry_at = None;
        }
        // Retry previously failed or commit-invalidated trie-warm keys with finer chunk
        // granularity, exponential backoff, and per-generation + hard slot-wide caps so
        // persistent read errors never replay healthy prefixes or repeatedly consume I/O budget.
        let can_retry = gen_retry_attempts < MAX_PREWARM_TRIE_RETRIES_PER_GEN
            && total_retry_attempts < MAX_PREWARM_TRIE_RETRIES_PER_SLOT;
        if (!trie_coverage.retry_slots.is_empty() || !trie_coverage.retry_accounts.is_empty())
            && blockchain.storage.has_read_cache()
            && cur_commit_gen.is_multiple_of(2)
            && can_retry
            && next_retry_at.is_none_or(|at| Instant::now() >= at)
        {
            let mut new_slots: Vec<(Address, H256)> =
                std::mem::take(&mut trie_coverage.retry_slots)
                    .into_iter()
                    .filter(|s| !trie_coverage.walked_slots.contains(s))
                    .collect();
            if new_slots.len() > 1 {
                new_slots.sort_unstable_by_key(|(addr, _)| *addr);
            }
            let new_accounts: Vec<Address> = std::mem::take(&mut trie_coverage.retry_accounts)
                .into_iter()
                .filter(|a| !trie_coverage.walked_accounts.contains(a))
                .collect();
            let prev_walked_gen = trie_coverage.walked_commit_gen;
            let prev_walked_slots = trie_coverage.walked_slots.len();
            let prev_walked_accounts = trie_coverage.walked_accounts.len();
            if !new_slots.is_empty() || !new_accounts.is_empty() {
                let (nodes, prefetch_ok, attempted_io) = warm_dirty_trie_nodes_chunked(
                    &blockchain.storage,
                    &new_slots,
                    &new_accounts,
                    PREWARM_TRIE_RETRY_CHUNK_SLOTS,
                    PREWARM_TRIE_RETRY_CHUNK_ACCOUNTS,
                    Some(cur_commit_gen),
                    &mut trie_coverage,
                    &cancel_flag,
                    deadline_instant,
                    &should_stop,
                );
                merkle_paths += nodes;
                // Charge retry budgets ONLY when at least one chunk actually issued backend I/O;
                // deferring before the first chunk due to an overlapping commit start must not
                // consume the slot-wide retry budget.
                if attempted_io {
                    gen_retry_attempts = gen_retry_attempts.saturating_add(1);
                    total_retry_attempts = total_retry_attempts.saturating_add(1);
                }
                let gen_after_sweep = blockchain.storage.trie_commit_generation();
                trie_coverage.invalidate_if_stale(gen_after_sweep);
                if (!prefetch_ok || trie_coverage.walked_commit_gen != Some(gen_after_sweep))
                    && !should_stop()
                {
                    // Retain uncovered keys in `retry_slots` / `retry_accounts` using only
                    // coverage still valid at `gen_after_sweep`, even after retry attempts are
                    // exhausted, so earlier chunks invalidated by a late commit transition are
                    // never dropped.
                    trie_coverage.requeue_uncovered(new_slots, new_accounts);
                    if attempted_io
                        && gen_retry_attempts < MAX_PREWARM_TRIE_RETRIES_PER_GEN
                        && total_retry_attempts < MAX_PREWARM_TRIE_RETRIES_PER_SLOT
                    {
                        let backoff = PREWARM_TRIE_RETRY_BASE_COOLDOWN
                            .saturating_mul(1u32 << gen_retry_attempts.min(3));
                        next_retry_at = Instant::now().checked_add(backoff);
                    } else {
                        next_retry_at = None;
                    }
                } else {
                    next_retry_at = None;
                }
            } else {
                next_retry_at = None;
            }
            let retry_coverage_grew = trie_coverage.walked_commit_gen != prev_walked_gen
                || trie_coverage.walked_slots.len() > prev_walked_slots
                || trie_coverage.walked_accounts.len() > prev_walked_accounts;
            if !should_stop()
                && retry_coverage_grew
                && !trie_coverage.partial_handles.is_empty()
                && let Some(commit_gen) = trie_coverage.walked_commit_gen
                && commit_gen == blockchain.storage.trie_commit_generation()
            {
                trie_coverage.mark_partial_at(commit_gen, &should_stop);
            }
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
            // Keep the top `MAX_PREWARM_SIGNER_RECORDS` highest-priority transactions promoted and
            // restored in `GLOBAL_SIGNER_CACHE`'s protected tier using verified slot-local records
            // so gossip churn cannot evict active signers before `engine_newPayload`, verification
            // work stays strictly bounded per tick, and unchanged transactions are never re-encoded
            // or rehashed.
            let mut pruned_signers_this_tick = false;
            for (idx, (mtx, _)) in selected.iter().take(MAX_PREWARM_SIGNER_RECORDS).enumerate() {
                if idx & 63 == 0 && should_stop() {
                    break;
                }
                let tx = mtx.transaction();
                // Explicit-sender transactions (`FrameTransaction` / `PrivilegedL2Transaction`)
                // never use ECDSA `GLOBAL_SIGNER_CACHE`; skip them completely so large frame
                // payloads never churn the signer-record map or trigger re-hashing.
                if matches!(
                    tx,
                    Transaction::FrameTransaction(_) | Transaction::PrivilegedL2Transaction(_)
                ) {
                    continue;
                }
                let key = mtx.tx_hash();
                if let Some(cached) = verified_signers.get(&key) {
                    if let Some(rec) = cached {
                        rec.refresh_in_global_cache();
                    }
                } else {
                    if !pruned_signers_this_tick
                        && verified_signers.len() >= MAX_PREWARM_SIGNER_RECORDS
                    {
                        pruned_signers_this_tick = true;
                        let mut active_keys: SeededHashSet<H256> = SeededHashSet::default();
                        for (p_idx, (p_mtx, _)) in
                            selected.iter().take(MAX_PREWARM_SIGNER_RECORDS).enumerate()
                        {
                            if p_idx & 63 == 0 && should_stop() {
                                break;
                            }
                            if !matches!(
                                p_mtx.transaction(),
                                Transaction::FrameTransaction(_)
                                    | Transaction::PrivilegedL2Transaction(_)
                            ) {
                                active_keys.insert(p_mtx.tx_hash());
                            }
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
            }
            if should_stop() {
                break;
            }
            let warm_set = filter_delta_warm_set(selected, &warmed_senders);
            if !warm_set.is_empty() {
                for (mtx, _) in &warm_set {
                    let tx = mtx.transaction();
                    warmed_union.insert(mtx.tx_hash(), tx.gas_limit());
                }
                // `warm_mempool_txs_capturing_with_writes` reuses precomputed admission hashes
                // from `MempoolTransaction::tx_hash()`, caps concurrency to `max_workers` on the
                // existing global Rayon pool, and streams each finished unit's dirty
                // accounts/storage slots into `dirty_writes` without locking `CachingDatabase`.
                let warm_trie = blockchain.storage.has_read_cache();
                // Enforce the monotonic slot-wide first-attempt admission budget (`admitted_*`),
                // independent of generation-local `walked_*` coverage, so commit transitions can
                // never reopen admission capacity and every failed key always fits in `retry_*`.
                let remaining_slots = if warm_trie {
                    MAX_PREWARM_TRIE_SLOTS.saturating_sub(admitted_slots.len())
                } else {
                    0
                };
                let remaining_accounts = if warm_trie {
                    MAX_PREWARM_TRIE_ACCOUNTS.saturating_sub(admitted_accounts.len())
                } else {
                    0
                };
                let dirty_sink = warm_trie.then(|| {
                    PassDirtyTrieSink::new(
                        &admitted_slots,
                        &admitted_accounts,
                        remaining_slots,
                        remaining_accounts,
                    )
                });
                let writes_sink: Option<&dyn ethrex_vm::backends::levm::WarmWritesSink> =
                    dirty_sink
                        .as_ref()
                        .map(|s| s as &dyn ethrex_vm::backends::levm::WarmWritesSink);
                let result = LEVM::warm_mempool_txs_capturing_with_writes(
                    &warm_set,
                    &header,
                    cache_dyn.clone(),
                    VMType::L1,
                    &NativeCrypto,
                    &should_stop,
                    &vm_should_stop,
                    Some(&prewarmed_txs),
                    Some(max_workers),
                    writes_sink,
                );
                any_err |= result.is_err();
                if !should_stop() {
                    record_warmed_senders(&warm_set, &mut warmed_senders);
                }
                passes += 1;
                if !should_stop()
                    && let Some(dirty_sink) = dirty_sink
                    && let Some(mut buf) = dirty_sink.take_keys()
                {
                    let raw_slots: Vec<(Address, H256)> = buf.slots.drain().collect();
                    let raw_accounts: Vec<Address> = buf.accounts.drain().collect();
                    let mut captured_handles = std::mem::take(&mut buf.captured_handles);
                    let (mut new_slots, new_accounts, _cap_hit) = filter_unadmitted_dirty_trie_keys(
                        raw_slots,
                        raw_accounts,
                        &admitted_slots,
                        &admitted_accounts,
                    );
                    if new_slots.len() > 1 {
                        new_slots.sort_unstable_by_key(|(addr, _)| *addr);
                    }
                    admitted_slots.extend(new_slots.iter().copied());
                    admitted_accounts.extend(new_accounts.iter().copied());
                    let prev_walked_slots = trie_coverage.walked_slots.len();
                    let prev_walked_accounts = trie_coverage.walked_accounts.len();
                    let prev_walked_gen = trie_coverage.walked_commit_gen;
                    if !new_slots.is_empty() || !new_accounts.is_empty() {
                        let (nodes, ok) = warm_dirty_trie_nodes(
                            &blockchain.storage,
                            &new_slots,
                            &new_accounts,
                            &mut trie_coverage,
                            &cancel_flag,
                            deadline_instant,
                            &should_stop,
                        );
                        merkle_paths += nodes;
                        let gen_after_sweep = blockchain.storage.trie_commit_generation();
                        trie_coverage.invalidate_if_stale(gen_after_sweep);
                        let prefetch_ok =
                            ok && trie_coverage.walked_commit_gen == Some(gen_after_sweep);
                        if !prefetch_ok && !should_stop() {
                            trie_coverage.requeue_uncovered(new_slots, new_accounts);
                            if (!trie_coverage.retry_slots.is_empty()
                                || !trie_coverage.retry_accounts.is_empty())
                                && gen_retry_attempts < MAX_PREWARM_TRIE_RETRIES_PER_GEN
                                && total_retry_attempts < MAX_PREWARM_TRIE_RETRIES_PER_SLOT
                                && next_retry_at.is_none()
                            {
                                let backoff = PREWARM_TRIE_RETRY_BASE_COOLDOWN
                                    .saturating_mul(1u32 << gen_retry_attempts.min(3));
                                next_retry_at = Instant::now().checked_add(backoff);
                            }
                        }
                    }
                    // Mark per-key and full idle coverage lock-free at the verified quiescent
                    // commit generation for both newly captured handles and any previously
                    // partially covered handles whenever generation-local coverage grew, while
                    // retaining bounded weak references to covered handles so a subsequent commit
                    // replay can re-publish fresh coverage without pinning evicted summaries.
                    let coverage_grew = trie_coverage.walked_commit_gen != prev_walked_gen
                        || trie_coverage.walked_slots.len() > prev_walked_slots
                        || trie_coverage.walked_accounts.len() > prev_walked_accounts;
                    if !should_stop() {
                        let live_commit_gen = trie_coverage
                            .walked_commit_gen
                            .filter(|&g| g == blockchain.storage.trie_commit_generation());
                        if let Some(commit_gen) = live_commit_gen
                            && coverage_grew
                            && !trie_coverage.partial_handles.is_empty()
                        {
                            trie_coverage.mark_partial_at(commit_gen, &should_stop);
                        }
                        if !captured_handles.is_empty() {
                            trie_coverage.mark_and_track_captured(
                                &mut captured_handles,
                                live_commit_gen,
                                &should_stop,
                            );
                        }
                    }
                }
            }
        }
        // Arrival-poll cadence: 250ms keeps inter-slot CPU and allocator overhead low on
        // power-constrained NUCs while still picking up new mempool arrivals promptly,
        // waking immediately on cancellation so `cache` is dropped promptly.
        req.cancel.sleep_or_cancel(Duration::from_millis(250));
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
const MAX_PREWARM_TRIE_RETRIES_PER_GEN: u32 = 3;
#[cfg(feature = "rayon")]
const MAX_PREWARM_TRIE_RETRIES_PER_SLOT: u32 = 6;
#[cfg(feature = "rayon")]
const PREWARM_TRIE_RETRY_BASE_COOLDOWN: Duration = Duration::from_secs(1);

/// Global state-trie and per-contract storage-trie depth bounds during inter-slot prewarming:
/// idle-slot warming covers full `0..=8` storage depths (shallow contract roots + deep large-token
/// branches) while skipping the globally hot top 3 levels of the global state trie (`3..=8`).
#[cfg(feature = "rayon")]
const PREWARM_ACCOUNT_TRIE_MIN_DEPTH: usize = 3;
#[cfg(feature = "rayon")]
const PREWARM_TRIE_MAX_DEPTH: usize = 8;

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
    admitted_slots: &'a SeededHashSet<(Address, H256)>,
    admitted_accounts: &'a SeededHashSet<Address>,
    slot_cap: usize,
    account_cap: usize,
    remaining_slots: std::sync::atomic::AtomicUsize,
    remaining_accounts: std::sync::atomic::AtomicUsize,
}

#[cfg(feature = "rayon")]
impl<'a> PassDirtyTrieSink<'a> {
    fn new(
        admitted_slots: &'a SeededHashSet<(Address, H256)>,
        admitted_accounts: &'a SeededHashSet<Address>,
        slot_cap: usize,
        account_cap: usize,
    ) -> Self {
        Self {
            buf: Mutex::new(PassDirtyTrieKeys::default()),
            admitted_slots,
            admitted_accounts,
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
                        if !self.admitted_slots.contains(&slot) {
                            buf.slots.insert(slot);
                        }
                    }
                    for account in accounts {
                        if buf.accounts.len() >= self.account_cap {
                            break;
                        }
                        if !self.admitted_accounts.contains(&account) {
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

/// Deduplicates and caps newly discovered dirty `(address, slot)` pairs and accounts against the
/// slot's monotonic admission sets before prefix expansion. Returns `(new_slots, new_accounts,
/// truncated)`, where `truncated` is `true` iff any unadmitted key had to be dropped due to the
/// slot-wide cap.
#[cfg(feature = "rayon")]
fn filter_unadmitted_dirty_trie_keys(
    raw_slots: Vec<(Address, H256)>,
    raw_accounts: Vec<Address>,
    admitted_slots: &SeededHashSet<(Address, H256)>,
    admitted_accounts: &SeededHashSet<Address>,
) -> (Vec<(Address, H256)>, Vec<Address>, bool) {
    let slot_budget = MAX_PREWARM_TRIE_SLOTS.saturating_sub(admitted_slots.len());
    let mut seen_slots: SeededHashSet<(Address, H256)> = SeededHashSet::default();
    let mut new_slots = Vec::new();
    let mut truncated = false;
    for slot in raw_slots {
        if admitted_slots.contains(&slot) || seen_slots.contains(&slot) {
            continue;
        }
        if new_slots.len() >= slot_budget {
            truncated = true;
            break;
        }
        seen_slots.insert(slot);
        new_slots.push(slot);
    }
    let account_budget = MAX_PREWARM_TRIE_ACCOUNTS.saturating_sub(admitted_accounts.len());
    let mut seen_accounts: SeededHashSet<Address> = SeededHashSet::default();
    let mut new_accounts = Vec::new();
    for account in raw_accounts {
        if admitted_accounts.contains(&account) || seen_accounts.contains(&account) {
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

/// Prefetches the backend trie-node CFs (`STORAGE_TRIE_NODES` depths `0..=8`, `ACCOUNT_TRIE_NODES`
/// depths `3..=8`) for dynamically discovered dirty mempool writes in bounded, cancellable and
/// deadline-bounded chunks via `Store::prefetch_trie_nodes_with_depth_ranges_checked`. Records
/// keys into `walked_slots` / `walked_accounts` and stamps `walked_commit_gen` only after each
/// chunk completes cleanly across an unchanged quiescent trie commit generation
/// (`gen_before.is_multiple_of(2) && gen_before == gen_after`), so failed, panicked, expired,
/// cancelled, or commit-overlapping chunks remain eligible for retry or in-block fallback.
#[cfg(feature = "rayon")]
const MAX_TRACKED_DIRTY_HANDLES: usize = 4_096;
/// Hard ceiling on total inverted-waitlist handle references across all uncovered keys so
/// repeated churn of large-slot captures compacts dead waitlists well before memory grows.
#[cfg(feature = "rayon")]
const MAX_WAITLIST_ENTRIES: usize = 65_536;

#[cfg(feature = "rayon")]
#[derive(Default)]
struct IdleTrieCoverage {
    /// Generation-local walked coverage stamped at `walked_commit_gen`; moved into `retry_*`
    /// whenever `walked_commit_gen` becomes stale so a trie commit never leaves already-warmed
    /// keys permanently cold while `admitted_*` stays strictly monotonic.
    walked_accounts: SeededHashSet<Address>,
    walked_slots: SeededHashSet<(Address, H256)>,
    walked_commit_gen: Option<u64>,
    /// Keys newly inserted into `walked_*` since the last `mark_partial_at` update so incremental
    /// coverage growth only touches the partial handles actually waiting on those keys.
    pending_delta_slots: Vec<(Address, H256)>,
    pending_delta_accounts: Vec<Address>,
    /// Bounded, deduplicated pending-retry sets (always subsets of `admitted_*`) for dirty keys
    /// whose sweep failed, overlapped a commit, or was invalidated by a subsequent commit.
    retry_slots: SeededHashSet<(Address, H256)>,
    retry_accounts: SeededHashSet<Address>,
    next_handle_id: u64,
    /// Bounded, deduplicated `Weak` handles not yet fully covered at `walked_commit_gen`.
    partial_handles:
        SeededHashMap<u64, std::sync::Weak<ethrex_vm::backends::levm::PrewarmDirtyKeys>>,
    partial_ptrs: SeededHashSet<usize>,
    /// Inverted waitlists mapping still-uncovered keys to `(handle_id, key_index)` pairs so
    /// incremental delta updates flip only the newly warmed bits in O(|delta|) time without
    /// rescanning each affected capture's full key slices.
    waiting_by_slot: SeededHashMap<(Address, H256), Vec<(u64, u32)>>,
    waiting_by_account: SeededHashMap<Address, Vec<(u64, u32)>>,
    /// Total ID entries currently stored across `waiting_by_slot` and `waiting_by_account`.
    waitlist_entries: usize,
    /// Number of handles removed via eviction/supersession since the last waitlist compaction,
    /// bounding stale ID retention in `waiting_by_*` under slot-wide capture churn.
    waitlist_stale_removes: usize,
    /// True after commit invalidation or an interrupted delta pass until the inverted waitlists
    /// are rebuilt once for the current generation.
    index_dirty: bool,
    /// Bounded, deduplicated `Weak` handles fully covered at `walked_commit_gen`; restored into
    /// `partial_handles` on commit invalidation so a successful bounded replay re-publishes fresh
    /// coverage on still-live captures without pinning evicted summaries.
    covered_handles: Vec<std::sync::Weak<ethrex_vm::backends::levm::PrewarmDirtyKeys>>,
}

#[cfg(feature = "rayon")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WaitlistIndexOutcome {
    Indexed,
    OverCap,
    Stopped,
}

#[cfg(feature = "rayon")]
impl IdleTrieCoverage {
    fn push_weak_handles(
        dst: &mut Vec<std::sync::Weak<ethrex_vm::backends::levm::PrewarmDirtyKeys>>,
        src: impl IntoIterator<Item = std::sync::Weak<ethrex_vm::backends::levm::PrewarmDirtyKeys>>,
    ) {
        dst.retain(|w| w.strong_count() > 0);
        let mut seen_ptrs: SeededHashSet<usize> = dst.iter().map(|w| w.as_ptr() as usize).collect();
        for handle in src {
            if dst.len() >= MAX_TRACKED_DIRTY_HANDLES {
                break;
            }
            if handle.strong_count() > 0 && seen_ptrs.insert(handle.as_ptr() as usize) {
                dst.push(handle);
            }
        }
    }

    /// Inserts `handle` into `partial_handles` (and indexes its uncovered keys into the
    /// inverted waitlists when `index_now && !self.index_dirty`). Returns `false` if
    /// `should_stop()` interrupted indexing so callers can abort the rest of the pass
    /// immediately. Amortizes dead-handle pruning to at most once per pass via
    /// `pruned_this_pass`.
    fn insert_partial_handle(
        &mut self,
        handle: std::sync::Weak<ethrex_vm::backends::levm::PrewarmDirtyKeys>,
        index_now: bool,
        pruned_this_pass: &mut bool,
        should_stop: &(dyn Fn() -> bool + Sync),
    ) -> bool {
        if should_stop() {
            return false;
        }
        let Some(dirty) = handle.upgrade() else {
            return true;
        };
        let ptr = handle.as_ptr() as usize;
        if self.partial_ptrs.contains(&ptr) {
            return true;
        }
        if self.partial_handles.len() >= MAX_TRACKED_DIRTY_HANDLES
            || self.waitlist_entries >= MAX_WAITLIST_ENTRIES
        {
            if !*pruned_this_pass {
                *pruned_this_pass = true;
                self.prune_dead_partial_handles();
            }
            if self.partial_handles.len() >= MAX_TRACKED_DIRTY_HANDLES
                || self.waitlist_entries >= MAX_WAITLIST_ENTRIES
            {
                return true;
            }
        }
        let id = self.next_handle_id;
        self.next_handle_id = self.next_handle_id.wrapping_add(1);
        self.partial_ptrs.insert(ptr);
        self.partial_handles.insert(id, handle);
        if index_now && !self.index_dirty {
            match self.try_index_partial_handle(id, &dirty, should_stop) {
                WaitlistIndexOutcome::Indexed => {}
                WaitlistIndexOutcome::Stopped => {
                    let _ = self.remove_partial_handle(id, false);
                    return false;
                }
                WaitlistIndexOutcome::OverCap => {
                    if !*pruned_this_pass {
                        *pruned_this_pass = true;
                        self.prune_dead_partial_handles();
                        match self.try_index_partial_handle(id, &dirty, should_stop) {
                            WaitlistIndexOutcome::Indexed => return true,
                            WaitlistIndexOutcome::Stopped => {
                                let _ = self.remove_partial_handle(id, false);
                                return false;
                            }
                            WaitlistIndexOutcome::OverCap => {}
                        }
                    }
                    let _ = self.remove_partial_handle(id, false);
                }
            }
        }
        true
    }

    /// Indexes `id` into `waiting_by_account` / `waiting_by_slot` for every uncovered key
    /// (including keys not yet admitted in this tick, so a later pass that admits and warms
    /// them still updates this capture) iff adding them keeps
    /// `self.waitlist_entries <= MAX_WAITLIST_ENTRIES`.
    fn try_index_partial_handle(
        &mut self,
        id: u64,
        dirty: &ethrex_vm::backends::levm::PrewarmDirtyKeys,
        should_stop: &(dyn Fn() -> bool + Sync),
    ) -> WaitlistIndexOutcome {
        let remaining = MAX_WAITLIST_ENTRIES.saturating_sub(self.waitlist_entries);
        let mut needed = 0usize;
        for (idx, &acct) in dirty.accounts().iter().enumerate() {
            if idx & 63 == 0 && should_stop() {
                return WaitlistIndexOutcome::Stopped;
            }
            if !self.walked_accounts.contains(&acct) {
                needed += 1;
                if needed > remaining {
                    return WaitlistIndexOutcome::OverCap;
                }
            }
        }
        for (idx, &slot) in dirty.slots().iter().enumerate() {
            if idx & 63 == 0 && should_stop() {
                return WaitlistIndexOutcome::Stopped;
            }
            if !self.walked_slots.contains(&slot) {
                needed += 1;
                if needed > remaining {
                    return WaitlistIndexOutcome::OverCap;
                }
            }
        }
        for (idx, &acct) in dirty.accounts().iter().enumerate() {
            if !self.walked_accounts.contains(&acct) {
                self.waiting_by_account
                    .entry(acct)
                    .or_default()
                    .push((id, idx as u32));
                self.waitlist_entries += 1;
            }
        }
        for (idx, &slot) in dirty.slots().iter().enumerate() {
            if !self.walked_slots.contains(&slot) {
                self.waiting_by_slot
                    .entry(slot)
                    .or_default()
                    .push((id, idx as u32));
                self.waitlist_entries += 1;
            }
        }
        WaitlistIndexOutcome::Indexed
    }

    fn prune_dead_partial_handles(&mut self) {
        let partial_ptrs = &mut self.partial_ptrs;
        let before = self.partial_handles.len();
        self.partial_handles.retain(|_, weak| {
            if weak.strong_count() > 0 {
                true
            } else {
                partial_ptrs.remove(&(weak.as_ptr() as usize));
                false
            }
        });
        if self.partial_handles.len() < before || self.waitlist_stale_removes > 0 {
            self.compact_waitlists();
        }
    }

    fn compact_waitlists(&mut self) {
        let partial_handles = &self.partial_handles;
        let mut total_entries = 0usize;
        self.waiting_by_slot.retain(|_, entries| {
            entries.retain(|(id, _)| partial_handles.contains_key(id));
            if entries.capacity() > entries.len().saturating_mul(4).max(16) {
                entries.shrink_to_fit();
            }
            total_entries += entries.len();
            !entries.is_empty()
        });
        self.waiting_by_account.retain(|_, entries| {
            entries.retain(|(id, _)| partial_handles.contains_key(id));
            if entries.capacity() > entries.len().saturating_mul(4).max(16) {
                entries.shrink_to_fit();
            }
            total_entries += entries.len();
            !entries.is_empty()
        });
        self.waitlist_entries = total_entries;
        self.waitlist_stale_removes = 0;
    }

    fn remove_partial_handle(
        &mut self,
        id: u64,
        may_leave_waitlist_refs: bool,
    ) -> Option<std::sync::Weak<ethrex_vm::backends::levm::PrewarmDirtyKeys>> {
        let removed = self.partial_handles.remove(&id)?;
        self.partial_ptrs.remove(&(removed.as_ptr() as usize));
        if may_leave_waitlist_refs {
            self.waitlist_stale_removes += 1;
        }
        Some(removed)
    }

    fn invalidate_into_retry(&mut self) {
        for slot in self.walked_slots.drain() {
            if self.retry_slots.len() >= MAX_PREWARM_TRIE_SLOTS {
                break;
            }
            self.retry_slots.insert(slot);
        }
        for acct in self.walked_accounts.drain() {
            if self.retry_accounts.len() >= MAX_PREWARM_TRIE_ACCOUNTS {
                break;
            }
            self.retry_accounts.insert(acct);
        }
        self.walked_commit_gen = None;
        self.pending_delta_slots.clear();
        self.pending_delta_accounts.clear();
        self.waiting_by_slot.clear();
        self.waiting_by_account.clear();
        self.waitlist_entries = 0;
        self.waitlist_stale_removes = 0;
        self.index_dirty = true;
        if !self.covered_handles.is_empty() {
            let restored = std::mem::take(&mut self.covered_handles);
            let mut pruned_this_pass = false;
            for handle in restored {
                let _ = self.insert_partial_handle(handle, false, &mut pruned_this_pass, &|| false);
            }
        }
    }

    fn invalidate_if_stale(&mut self, live_gen: u64) {
        if self.walked_commit_gen.is_some_and(|g| g != live_gen) {
            self.invalidate_into_retry();
        }
    }

    fn requeue_uncovered(&mut self, slots: Vec<(Address, H256)>, accounts: Vec<Address>) {
        for slot in slots {
            if self.retry_slots.len() >= MAX_PREWARM_TRIE_SLOTS {
                break;
            }
            if !self.walked_slots.contains(&slot) {
                self.retry_slots.insert(slot);
            }
        }
        for acct in accounts {
            if self.retry_accounts.len() >= MAX_PREWARM_TRIE_ACCOUNTS {
                break;
            }
            if !self.walked_accounts.contains(&acct) {
                self.retry_accounts.insert(acct);
            }
        }
    }

    fn mark_partial_at(&mut self, commit_gen: u64, should_stop: &(dyn Fn() -> bool + Sync)) {
        let delta_slots = std::mem::take(&mut self.pending_delta_slots);
        let delta_accounts = std::mem::take(&mut self.pending_delta_accounts);
        if self.index_dirty {
            self.waiting_by_slot.clear();
            self.waiting_by_account.clear();
            self.waitlist_entries = 0;
            self.waitlist_stale_removes = 0;
            let ids: Vec<u64> = self.partial_handles.keys().copied().collect();
            let mut newly_covered = Vec::new();
            let mut stopped = false;
            for id in ids {
                if should_stop() {
                    stopped = true;
                    break;
                }
                let Some(weak) = self.partial_handles.get(&id).cloned() else {
                    continue;
                };
                let Some(dirty) = weak.upgrade() else {
                    let _ = self.remove_partial_handle(id, false);
                    continue;
                };
                match dirty.mark_idle_coverage_at(
                    &self.walked_slots,
                    &self.walked_accounts,
                    commit_gen,
                    should_stop,
                ) {
                    ethrex_vm::backends::levm::IdleCoverageMarkOutcome::FullyCovered => {
                        if let Some(w) = self.remove_partial_handle(id, false) {
                            newly_covered.push(w);
                        }
                    }
                    ethrex_vm::backends::levm::IdleCoverageMarkOutcome::Superseded => {
                        let _ = self.remove_partial_handle(id, false);
                    }
                    ethrex_vm::backends::levm::IdleCoverageMarkOutcome::Partial => {
                        match self.try_index_partial_handle(id, &dirty, should_stop) {
                            WaitlistIndexOutcome::Indexed => {}
                            WaitlistIndexOutcome::OverCap => {
                                let _ = self.remove_partial_handle(id, false);
                            }
                            WaitlistIndexOutcome::Stopped => {
                                stopped = true;
                                break;
                            }
                        }
                    }
                    ethrex_vm::backends::levm::IdleCoverageMarkOutcome::Stopped => {
                        stopped = true;
                        break;
                    }
                }
            }
            if !newly_covered.is_empty() {
                Self::push_weak_handles(&mut self.covered_handles, newly_covered);
            }
            self.index_dirty = stopped;
            return;
        }
        if delta_slots.is_empty() && delta_accounts.is_empty() {
            return;
        }
        let mut affected: SeededHashMap<u64, (Vec<usize>, Vec<usize>)> = SeededHashMap::default();
        for slot in &delta_slots {
            if let Some(entries) = self.waiting_by_slot.remove(slot) {
                self.waitlist_entries = self.waitlist_entries.saturating_sub(entries.len());
                for (id, idx) in entries {
                    affected.entry(id).or_default().1.push(idx as usize);
                }
            }
        }
        for acct in &delta_accounts {
            if let Some(entries) = self.waiting_by_account.remove(acct) {
                self.waitlist_entries = self.waitlist_entries.saturating_sub(entries.len());
                for (id, idx) in entries {
                    affected.entry(id).or_default().0.push(idx as usize);
                }
            }
        }
        if affected.is_empty() {
            return;
        }
        let mut newly_covered = Vec::new();
        for (id, (acct_indices, slot_indices)) in affected {
            if should_stop() {
                self.index_dirty = true;
                break;
            }
            let Some(weak) = self.partial_handles.get(&id).cloned() else {
                continue;
            };
            let Some(dirty) = weak.upgrade() else {
                let _ = self.remove_partial_handle(id, true);
                continue;
            };
            match dirty.mark_idle_coverage_indices_at(&acct_indices, &slot_indices, commit_gen) {
                ethrex_vm::backends::levm::IdleCoverageMarkOutcome::FullyCovered => {
                    if let Some(w) = self.remove_partial_handle(id, false) {
                        newly_covered.push(w);
                    }
                }
                ethrex_vm::backends::levm::IdleCoverageMarkOutcome::Superseded => {
                    let _ = self.remove_partial_handle(id, true);
                }
                ethrex_vm::backends::levm::IdleCoverageMarkOutcome::Partial => {}
                ethrex_vm::backends::levm::IdleCoverageMarkOutcome::Stopped => {
                    self.index_dirty = true;
                    break;
                }
            }
        }
        if !newly_covered.is_empty() {
            Self::push_weak_handles(&mut self.covered_handles, newly_covered);
        }
        if !self.index_dirty && self.waitlist_stale_removes >= 512 {
            self.compact_waitlists();
        }
    }

    fn mark_and_track_captured(
        &mut self,
        captured_handles: &mut Vec<std::sync::Weak<ethrex_vm::backends::levm::PrewarmDirtyKeys>>,
        live_commit_gen: Option<u64>,
        should_stop: &(dyn Fn() -> bool + Sync),
    ) {
        if should_stop() {
            captured_handles.clear();
            return;
        }
        if let Some(commit_gen) = live_commit_gen {
            let mut newly_covered = Vec::new();
            ethrex_vm::backends::levm::PrewarmDirtyKeys::mark_weak_if_covered_collecting(
                captured_handles,
                Some(&mut newly_covered),
                &self.walked_slots,
                &self.walked_accounts,
                commit_gen,
                should_stop,
            );
            if !newly_covered.is_empty() {
                Self::push_weak_handles(&mut self.covered_handles, newly_covered);
            }
        }
        if should_stop() {
            captured_handles.clear();
            return;
        }
        if !captured_handles.is_empty() {
            let remaining = std::mem::take(captured_handles);
            let mut pruned_this_pass = false;
            for handle in remaining {
                if !self.insert_partial_handle(handle, true, &mut pruned_this_pass, should_stop) {
                    break;
                }
            }
        }
    }
}

#[cfg(feature = "rayon")]
#[allow(clippy::too_many_arguments)]
fn warm_dirty_trie_nodes(
    storage: &ethrex_storage::Store,
    slots: &[(Address, H256)],
    accounts: &[Address],
    coverage: &mut IdleTrieCoverage,
    cancel_flag: &Arc<AtomicBool>,
    deadline: Option<Instant>,
    should_stop: &(dyn Fn() -> bool + Sync),
) -> (u64, bool) {
    let (nodes, ok, _) = warm_dirty_trie_nodes_chunked(
        storage,
        slots,
        accounts,
        PREWARM_TRIE_CHUNK_SLOTS,
        PREWARM_TRIE_CHUNK_ACCOUNTS,
        None,
        coverage,
        cancel_flag,
        deadline,
        should_stop,
    );
    (nodes, ok)
}

#[cfg(feature = "rayon")]
#[allow(clippy::too_many_arguments)]
fn warm_dirty_trie_nodes_chunked(
    storage: &ethrex_storage::Store,
    slots: &[(Address, H256)],
    accounts: &[Address],
    slot_chunk_size: usize,
    acct_chunk_size: usize,
    expected_gen: Option<u64>,
    coverage: &mut IdleTrieCoverage,
    cancel_flag: &Arc<AtomicBool>,
    deadline: Option<Instant>,
    should_stop: &(dyn Fn() -> bool + Sync),
) -> (u64, bool, bool) {
    if should_stop() || deadline.is_some_and(|d| Instant::now() >= d) {
        return (0, false, false);
    }
    if slots.is_empty() && accounts.is_empty() {
        return (0, true, false);
    }
    // Pin the entire sweep to one quiescent (even) commit generation and stop immediately on any
    // generation transition (odd or even), moving any invalidated walked coverage into the
    // bounded retry sets so no previously warmed keys are silently lost. When `expected_gen` is
    // provided (retry path), abort before issuing I/O if the generation already advanced so the
    // caller never charges a retry for generation `G` against I/O executed at `G+2`.
    let sweep_gen = storage.trie_commit_generation();
    coverage.invalidate_if_stale(sweep_gen);
    if !sweep_gen.is_multiple_of(2) || expected_gen.is_some_and(|g| g != sweep_gen) {
        return (0, false, false);
    }
    let mut warmed_nodes: u64 = 0;
    let mut all_ok = true;
    let mut gen_transitioned = false;
    let mut attempted_io = false;
    for s_chunk in slots.chunks(slot_chunk_size.max(1)) {
        if should_stop() || deadline.is_some_and(|d| Instant::now() >= d) {
            all_ok = false;
            break;
        }
        if storage.trie_commit_generation() != sweep_gen {
            coverage.invalidate_into_retry();
            all_ok = false;
            gen_transitioned = true;
            break;
        }
        attempted_io = true;
        match storage.prefetch_trie_nodes_with_depth_ranges_checked(
            s_chunk,
            &[],
            0..=PREWARM_TRIE_MAX_DEPTH,
            PREWARM_ACCOUNT_TRIE_MIN_DEPTH..=PREWARM_TRIE_MAX_DEPTH,
            Some(cancel_flag),
            deadline,
        ) {
            Ok(outcome) => {
                warmed_nodes = warmed_nodes.saturating_add(outcome.hits as u64);
                let gen_after = storage.trie_commit_generation();
                if gen_after != sweep_gen {
                    coverage.invalidate_into_retry();
                    all_ok = false;
                    gen_transitioned = true;
                    break;
                }
                if outcome.completed && !should_stop() {
                    coverage.walked_commit_gen = Some(sweep_gen);
                    for &slot in s_chunk {
                        if coverage.walked_slots.insert(slot) {
                            coverage.pending_delta_slots.push(slot);
                        }
                    }
                } else {
                    all_ok = false;
                    if should_stop() || deadline.is_some_and(|d| Instant::now() >= d) {
                        break;
                    }
                }
            }
            Err(_) => {
                all_ok = false;
                if storage.trie_commit_generation() != sweep_gen {
                    coverage.invalidate_into_retry();
                    gen_transitioned = true;
                    break;
                }
            }
        }
    }
    if !gen_transitioned {
        for a_chunk in accounts.chunks(acct_chunk_size.max(1)) {
            if should_stop() || deadline.is_some_and(|d| Instant::now() >= d) {
                all_ok = false;
                break;
            }
            if storage.trie_commit_generation() != sweep_gen {
                coverage.invalidate_into_retry();
                all_ok = false;
                break;
            }
            attempted_io = true;
            match storage.prefetch_trie_nodes_with_depth_ranges_checked(
                &[],
                a_chunk,
                0..=PREWARM_TRIE_MAX_DEPTH,
                PREWARM_ACCOUNT_TRIE_MIN_DEPTH..=PREWARM_TRIE_MAX_DEPTH,
                Some(cancel_flag),
                deadline,
            ) {
                Ok(outcome) => {
                    warmed_nodes = warmed_nodes.saturating_add(outcome.hits as u64);
                    let gen_after = storage.trie_commit_generation();
                    if gen_after != sweep_gen {
                        coverage.invalidate_into_retry();
                        all_ok = false;
                        break;
                    }
                    if outcome.completed && !should_stop() {
                        coverage.walked_commit_gen = Some(sweep_gen);
                        for &acct in a_chunk {
                            if coverage.walked_accounts.insert(acct) {
                                coverage.pending_delta_accounts.push(acct);
                            }
                        }
                    } else {
                        all_ok = false;
                        if should_stop() || deadline.is_some_and(|d| Instant::now() >= d) {
                            break;
                        }
                    }
                }
                Err(_) => {
                    all_ok = false;
                    if storage.trie_commit_generation() != sweep_gen {
                        coverage.invalidate_into_retry();
                        break;
                    }
                }
            }
        }
    }
    (warmed_nodes, all_ok && !should_stop(), attempted_io)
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
            max_fee_per_gas: max_fee,
            max_priority_fee_per_gas: tip,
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
        let stop_before = if ethrex_common::utils::effective_fast_cpus() <= 12 {
            PREWARM_STOP_BEFORE_SLOT_SECS_NUC
        } else {
            0
        };
        assert_eq!(
            next_slot_deadline_unix(1_700_000_000),
            1_700_000_000 + SLOT_DURATION_SECS - stop_before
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
        let mut admitted_slots = SeededHashSet::default();
        let mut admitted_accounts = SeededHashSet::default();
        let c = Address::from_low_u64_be(0x100);
        let s0 = H256::from_low_u64_be(1);
        let s1 = H256::from_low_u64_be(2);
        let s_retry = H256::from_low_u64_be(3);
        let c_retry = Address::from_low_u64_be(0x101);
        admitted_slots.insert((c, s_retry));
        admitted_accounts.insert(c_retry);

        // Pass 1 deduplicates duplicates within the same pass and skips already-admitted keys.
        let (slots1, accts1, trunc1) = filter_unadmitted_dirty_trie_keys(
            vec![(c, s0), (c, s0), (c, s_retry), (c, s1)],
            vec![c, c_retry, c],
            &admitted_slots,
            &admitted_accounts,
        );
        assert_eq!(slots1, vec![(c, s0), (c, s1)]);
        assert_eq!(accts1, vec![c]);
        assert!(!trunc1);
        // Record admitted keys monotonically for the slot.
        admitted_slots.extend(slots1);
        admitted_accounts.extend(accts1);

        // Pass 2 skips already-admitted keys, enforces slot-wide caps, and reports truncation.
        let overflow_slots: Vec<(Address, H256)> = (0..=(MAX_PREWARM_TRIE_SLOTS + 32))
            .map(|i| (c, H256::from_low_u64_be(i as u64 + 10)))
            .collect();
        let overflow_accounts: Vec<Address> = (0..=(MAX_PREWARM_TRIE_ACCOUNTS + 32))
            .map(|i| Address::from_low_u64_be(i as u64 + 200))
            .collect();
        let (slots2, accts2, trunc2) = filter_unadmitted_dirty_trie_keys(
            overflow_slots,
            overflow_accounts,
            &admitted_slots,
            &admitted_accounts,
        );
        assert_eq!(slots2.len(), MAX_PREWARM_TRIE_SLOTS - 3);
        assert_eq!(accts2.len(), MAX_PREWARM_TRIE_ACCOUNTS - 2);
        assert!(trunc2);
    }

    #[cfg(feature = "rayon")]
    #[test]
    fn warm_dirty_trie_nodes_warms_storage_and_honors_cancel() {
        use ethrex_storage::{EngineType, Store};
        let store = Store::new("", EngineType::InMemory).unwrap();
        let cancel = PrewarmCancel::new();
        let cancel_flag = cancel.cancel_flag();
        let mut coverage = IdleTrieCoverage::default();
        let c = Address::from_low_u64_be(0x200);
        let s = H256::from_low_u64_be(9);

        // Active pass executes cleanly (0 hits on empty in-memory store), reports completion,
        // and records keys as walked only after completion.
        let (warmed, ok) = warm_dirty_trie_nodes(
            &store,
            &[(c, s)],
            &[c],
            &mut coverage,
            &cancel_flag,
            None,
            &|| false,
        );
        assert_eq!(warmed, 0);
        assert!(ok);
        let gen0 = store.trie_commit_generation();
        assert_eq!(coverage.walked_commit_gen, Some(gen0));
        assert!(coverage.walked_slots.contains(&(c, s)));
        assert!(coverage.walked_accounts.contains(&c));

        // Track a live capture covered at `gen0`, then invalidate on a simulated commit
        // transition: invalidated walked keys move into `retry_*` and covered handles move back
        // into `partial_handles` so a replay at a new even generation re-publishes fresh coverage.
        let dirty = Arc::new(ethrex_vm::backends::levm::PrewarmDirtyKeys::from_raw_keys(
            vec![(c, s)],
            vec![c],
            ethrex_common::U256::one(),
        ));
        let mut captured = vec![Arc::downgrade(&dirty)];
        coverage.mark_and_track_captured(&mut captured, Some(gen0), &|| false);
        assert!(coverage.partial_handles.is_empty());
        assert_eq!(coverage.covered_handles.len(), 1);
        assert_eq!(
            ethrex_vm::backends::levm::PrewarmDirtyKeys::collect_unwarmed_trie_keys(
                std::slice::from_ref(&dirty),
                Address::zero(),
                gen0,
                &|| (16, 16),
                &|| false,
            )
            .0
            .len(),
            0
        );

        let gen_next = gen0 + 2;
        coverage.invalidate_if_stale(gen_next);
        assert!(coverage.walked_slots.is_empty());
        assert!(coverage.walked_accounts.is_empty());
        assert!(coverage.retry_slots.contains(&(c, s)));
        assert!(coverage.retry_accounts.contains(&c));
        assert!(coverage.covered_handles.is_empty());
        assert_eq!(coverage.partial_handles.len(), 1);

        // Replaying the invalidated retry keys at `gen_next` re-stamps fresh coverage on `dirty`.
        coverage.walked_slots.insert((c, s));
        coverage.walked_accounts.insert(c);
        coverage.walked_commit_gen = Some(gen_next);
        coverage.mark_partial_at(gen_next, &|| false);
        assert!(coverage.partial_handles.is_empty());
        assert_eq!(coverage.covered_handles.len(), 1);
        assert_eq!(
            ethrex_vm::backends::levm::PrewarmDirtyKeys::collect_unwarmed_trie_keys(
                std::slice::from_ref(&dirty),
                Address::zero(),
                gen_next,
                &|| (16, 16),
                &|| false,
            )
            .0
            .len(),
            0
        );

        // Pre-cancelled pass returns immediately with `ok == false` and does not mark new keys.
        let s2 = H256::from_low_u64_be(10);
        cancel.cancel();
        assert!(cancel.is_cancelled());
        let (cancelled, cancelled_ok) = warm_dirty_trie_nodes(
            &store,
            &[(c, s2)],
            &[],
            &mut coverage,
            &cancel_flag,
            None,
            &|| cancel.is_cancelled(),
        );
        assert_eq!(cancelled, 0);
        assert!(!cancelled_ok);
        assert!(!coverage.walked_slots.contains(&(c, s2)));

        // Already-expired deadline also returns immediately with `ok == false`.
        let active_cancel = PrewarmCancel::new();
        let active_flag = active_cancel.cancel_flag();
        let (expired_hits, expired_ok) = warm_dirty_trie_nodes(
            &store,
            &[(c, s2)],
            &[],
            &mut coverage,
            &active_flag,
            Some(Instant::now()),
            &|| false,
        );
        assert_eq!(expired_hits, 0);
        assert!(!expired_ok);
        assert!(!coverage.walked_slots.contains(&(c, s2)));
    }
}
