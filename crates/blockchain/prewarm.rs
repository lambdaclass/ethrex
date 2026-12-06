//! Mempool-driven state pre-warming.
//!
//! After each imported block, speculatively executes top-of-mempool
//! transactions against the new head state during the idle inter-slot gap,
//! refreshing as new transactions arrive until the next block lands or the
//! slot boundary passes. The warmth reaches the next block three ways: the
//! decoded per-slot `CachingDatabase` is handed to `execute_block_pipeline`
//! when the parent state and fork match (see `Blockchain::prewarmed`), the
//! reads populate the persistent caches underneath (RocksDB block cache,
//! code cache), and `warm_merkle_paths` walks the touched keys' trie paths
//! so the merkleizer finds interior nodes warm. Strictly read-only:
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
    cancelled: AtomicBool,
    wait_mu: Mutex<()>,
    cvar: Condvar,
}

impl PrewarmCancel {
    fn new() -> Self {
        Self {
            cancelled: AtomicBool::new(false),
            wait_mu: Mutex::new(()),
            cvar: Condvar::new(),
        }
    }

    #[cfg(feature = "rayon")]
    #[inline]
    fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Relaxed)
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
                        let outcome =
                            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                                run_pass(&blockchain, max_workers, req)
                            }));
                        if outcome.is_err() {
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
    // Concrete handle kept for `touched_keys_where` (not on the trait); the
    // erased clone feeds `warm_txs` and the executor handoff.
    let cache = Arc::new(CachingDatabase::new(
        inner,
        blockchain.options.precompile_cache_enabled,
    ));
    // Read through the flat state cache when it holds the parent state, filling it with
    // what the slot warms. The prewarmer never moves it: the next block's execution does.
    // Its hits are kept in the slot's own maps too, so the trie warm below walks them.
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
    // End the slot once its cache holds as much bytecode as the node's code cache is
    // configured to keep.
    let code_budget = blockchain.storage.code_cache_budget_bytes();
    let budget_cache = cache.clone();
    // Coarse stop check used between passes/ticks (checks deadline & code budget).
    let should_stop = move || {
        cancel.is_cancelled() || unix_now() >= deadline || budget_cache.code_bytes() >= code_budget
    };
    // Low-overhead stop check passed to LEVM's per-JUMP cancel hook: checks the cancel
    // flag and code-byte budget on every jump (two relaxed atomic loads, ~1ns) and samples
    // the slot deadline every 1024 jumps via a thread-local counter so long speculative
    // transactions still honor both limits promptly without invoking `SystemTime::now()`
    // on every jump opcode.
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
        (tick & 1023) == 0 && unix_now() >= deadline
    };

    // Per-sender ordered tx hashes already warmed this slot so delta ticks only execute
    // senders whose ready prefix actually changed (new tx arrival or replacement).
    let mut warmed_senders: SeededHashMap<Address, Vec<H256>> = Default::default();
    // Parent-state nonces are immutable for the entire slot; memoize to avoid probing
    // `CachingDatabase` for thousands of senders on every delta tick.
    let mut sender_nonces: SeededHashMap<Address, u64> = Default::default();
    let mut last_merkle_warm: Option<Instant> = None;
    // Log-only tally of the slot's distinct warmed txs and their total gas,
    // keyed by tx hash to dedup across the re-warming delta passes. Not
    // load-bearing for warming control.
    let mut warmed_union: SeededHashMap<H256, u64> = SeededHashMap::default();
    // Slot-level dedup for merkle-path warming (see `warm_merkle_paths`).
    // Presence = account path already walked; the value keeps the hashed
    // address and storage root so later delta passes can open storage tries
    // for new slots of already-walked accounts without re-hashing.
    // Seeded: pending transactions choose the keys.
    let mut walked_accounts: SeededHashMap<Address, (H256, H256)> = Default::default();
    let mut walked_slots: SeededHashSet<(Address, H256)> = Default::default();
    let mut merkle_paths: u64 = 0;
    let mut passes: u32 = 0;
    let mut any_err = false;
    // `None` forces the first snapshot regardless of the counter's value.
    let mut last_seq: Option<u64> = None;

    loop {
        if should_stop() {
            break;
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
            let warm_set = filter_delta_warm_set(selected, &warmed_senders);
            if !warm_set.is_empty() {
                for (mtx, _) in &warm_set {
                    warmed_union.insert(
                        mtx.transaction().hash(&NativeCrypto),
                        mtx.transaction().gas_limit(),
                    );
                }
                // `warm_txs_capturing` takes borrowed transactions directly from the `Arc` and
                // caps concurrency to `max_workers` on the existing global Rayon pool.
                let view: Vec<(&Transaction, Address)> = warm_set
                    .iter()
                    .map(|(mtx, s)| (mtx.transaction(), *s))
                    .collect();
                let result = LEVM::warm_txs_capturing(
                    &view,
                    &header,
                    cache_dyn.clone(),
                    VMType::L1,
                    &NativeCrypto,
                    &should_stop,
                    &vm_should_stop,
                    Some(&prewarmed_txs),
                    Some(max_workers),
                );
                any_err |= result.is_err();
                if !should_stop() {
                    record_warmed_senders(&warm_set, &mut warmed_senders);
                }
                passes += 1;
                // Throttle full-cache merkle-path scans to at most once per second after the
                // initial pass so delta ticks never hold `CachingDatabase` read locks repeatedly.
                let due_for_merkle =
                    last_merkle_warm.is_none_or(|t| t.elapsed() >= Duration::from_secs(1));
                if due_for_merkle && !should_stop() {
                    merkle_paths += warm_merkle_paths(
                        blockchain,
                        parent,
                        &cache,
                        &mut walked_accounts,
                        &mut walked_slots,
                        &should_stop,
                    );
                    last_merkle_warm = Some(Instant::now());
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
    } else if unix_now() >= deadline {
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

/// Walks the account- and storage-trie paths of every key the warming pass
/// has touched so far, via `get_proof` (which reads each interior node on the
/// path). Ordinary reads skip interior trie nodes once flat-key-value is
/// active, so without this the merkleizer finds them cold at block time; the
/// proof walks pull them into the RocksDB block cache during the idle window.
/// Proof outputs are discarded — the reads are the product. Returns the
/// number of newly walked paths.
#[cfg(feature = "rayon")]
fn warm_merkle_paths(
    blockchain: &Blockchain,
    parent: &BlockHeader,
    cache: &ethrex_vm::backends::CachingDatabase,
    walked_accounts: &mut SeededHashMap<Address, (H256, H256)>,
    walked_slots: &mut SeededHashSet<(Address, H256)>,
    should_stop: &(dyn Fn() -> bool + Sync),
) -> u64 {
    use ethrex_common::constants::EMPTY_TRIE_HASH;
    use ethrex_common::utils::keccak;
    use ethrex_storage::hash_key;
    use tracing::debug;

    // Once the pass is told to stop, the block's execution owns this cache and may have
    // added far more state to it than the slot warmed; collecting its keys would hold
    // execution's cache writes behind the read locks.
    if should_stop() {
        return 0;
    }
    // Collect only the delta: keys not walked in an earlier pass this slot.
    // The cache grows monotonically, so filtering here keeps the per-pass
    // allocation O(new) instead of re-cloning the whole accumulated set.
    let touched = cache
        .touched_keys_where(&|addr| !walked_accounts.contains_key(addr), &|slot_key| {
            !walked_slots.contains(slot_key)
        });
    let mut walked: u64 = 0;

    let state_trie = match blockchain.storage.open_state_trie(parent.state_root) {
        Ok(trie) => trie,
        Err(e) => {
            debug!("Merkle warm skipped: state trie unavailable: {e}");
            return 0;
        }
    };

    for (addr, storage_root) in touched.accounts {
        if should_stop() {
            return walked;
        }
        let hashed = keccak(addr.to_fixed_bytes());
        walked_accounts.insert(addr, (hashed, storage_root));
        let _ = state_trie.get_proof(hashed.as_bytes());
        walked += 1;
    }

    // Group new slots per account so each storage trie is opened once.
    // Defer inserting into `walked_slots` until we have the account's storage root
    // and actually attempt its proof (or observe an empty storage trie), so a slot
    // published before its account is cached in the per-block shards (e.g. while a
    // `DirectFlatView` serves the account from flat state) is not marked walked before
    // a later pass can warm it.
    let mut by_account: SeededHashMap<Address, Vec<H256>> = Default::default();
    for (addr, key) in touched.slots {
        if walked_accounts.contains_key(&addr) && !walked_slots.contains(&(addr, key)) {
            by_account.entry(addr).or_default().push(key);
        }
    }
    for (addr, keys) in by_account {
        if should_stop() {
            return walked;
        }
        // Entries persist across the slot's passes, so slots of accounts
        // walked in earlier deltas still resolve.
        let Some((hashed, storage_root)) = walked_accounts.get(&addr).copied() else {
            continue;
        };
        if storage_root == *EMPTY_TRIE_HASH {
            for key in keys {
                walked_slots.insert((addr, key));
            }
            continue;
        }
        let Ok(storage_trie) =
            blockchain
                .storage
                .open_storage_trie(hashed, parent.state_root, storage_root)
        else {
            continue;
        };
        for key in keys {
            if should_stop() {
                return walked;
            }
            if walked_slots.insert((addr, key)) {
                let _ = storage_trie.get_proof(&hash_key(&key));
                walked += 1;
            }
        }
    }
    walked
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
    #[tokio::test]
    async fn warm_merkle_paths_defers_walked_slots_until_account_root_is_known() {
        use crate::flat_state_cache::{FlatStateCache, FlatStateCacheBudget};
        use crate::vm::StoreVmDatabase;
        use ethrex_common::types::{Fork, Genesis};
        use ethrex_levm::db::Database as LevmDatabase;
        use ethrex_storage::{EngineType, Store};
        use ethrex_vm::DynVmDatabase;
        use ethrex_vm::backends::{CachingDatabase, FlatStateLayer};
        use std::path::Path;
        use std::str::FromStr;

        let genesis_path = Path::new(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../fixtures/genesis/execution-api.json"
        ));
        let genesis = Genesis::try_from(genesis_path).expect("genesis loads");
        let mut store = Store::new("", EngineType::InMemory).expect("store builds");
        store
            .add_initial_state(genesis)
            .await
            .expect("genesis state is added");
        let header = store
            .get_block_header(0)
            .expect("header reads")
            .expect("genesis header exists");
        let blockchain = Blockchain::default_with_store(store.clone());

        let contract =
            Address::from_str("0x8bebc8ba651aee624937e7d897853ac30c95a067").expect("address");
        let contract_state = store
            .get_account_state_by_root(header.state_root, contract)
            .expect("account reads")
            .expect("contract exists");
        let slot = H256::from_low_u64_be(2);

        let db = StoreVmDatabase::new(store, header.clone()).expect("state exists");
        let inner: Arc<dyn LevmDatabase> = Arc::new(Box::new(db) as DynVmDatabase);
        let cache = Arc::new(CachingDatabase::new(inner, false));
        let flat = Arc::new(FlatStateCache::new(
            FlatStateCacheBudget {
                slot_bytes: 4 << 20,
                account_bytes: 4 << 20,
            },
            false,
        ));
        let view = flat
            .attach(header.hash(), Fork::Paris, true, || true)
            .expect("empty cache attaches");
        view.fill_account(contract, contract_state);
        assert!(cache.attach_flat_state(view));

        // A direct-flat reader serves `contract` from flat state (never copying it into
        // `cache`'s account shards) and publishes the cold slot into `cache`'s storage shards.
        let direct = cache.direct_flat_view();
        let _ = direct.get_account_state(contract).unwrap();
        let _ = direct.get_storage_value(contract, slot).unwrap();

        let mut walked_accounts = SeededHashMap::default();
        let mut walked_slots = SeededHashSet::default();

        // Pass 1: account is not yet in per-block shards, so the slot cannot be proved yet
        // and MUST NOT be marked in `walked_slots`.
        let walked1 = warm_merkle_paths(
            &blockchain,
            &header,
            &cache,
            &mut walked_accounts,
            &mut walked_slots,
            &|| false,
        );
        assert_eq!(walked1, 0);
        assert!(!walked_slots.contains(&(contract, slot)));

        // Pass 2: a copying reader touches `contract`, populating its account shard entry;
        // now `warm_merkle_paths` walks BOTH the account and the previously deferred slot.
        let _ = cache.get_account_state(contract).unwrap();
        let walked2 = warm_merkle_paths(
            &blockchain,
            &header,
            &cache,
            &mut walked_accounts,
            &mut walked_slots,
            &|| false,
        );
        assert_eq!(walked2, 2);
        assert!(walked_accounts.contains_key(&contract));
        assert!(walked_slots.contains(&(contract, slot)));
    }
}
