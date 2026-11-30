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
use ethrex_common::H256;
#[cfg(feature = "rayon")]
use ethrex_common::seeded_hash::{SeededHashMap, SeededHashSet};
use ethrex_common::types::{BlockHeader, MempoolTransaction, Transaction};
use ethrex_common::{Address, U256};
#[cfg(feature = "rayon")]
use ethrex_crypto::NativeCrypto;
use rustc_hash::FxHashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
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
#[cfg_attr(not(feature = "rayon"), allow(dead_code))]
const GAS_BUDGET_MULTIPLIER: u64 = 6;

/// Keep warming this long past the slot boundary. The next block cannot arrive
/// before its slot starts (one slot after the parent), but it typically lands
/// ~2s into the slot, and 2-4s in on nodes far from most proposers; includable
/// txs keep arriving through that propagation window. Warming until 4s past the
/// boundary covers it without competing with execution: each refresh warms only
/// the senders whose txs changed, the merkle walk checks for a stop before every
/// proof, and the engine API cancels the pass as soon as the block's payload
/// arrives, so a pass still running then stops within one transaction or proof
/// per thread.
const PREWARM_EXTEND_PAST_SLOT_SECS: u64 = 4;

/// How often the refresh loop checks the mempool for new txs. The check is a
/// lock-free atomic load (`Mempool::tx_seq`), but each change it sees takes a
/// full mempool snapshot under the read lock, and on mainnet the mempool
/// changes between almost every two polls, so a shorter interval would take
/// that lock more often.
#[cfg(feature = "rayon")]
const MEMPOOL_POLL_INTERVAL: Duration = Duration::from_millis(100);

/// Warming deadline: the slot boundary plus [`PREWARM_EXTEND_PAST_SLOT_SECS`],
/// to catch txs that arrive during the block's propagation window.
fn next_slot_deadline_unix(parent_timestamp: u64) -> u64 {
    parent_timestamp
        .saturating_add(SLOT_DURATION_SECS)
        .saturating_add(PREWARM_EXTEND_PAST_SLOT_SECS)
}

/// Picks the warm set from a mempool snapshot: sender groups in nonce order,
/// groups ordered by their head tx's effective tip, accumulating until
/// `gas_budget` (sum of gas limits) is crossed — the crossing tx is included
/// and the group it belongs to is truncated there. Ordering fidelity does
/// not matter for warming, only membership; senders are never interleaved.
// This and the helpers below are only called from `run_pass`, which is
// compiled out when the rayon feature is disabled;
// keep them compiled for the unit tests instead of cfg-ing them out.
#[cfg_attr(not(feature = "rayon"), allow(dead_code))]
fn select_warm_set(
    txs_by_sender: FxHashMap<Address, Vec<MempoolTransaction>>,
    base_fee: Option<u64>,
    gas_budget: u64,
) -> Vec<(Transaction, Address)> {
    let mut groups: Vec<(U256, Address, Vec<MempoolTransaction>)> = txs_by_sender
        .into_iter()
        .filter_map(|(sender, txs)| {
            let tip = txs.first()?.transaction().effective_gas_tip(base_fee)?;
            Some((tip, sender, txs))
        })
        .collect();
    groups.sort_by(|a, b| b.0.cmp(&a.0));

    let mut out = Vec::new();
    let mut gas_acc: u64 = 0;
    'outer: for (_, sender, txs) in groups {
        for mtx in txs {
            gas_acc = gas_acc.saturating_add(mtx.transaction().gas_limit());
            out.push((mtx.transaction().clone(), sender));
            if gas_acc >= gas_budget {
                break 'outer;
            }
        }
    }
    out
}

/// The tx hashes warmed during a slot, by sender, in nonce order: each entry is
/// the group the sender's last completed warming ran. A later group that is a
/// prefix of it is skipped and leaves it in place (see [`select_delta`]).
#[cfg_attr(not(feature = "rayon"), allow(dead_code))]
type WarmedSenders = FxHashMap<Address, Vec<H256>>;

/// Picks the sender groups of a warm set that still need warming this slot.
/// `warm_set` is [`select_warm_set`]'s output with each tx's hash; its sender
/// groups are contiguous and nonce-ordered. A sender whose group is a prefix of
/// its hash list in `warmed_senders` (the same list, or one the gas budget cut
/// shorter) is skipped: the same txs in the same order from the same parent
/// state already ran, as the start of the recorded group, and would read nothing
/// new; the longer recorded list is kept. Every other sender (new, or whose group
/// gained or replaced a tx) keeps its whole group from its head nonce, never just
/// the new txs, because `warm_txs` runs each group from parent state and a
/// successor needs its predecessors' nonce, balance and state changes. Returns
/// the txs to warm and, for each sender among them, the hash list to record in
/// `warmed_senders` once their warming completes.
#[cfg_attr(not(feature = "rayon"), allow(dead_code))]
fn select_delta(
    warm_set: Vec<(Transaction, Address, H256)>,
    warmed_senders: &WarmedSenders,
) -> (Vec<(Transaction, Address)>, WarmedSenders) {
    let mut delta = Vec::new();
    let mut to_record = WarmedSenders::default();
    let mut txs = warm_set.into_iter().peekable();
    while let Some((tx, sender, hash)) = txs.next() {
        let mut group = vec![(tx, sender)];
        let mut hashes = vec![hash];
        while let Some((tx, _, hash)) = txs.next_if(|(_, next, _)| *next == sender) {
            group.push((tx, sender));
            hashes.push(hash);
        }
        let already_warmed = warmed_senders
            .get(&sender)
            .is_some_and(|warmed| warmed.starts_with(&hashes));
        if !already_warmed {
            delta.extend(group);
            to_record.insert(sender, hashes);
        }
    }
    (delta, to_record)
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

/// Account nonces read from parent state during a slot, by sender: `Some(nonce)`
/// when the read succeeded, `None` when it failed (that sender is then left
/// unfiltered). Parent state is fixed for the whole slot, so each sender is read
/// once per slot rather than once per refresh.
#[cfg_attr(not(feature = "rayon"), allow(dead_code))]
type SenderNonces = FxHashMap<Address, Option<u64>>;

/// Trims each sender's snapshot to its ready contiguous prefix (see
/// [`trim_to_ready`]) using the sender's nonce in `sender_nonces`. A sender
/// whose read failed, or that has no entry, is left unfiltered. Empty senders
/// are removed.
#[cfg_attr(not(feature = "rayon"), allow(dead_code))]
fn trim_senders_to_ready(
    mut txs_by_sender: FxHashMap<Address, Vec<MempoolTransaction>>,
    sender_nonces: &SenderNonces,
) -> FxHashMap<Address, Vec<MempoolTransaction>> {
    txs_by_sender.retain(|sender, txs| {
        if let Some(Some(nonce)) = sender_nonces.get(sender) {
            let taken = std::mem::take(txs);
            *txs = trim_to_ready(taken, *nonce);
        }
        !txs.is_empty()
    });
    txs_by_sender
}

/// Trims each sender's snapshot to its ready prefix (see
/// [`trim_senders_to_ready`]), first reading on `pool`, in parallel, the account
/// nonce of every sender not yet in `sender_nonces`. The reads go through the
/// warming cache, so they also warm the sender accounts. Returns `None` once
/// `should_stop` fires; senders whose read the stop skipped are not recorded.
#[cfg(feature = "rayon")]
fn filter_ready(
    txs_by_sender: FxHashMap<Address, Vec<MempoolTransaction>>,
    db: &dyn ethrex_vm::backends::LevmDatabase,
    sender_nonces: &mut SenderNonces,
    pool: &rayon::ThreadPool,
    should_stop: &(dyn Fn() -> bool + Sync),
) -> Option<FxHashMap<Address, Vec<MempoolTransaction>>> {
    use ethrex_vm::backends::LevmDatabase;
    use rayon::iter::{IntoParallelRefIterator, ParallelIterator};

    let unread: Vec<Address> = txs_by_sender
        .keys()
        .filter(|sender| !sender_nonces.contains_key(*sender))
        .copied()
        .collect();
    let read: Vec<(Address, Option<u64>)> = pool.install(|| {
        unread
            .par_iter()
            .filter_map(|&sender| {
                if should_stop() {
                    return None;
                }
                let nonce = LevmDatabase::get_account_state(db, sender)
                    .ok()
                    .map(|account| account.nonce);
                Some((sender, nonce))
            })
            .collect()
    });
    sender_nonces.extend(read);
    if should_stop() {
        return None;
    }
    Some(trim_senders_to_ready(txs_by_sender, sender_nonces))
}

/// Truncates each sender's snapshot group to at most `cap` txs, preserving
/// nonce order. A pass warms a sender's ready prefix from its head nonce, so
/// capping the per-snapshot group bounds the slot's per-sender depth with no
/// cross-pass accounting; senders left empty are removed.
#[cfg_attr(not(feature = "rayon"), allow(dead_code))]
fn cap_sender_depth(
    mut txs_by_sender: FxHashMap<Address, Vec<MempoolTransaction>>,
    cap: usize,
) -> FxHashMap<Address, Vec<MempoolTransaction>> {
    txs_by_sender.retain(|_, txs| {
        txs.truncate(cap);
        !txs.is_empty()
    });
    txs_by_sender
}

// Fields are only read by `run_pass`, which is compiled out when the rayon
// feature is disabled; avoid a dead-code warning in
// that configuration, where the fields are still written by `trigger`.
#[cfg_attr(not(feature = "rayon"), allow(dead_code))]
struct PrewarmRequest {
    parent_header: BlockHeader,
    cancel: Arc<AtomicBool>,
    deadline_unix: u64,
}

/// The most recently triggered pass: the parent whose child it warms, and its
/// cancel flag.
struct CurrentPass {
    parent_hash: H256,
    cancel: Arc<AtomicBool>,
}

/// The current pass, shared by a [`PrewarmHandle`] and its cancellers. `None`
/// until the first `trigger`.
type SharedCurrentPass = Arc<Mutex<Option<CurrentPass>>>;

pub struct PrewarmHandle {
    sender: mpsc::Sender<PrewarmRequest>,
    /// The most recently triggered pass, shared with every [`PrewarmCanceller`].
    /// `trigger` (block-executor thread) replaces it and the cancels (block
    /// executor or engine API threads) fire its flag, all under the lock, so a
    /// cancel acts on whichever pass is current at that moment. A cancel that
    /// lands just before a `trigger` fires the previous pass's flag and leaves
    /// the new pass running; the block executor cancels again before each
    /// import to close that window.
    current_cancel: SharedCurrentPass,
}

/// Cancels the prewarmer's current pass from outside the block executor: the
/// engine API calls [`Self::cancel_if_parent`] as soon as a payload arrives, so
/// warming stops competing for cores and disk while the payload is decoded,
/// validated and queued. Holds only the shared pass state, never the request
/// channel, so dropping the [`PrewarmHandle`] still closes the channel and ends
/// the worker while cancellers live on.
#[derive(Clone)]
pub struct PrewarmCanceller {
    current_cancel: SharedCurrentPass,
}

impl PrewarmCanceller {
    /// A canceller attached to no prewarmer, whose current pass warms the child
    /// of `parent_hash`, so code that holds a canceller can be tested without
    /// spawning the prewarmer.
    pub fn detached(parent_hash: H256) -> Self {
        Self {
            current_cancel: Arc::new(Mutex::new(Some(CurrentPass {
                parent_hash,
                cancel: Arc::default(),
            }))),
        }
    }

    /// Fires the current pass's cancel flag if that pass warms the child of
    /// `parent_hash`, the parent of a payload that just arrived: that payload's
    /// block is the one the pass warms for, and its execution comes next. A
    /// payload with any other parent (a re-sent head, an old block, a competing
    /// block at the head's height) leaves the pass running; if such a block is
    /// imported anyway, the block executor cancels before importing it.
    pub fn cancel_if_parent(&self, parent_hash: H256) {
        if let Ok(current) = self.current_cancel.lock()
            && let Some(pass) = current.as_ref()
            && pass.parent_hash == parent_hash
        {
            pass.cancel.store(true, Ordering::Release);
        }
    }

    /// Whether the current pass has been told to stop; `false` before the
    /// first pass.
    pub fn is_cancelled(&self) -> bool {
        self.current_cancel.lock().is_ok_and(|current| {
            current
                .as_ref()
                .is_some_and(|pass| pass.cancel.load(Ordering::Acquire))
        })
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
    /// Fires the cancel flag of the most recently triggered pass, whatever its
    /// parent. Called by the block executor before each import so in-flight
    /// warming stops competing with execution.
    pub fn cancel_current(&self) {
        if let Ok(current) = self.current_cancel.lock()
            && let Some(pass) = current.as_ref()
        {
            pass.cancel.store(true, Ordering::Release);
        }
    }

    /// A canceller for this prewarmer's passes, for callers outside the
    /// block executor (see [`PrewarmCanceller`]).
    pub fn canceller(&self) -> PrewarmCanceller {
        PrewarmCanceller {
            current_cancel: self.current_cancel.clone(),
        }
    }

    /// Queues a warming pass for the child of `parent_header` (the newly
    /// imported head), installing it, with a fresh cancel flag, as the current
    /// pass.
    pub fn trigger(&self, parent_header: BlockHeader) {
        let cancel = Arc::new(AtomicBool::new(false));
        if let Ok(mut current) = self.current_cancel.lock() {
            *current = Some(CurrentPass {
                parent_hash: parent_header.hash(),
                cancel: cancel.clone(),
            });
        }
        let deadline_unix = next_slot_deadline_unix(parent_header.timestamp);
        let _ = self.sender.send(PrewarmRequest {
            parent_header,
            cancel,
            deadline_unix,
        });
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
            // Half the available cores: plenty for warming while leaving
            // headroom for the rest of the node during the idle window.
            let threads = (std::thread::available_parallelism().map_or(2, |n| n.get()) / 2).max(1);
            let pool = rayon::ThreadPoolBuilder::new()
                .num_threads(threads)
                .thread_name(|i| format!("prewarm-{i}"))
                .build()
                .inspect_err(|e| warn!("Mempool prewarm disabled: pool creation failed: {e}"))
                .ok()?;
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
                                run_pass(&blockchain, &pool, req)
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
                current_cancel: Default::default(),
            })
        }
    }
}

#[cfg(feature = "rayon")]
fn run_pass(blockchain: &Blockchain, pool: &rayon::ThreadPool, req: PrewarmRequest) {
    use crate::mempool::PendingTxFilter;
    use crate::vm::StoreVmDatabase;
    use ethrex_common::types::{
        ELASTICITY_MULTIPLIER, calc_excess_blob_gas, calculate_base_fee_per_gas,
    };
    use ethrex_vm::backends::CachingDatabase;
    use ethrex_vm::backends::VMType;
    use ethrex_vm::backends::levm::LEVM;
    use tracing::debug;

    if req.cancel.load(Ordering::Acquire) || unix_now() >= req.deadline_unix {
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

    // DB stack pinned at the parent (head) state, mirroring
    // execute_block_pipeline: StoreVmDatabase -> CachingDatabase. Reads
    // populate the persistent RocksDB block/code caches underneath; the
    // decoded layers here are throwaway.
    let vm_db = match StoreVmDatabase::new(blockchain.storage.clone(), parent.clone()) {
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
    let cache_dyn: Arc<dyn ethrex_vm::backends::LevmDatabase> = cache.clone();

    // Publish the cache for handoff: `execute_block_pipeline` seeds the next
    // block's execution with it when the parent hash and fork match (see
    // `PrewarmedCache`). Published at slot start so even a cut-short pass
    // hands over whatever it warmed; entries written by an in-flight delta
    // after cancellation are still valid parent-state reads.
    let warmed_fork = config.fork(header.timestamp);
    if let Ok(mut slot) = blockchain.prewarmed.0.lock() {
        *slot = Some(PrewarmedEntry {
            parent_hash: parent.hash(),
            fork: warmed_fork,
            cache: cache_dyn.clone(),
        });
    }

    let cancel = req.cancel.clone();
    let deadline = req.deadline_unix;
    // End the slot once its cache holds as much bytecode as the node's code cache is
    // configured to keep. Nothing warmed in a slot is evicted: the cache is shared by every
    // pass and handed to the next block, and each sender group's database keeps every code
    // its transactions touched until the group ends. The gas budget alone (6x the gas
    // limit, per pass) let pending transactions that each call thousands of distinct large
    // contracts hold tens of GiB. Transactions already running finish, so the slot can pass
    // the budget by what they load.
    let code_budget = blockchain.storage.code_cache_budget_bytes();
    let budget_cache = cache.clone();
    let should_stop = move || {
        cancel.load(Ordering::Acquire)
            || unix_now() >= deadline
            || budget_cache.code_bytes() >= code_budget
    };

    // Log-only tally of the slot's distinct warmed txs and their total gas,
    // keyed by tx hash to dedup across the re-warming delta passes. Not
    // load-bearing for warming control.
    let mut warmed_union: FxHashMap<H256, u64> = FxHashMap::default();
    // Slot-level dedup for merkle-path warming (see `warm_merkle_paths`).
    // Presence = account path already walked; the value keeps the hashed
    // address and storage root so later delta passes can open storage tries
    // for new slots of already-walked accounts without re-hashing.
    // Seeded: pending transactions choose the keys.
    let mut walked_accounts: SeededHashMap<Address, (H256, H256)> = Default::default();
    let mut walked_slots: SeededHashSet<(Address, H256)> = Default::default();
    let mut merkle_paths: u64 = 0;
    let mut sender_nonces = SenderNonces::default();
    let mut warmed_senders = WarmedSenders::default();
    // Txs handed to `warm_txs` over the slot, counting re-warmed groups each time.
    let mut delta_txs: usize = 0;
    // Slot totals per phase, for the end-of-slot log. `filter_time` covers the
    // mempool snapshot and everything that turns it into the delta.
    let mut filter_time = Duration::ZERO;
    let mut warm_time = Duration::ZERO;
    let mut merkle_time = Duration::ZERO;
    let mut passes: u32 = 0;
    let mut any_err = false;
    // `None` forces the first snapshot regardless of the counter's value.
    let mut last_seq: Option<u64> = None;

    // Refreshing delta passes: every time the mempool changes, select the warm
    // set again and warm the senders whose selected txs changed since their last
    // warming (see `select_delta`), until the next block arrives (cancel) or the
    // slot boundary (deadline). A changed sender is warmed from its head nonce
    // (rather than only its new txs) so its successor txs validate against their
    // predecessors' state within one `warm_txs` call. Most included txs are sent
    // moments before their block, so a single start-of-slot pass would miss them.
    // All deltas share `cache`, so later passes get faster as the slot's state
    // accumulates.
    loop {
        if should_stop() {
            break;
        }
        let seq = blockchain.mempool.tx_seq();
        if last_seq != Some(seq) {
            last_seq = Some(seq);
            let filter_start = Instant::now();
            let txs_by_sender = match blockchain.mempool.filter_transactions(&filter) {
                Ok(txs_by_sender) => txs_by_sender,
                Err(e) => {
                    warn!("Prewarm pass aborted: mempool snapshot failed: {e}");
                    break;
                }
            };
            // Keep only each sender's ready contiguous prefix (drops stale +
            // gapped txs that would fail the nonce check and warm nothing).
            let Some(ready) = filter_ready(
                txs_by_sender,
                cache_dyn.as_ref(),
                &mut sender_nonces,
                pool,
                &should_stop,
            ) else {
                break;
            };
            let capped = cap_sender_depth(ready, MAX_WARMED_TXS_PER_SENDER_PER_PASS);
            // Hash each selected tx once, for both the slot tally and the delta.
            let warm_set: Vec<(Transaction, Address, H256)> =
                select_warm_set(capped, base_fee, gas_budget)
                    .into_iter()
                    .map(|(tx, sender)| {
                        let hash = tx.hash(&NativeCrypto);
                        (tx, sender, hash)
                    })
                    .collect();
            for (tx, _, hash) in &warm_set {
                warmed_union.insert(*hash, tx.gas_limit());
            }
            let (delta, to_record) = select_delta(warm_set, &warmed_senders);
            filter_time += filter_start.elapsed();
            if !delta.is_empty() {
                // `warm_txs` takes borrowed transactions; bridge the owned set.
                let view: Vec<(&Transaction, Address)> =
                    delta.iter().map(|(tx, s)| (tx, *s)).collect();
                let warm_start = Instant::now();
                let result = pool.install(|| {
                    LEVM::warm_txs(
                        &view,
                        &header,
                        cache_dyn.clone(),
                        VMType::L1,
                        &NativeCrypto,
                        &should_stop,
                    )
                });
                warm_time += warm_start.elapsed();
                // A stopped or failed call may have left groups unfinished, so
                // only a completed one marks its senders as warmed.
                if result.is_ok() && !should_stop() {
                    warmed_senders.extend(to_record);
                }
                any_err |= result.is_err();
                delta_txs += view.len();
                passes += 1;
                let merkle_start = Instant::now();
                merkle_paths += warm_merkle_paths(
                    blockchain,
                    parent,
                    &cache,
                    &mut walked_accounts,
                    &mut walked_slots,
                    pool,
                    &should_stop,
                );
                merkle_time += merkle_start.elapsed();
            }
        }
        // Arrival-poll cadence. Sleeping burns no CPU; the only cost is up to
        // one interval of harmless lag on cancel (no work is in flight).
        std::thread::sleep(MEMPOOL_POLL_INTERVAL);
    }

    if passes == 0 {
        debug!("Prewarm pass: nothing to warm this slot");
        return;
    }

    let stop_reason = if req.cancel.load(Ordering::Acquire) {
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
        "Prewarm pass for block {}: unique_txs={}, gas={}, delta_txs={}, passes={}, merkle_paths={}, filter_ms={}, warm_ms={}, merkle_ms={}, code_bytes={}, elapsed_ms={}, stop={}, err={}",
        header.number,
        warmed_union.len(),
        total_gas,
        delta_txs,
        passes,
        merkle_paths,
        filter_time.as_millis(),
        warm_time.as_millis(),
        merkle_time.as_millis(),
        cache.code_bytes(),
        start.elapsed().as_millis(),
        stop_reason,
        any_err,
    );
}

/// Storage slots per parallel merkle-warming task. Small enough that a single
/// hot contract's slots spread across every prewarm thread, large enough to
/// amortize opening its storage trie once per task.
#[cfg(feature = "rayon")]
const MERKLE_SLOT_CHUNK_SIZE: usize = 16;

/// Walks the account- and storage-trie paths of every key the warming pass
/// has touched so far, via `get_proof` (which reads each interior node on the
/// path). Ordinary reads skip interior trie nodes once flat-key-value is
/// active, so without this the merkleizer finds them cold at block time; the
/// proof walks pull them into the RocksDB block cache during the idle window.
/// The walks run in parallel on `pool`, account paths first, then storage
/// paths in chunks of [`MERKLE_SLOT_CHUNK_SIZE`] slots, and `should_stop` is
/// checked before every proof, so a cancelled pass releases the disk within one
/// proof per thread. Proof outputs are discarded — the reads are the product.
/// Returns the number of newly walked paths.
#[cfg(feature = "rayon")]
fn warm_merkle_paths(
    blockchain: &Blockchain,
    parent: &BlockHeader,
    cache: &ethrex_vm::backends::CachingDatabase,
    walked_accounts: &mut SeededHashMap<Address, (H256, H256)>,
    walked_slots: &mut SeededHashSet<(Address, H256)>,
    pool: &rayon::ThreadPool,
    should_stop: &(dyn Fn() -> bool + Sync),
) -> u64 {
    use ethrex_common::constants::EMPTY_TRIE_HASH;
    use ethrex_common::utils::keccak;
    use ethrex_storage::hash_key;
    use rayon::iter::{IntoParallelRefIterator, ParallelIterator};
    use std::sync::atomic::AtomicU64;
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

    // Record the delta before walking it, as later passes only look for keys
    // not walked yet; a walk cut short by a stop is not retried, the slot is over.
    let new_accounts: Vec<H256> = touched
        .accounts
        .into_iter()
        .map(|(addr, storage_root)| {
            let hashed = keccak(addr.to_fixed_bytes());
            walked_accounts.insert(addr, (hashed, storage_root));
            hashed
        })
        .collect();
    // Group new slots per account, then split each account's slots into chunks
    // that each open the storage trie once.
    let mut by_account: SeededHashMap<Address, Vec<H256>> = Default::default();
    for (addr, key) in touched.slots {
        if walked_slots.insert((addr, key)) {
            by_account.entry(addr).or_default().push(key);
        }
    }
    let mut slot_chunks: Vec<(H256, H256, &[H256])> = Vec::new();
    for (addr, keys) in &by_account {
        // Entries persist across the slot's passes, so slots of accounts
        // walked in earlier deltas still resolve.
        let Some(&(hashed, storage_root)) = walked_accounts.get(addr) else {
            continue;
        };
        if storage_root == *EMPTY_TRIE_HASH {
            continue;
        }
        for chunk in keys.chunks(MERKLE_SLOT_CHUNK_SIZE) {
            slot_chunks.push((hashed, storage_root, chunk));
        }
    }

    let storage = &blockchain.storage;
    let state_root = parent.state_root;
    let walked = AtomicU64::new(0);
    pool.install(|| {
        // Each rayon job opens its own state trie handle once and reuses it.
        new_accounts.par_iter().for_each_init(
            || {
                storage
                    .open_state_trie(state_root)
                    .inspect_err(|e| debug!("Merkle warm skipped: state trie unavailable: {e}"))
                    .ok()
            },
            |state_trie, hashed| {
                let Some(state_trie) = state_trie else {
                    return;
                };
                if should_stop() {
                    return;
                }
                let _ = state_trie.get_proof(hashed.as_bytes());
                walked.fetch_add(1, Ordering::Relaxed);
            },
        );
        slot_chunks
            .par_iter()
            .for_each(|&(hashed, storage_root, keys)| {
                if should_stop() {
                    return;
                }
                let Ok(storage_trie) = storage.open_storage_trie(hashed, state_root, storage_root)
                else {
                    return;
                };
                for key in keys {
                    if should_stop() {
                        return;
                    }
                    let _ = storage_trie.get_proof(&hash_key(key));
                    walked.fetch_add(1, Ordering::Relaxed);
                }
            });
    });
    walked.into_inner()
}

#[cfg(test)]
mod tests {
    use super::*;
    use ethrex_common::Address;
    use ethrex_common::types::{EIP1559Transaction, MempoolTransaction, Transaction};
    use rustc_hash::FxHashMap;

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
        let mut map = FxHashMap::default();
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
        let mut empty = FxHashMap::default();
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
    fn deadline_is_slot_boundary_plus_extension() {
        assert_eq!(PREWARM_EXTEND_PAST_SLOT_SECS, 4);
        assert_eq!(
            next_slot_deadline_unix(1_700_000_000),
            1_700_000_000 + SLOT_DURATION_SECS + 4
        );
    }

    fn header_at(number: u64) -> BlockHeader {
        BlockHeader {
            number,
            ..Default::default()
        }
    }

    #[test]
    fn canceller_fires_only_the_pass_for_the_payload_parent() {
        let (sender, receiver) = mpsc::channel();
        let handle = PrewarmHandle {
            sender,
            current_cancel: Default::default(),
        };
        let canceller = handle.canceller();
        let head = header_at(10);
        let next_head = header_at(11);

        // Before any pass there is nothing to cancel.
        canceller.cancel_if_parent(head.hash());
        assert!(!canceller.is_cancelled());

        handle.trigger(head.clone());
        let first = receiver.recv().expect("first pass queued");
        // A payload with another parent (here the head itself, re-sent: its
        // parent is not the head) leaves the pass running.
        canceller.cancel_if_parent(head.parent_hash);
        assert!(!first.cancel.load(Ordering::Acquire));
        // The head's child arrives: its parent is the head, so the pass stops.
        canceller.cancel_if_parent(head.hash());
        assert!(first.cancel.load(Ordering::Acquire));
        assert!(canceller.is_cancelled());

        // The next trigger installs a fresh pass for the new head. A late
        // payload for the old head's child no longer matches it.
        handle.trigger(next_head.clone());
        let second = receiver.recv().expect("second pass queued");
        assert!(!canceller.is_cancelled());
        canceller.cancel_if_parent(head.hash());
        assert!(!second.cancel.load(Ordering::Acquire));
        // Clones share the pass: one fires, the other observes it.
        let engine_api_canceller = canceller.clone();
        engine_api_canceller.cancel_if_parent(next_head.hash());
        assert!(second.cancel.load(Ordering::Acquire));
        assert!(canceller.is_cancelled());

        // The block executor's backstop cancels whatever pass is current.
        handle.trigger(header_at(12));
        let third = receiver.recv().expect("third pass queued");
        handle.cancel_current();
        assert!(third.cancel.load(Ordering::Acquire));
    }

    #[test]
    fn dropping_handle_closes_channel_while_a_canceller_lives() {
        let (sender, receiver) = mpsc::channel::<PrewarmRequest>();
        let handle = PrewarmHandle {
            sender,
            current_cancel: Default::default(),
        };
        let canceller = handle.canceller();
        let head = header_at(10);
        handle.trigger(head.clone());
        drop(handle);
        // The queued pass is still delivered, then the worker loop ends on the
        // error, so the worker exits even though the engine API still holds a
        // canceller.
        assert!(receiver.recv().is_ok());
        assert!(receiver.recv().is_err());
        canceller.cancel_if_parent(head.hash());
        assert!(canceller.is_cancelled());
    }

    #[test]
    fn select_prefers_higher_tip_sender_and_respects_budget() {
        let (a, tx_a) = make_tx(0xaa, 0, 100, 50, 21_000); // high tip
        let (b, tx_b) = make_tx(0xbb, 0, 100, 10, 21_000); // low tip
        let mut map = FxHashMap::default();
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
        let mut map = FxHashMap::default();
        map.insert(a, vec![tx0, tx1]);
        let set = select_warm_set(map, Some(1), 1_000_000);
        assert_eq!(set.len(), 2);
        assert_eq!(set[0].0.nonce(), 0);
        assert_eq!(set[1].0.nonce(), 1);
    }

    #[test]
    fn select_includes_budget_crossing_tx_then_stops() {
        let (a, tx0) = make_tx(0xaa, 0, 100, 50, 30_000);
        let (_, tx1) = make_tx(0xaa, 1, 100, 50, 30_000);
        let (_, tx2) = make_tx(0xaa, 2, 100, 50, 30_000);
        let mut map = FxHashMap::default();
        map.insert(a, vec![tx0, tx1, tx2]);
        // Budget 40k: tx0 (30k) is under, tx1 crosses to 60k and is included, tx2 is not.
        let set = select_warm_set(map, Some(1), 40_000);
        assert_eq!(set.len(), 2);
    }

    /// One `select_warm_set` output entry with its hash, as `run_pass` builds it.
    fn warm_entry(sender_byte: u8, nonce: u64, tip: u64) -> (Transaction, Address, H256) {
        let (sender, mtx) = make_tx(sender_byte, nonce, 100, tip, 21_000);
        let tx = mtx.transaction().clone();
        let hash = tx.hash(&ethrex_crypto::NativeCrypto);
        (tx, sender, hash)
    }

    fn nonces_and_senders(delta: &[(Transaction, Address)]) -> Vec<(u64, Address)> {
        delta.iter().map(|(tx, s)| (tx.nonce(), *s)).collect()
    }

    #[test]
    fn select_delta_skips_unchanged_senders() {
        let a = Address::repeat_byte(0xaa);
        let b = Address::repeat_byte(0xbb);
        let selection = || {
            vec![
                warm_entry(0xaa, 0, 50),
                warm_entry(0xaa, 1, 50),
                warm_entry(0xbb, 0, 40),
            ]
        };
        let mut warmed = WarmedSenders::default();

        // First refresh of the slot: every sender is new.
        let (delta, to_record) = select_delta(selection(), &warmed);
        assert_eq!(nonces_and_senders(&delta), vec![(0, a), (1, a), (0, b)]);
        warmed.extend(to_record);

        // Same selection on the next refresh: an empty delta, so `run_pass`
        // skips both `warm_txs` and the merkle walk.
        let (delta, to_record) = select_delta(selection(), &warmed);
        assert!(delta.is_empty());
        assert!(to_record.is_empty());
    }

    #[test]
    fn select_delta_rewarms_sender_with_appended_tx_from_head_nonce() {
        let a = Address::repeat_byte(0xaa);
        let mut warmed = WarmedSenders::default();
        let (_, to_record) = select_delta(
            vec![warm_entry(0xaa, 0, 50), warm_entry(0xbb, 0, 40)],
            &warmed,
        );
        warmed.extend(to_record);

        // Sender a's successor arrives: a is warmed again from nonce 0 so nonce
        // 1 runs on top of nonce 0's effects; unchanged b is skipped.
        let a1 = warm_entry(0xaa, 1, 50);
        let a1_hash = a1.2;
        let (delta, to_record) = select_delta(
            vec![warm_entry(0xaa, 0, 50), a1, warm_entry(0xbb, 0, 40)],
            &warmed,
        );
        assert_eq!(nonces_and_senders(&delta), vec![(0, a), (1, a)]);
        assert_eq!(to_record.len(), 1);
        assert_eq!(to_record[&a], vec![warm_entry(0xaa, 0, 50).2, a1_hash]);
    }

    #[test]
    fn select_delta_rewarms_sender_with_replaced_tx_from_head_nonce() {
        let a = Address::repeat_byte(0xaa);
        let mut warmed = WarmedSenders::default();
        let (_, to_record) = select_delta(
            vec![warm_entry(0xaa, 0, 50), warm_entry(0xaa, 1, 50)],
            &warmed,
        );
        warmed.extend(to_record);

        // Nonce 0 is replaced by a higher-tip tx: the whole group runs again.
        let (delta, to_record) = select_delta(
            vec![warm_entry(0xaa, 0, 60), warm_entry(0xaa, 1, 50)],
            &warmed,
        );
        assert_eq!(nonces_and_senders(&delta), vec![(0, a), (1, a)]);
        assert_eq!(to_record[&a][0], warm_entry(0xaa, 0, 60).2);
    }

    #[test]
    fn select_delta_skips_sender_cut_back_to_a_warmed_prefix() {
        let a = Address::repeat_byte(0xaa);
        let full = || {
            vec![
                warm_entry(0xaa, 0, 50),
                warm_entry(0xaa, 1, 50),
                warm_entry(0xaa, 2, 50),
            ]
        };
        let mut warmed = WarmedSenders::default();
        let (_, to_record) = select_delta(full(), &warmed);
        warmed.extend(to_record);

        // The gas budget now cuts the group after nonce 1: those two txs already
        // ran as the start of the warmed group, so nothing is warmed and the
        // longer recorded list stays.
        let mut cut = full();
        cut.truncate(2);
        let (delta, to_record) = select_delta(cut, &warmed);
        assert!(delta.is_empty());
        assert!(to_record.is_empty());
        assert_eq!(warmed[&a].len(), 3);

        // Back to the full group: still covered by the record.
        let (delta, _) = select_delta(full(), &warmed);
        assert!(delta.is_empty());

        // A group longer than the record is not a prefix of it: warmed again
        // from the head nonce.
        let mut longer = full();
        longer.push(warm_entry(0xaa, 3, 50));
        let (delta, to_record) = select_delta(longer, &warmed);
        assert_eq!(
            nonces_and_senders(&delta),
            vec![(0, a), (1, a), (2, a), (3, a)]
        );
        assert_eq!(to_record[&a].len(), 4);
    }

    #[test]
    fn trim_senders_to_ready_uses_cached_nonces() {
        // Readable at nonce 5: stale 4 dropped, ready 5 kept.
        let (readable, r4) = make_tx(0xaa, 4, 100, 50, 21_000);
        let (_, r5) = make_tx(0xaa, 5, 100, 50, 21_000);
        // Readable at nonce 0 but its lowest pending nonce is 2: nothing ready.
        let (gapped, g2) = make_tx(0xbb, 2, 100, 50, 21_000);
        // Read failed: left intact despite its gap.
        let (unreadable, u7) = make_tx(0xcc, 7, 100, 50, 21_000);
        // Never read (no entry): left intact too.
        let (unread, n9) = make_tx(0xdd, 9, 100, 50, 21_000);

        let mut map = FxHashMap::default();
        map.insert(readable, vec![r4, r5]);
        map.insert(gapped, vec![g2]);
        map.insert(unreadable, vec![u7]);
        map.insert(unread, vec![n9]);
        let mut nonces = SenderNonces::default();
        nonces.insert(readable, Some(5));
        nonces.insert(gapped, Some(0));
        nonces.insert(unreadable, None);

        let trimmed = trim_senders_to_ready(map, &nonces);

        assert_eq!(trimmed.len(), 3);
        assert_eq!(trimmed[&readable].len(), 1);
        assert_eq!(trimmed[&readable][0].transaction().nonce(), 5);
        assert!(!trimmed.contains_key(&gapped));
        assert_eq!(trimmed[&unreadable][0].transaction().nonce(), 7);
        assert_eq!(trimmed[&unread][0].transaction().nonce(), 9);
    }

    #[cfg(feature = "rayon")]
    fn test_pool() -> rayon::ThreadPool {
        rayon::ThreadPoolBuilder::new()
            .num_threads(2)
            .build()
            .expect("test pool")
    }

    // A `Database` whose `get_account_state` succeeds for one sender (returning
    // a fixed nonce) and fails for everyone else, to exercise `filter_ready`'s
    // read-error branch, and counts the reads. Every other method is
    // unreachable from `filter_ready`.
    #[cfg(feature = "rayon")]
    struct OneReadableSenderDb {
        ok_sender: Address,
        nonce: u64,
        reads: std::sync::atomic::AtomicUsize,
    }

    #[cfg(feature = "rayon")]
    impl OneReadableSenderDb {
        fn new(ok_sender: Address, nonce: u64) -> Self {
            Self {
                ok_sender,
                nonce,
                reads: Default::default(),
            }
        }

        fn reads(&self) -> usize {
            self.reads.load(Ordering::Relaxed)
        }
    }

    #[cfg(feature = "rayon")]
    impl ethrex_levm::db::Database for OneReadableSenderDb {
        fn get_account_state(
            &self,
            address: Address,
        ) -> Result<ethrex_common::types::AccountState, ethrex_levm::errors::DatabaseError>
        {
            self.reads.fetch_add(1, Ordering::Relaxed);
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

        let mut map = FxHashMap::default();
        map.insert(ok, vec![ok4, ok5, ok6]);
        map.insert(bad, vec![bad7, bad8]);

        let db = OneReadableSenderDb::new(ok, 5);
        let mut nonces = SenderNonces::default();
        let filtered =
            filter_ready(map, &db, &mut nonces, &test_pool(), &|| false).expect("not stopped");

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

        // Both outcomes are kept for the rest of the slot: the nonce and the failed read.
        assert_eq!(nonces[&ok], Some(5));
        assert_eq!(nonces[&bad], None);
    }

    #[cfg(feature = "rayon")]
    #[test]
    fn filter_ready_reads_each_sender_once_per_slot() {
        let snapshot = |extra: Option<u8>| {
            let mut map = FxHashMap::default();
            for sender_byte in [0xaa, 0xbb].into_iter().chain(extra) {
                let (sender, tx) = make_tx(sender_byte, 5, 100, 50, 21_000);
                map.insert(sender, vec![tx]);
            }
            map
        };
        let db = OneReadableSenderDb::new(Address::repeat_byte(0xaa), 5);
        let pool = test_pool();
        let mut nonces = SenderNonces::default();

        filter_ready(snapshot(None), &db, &mut nonces, &pool, &|| false).expect("not stopped");
        assert_eq!(db.reads(), 2);

        // A later refresh reads only the sender it has not seen, including
        // neither the readable sender nor the one whose read failed.
        let filtered = filter_ready(snapshot(Some(0xcc)), &db, &mut nonces, &pool, &|| false)
            .expect("not stopped");
        assert_eq!(db.reads(), 3);
        assert_eq!(filtered.len(), 3);
    }

    /// Walks each touched key's trie path once per slot, splitting a contract's
    /// slots across chunks, and counts exactly the paths it walked.
    #[cfg(feature = "rayon")]
    #[tokio::test]
    async fn warm_merkle_paths_walks_each_new_key_once() {
        use crate::vm::StoreVmDatabase;
        use ethrex_common::types::{Genesis, GenesisAccount};
        use ethrex_storage::{EngineType, Store};
        use ethrex_vm::backends::{CachingDatabase, LevmDatabase};

        let genesis_path = std::path::Path::new(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../fixtures/genesis/execution-api.json"
        ));
        let mut genesis = Genesis::try_from(genesis_path).expect("load genesis");
        // More slots than two chunks, so one account's walk spans several tasks.
        let slot_count = 2 * MERKLE_SLOT_CHUNK_SIZE as u64 + 3;
        let contract = Address::repeat_byte(0xc0);
        genesis.alloc.insert(
            contract,
            GenesisAccount {
                code: Default::default(),
                storage: (1..=slot_count)
                    .map(|slot| (U256::from(slot), U256::from(slot)))
                    .collect(),
                balance: U256::zero(),
                nonce: 1,
            },
        );
        let eoa = Address::repeat_byte(0xe0);
        genesis.alloc.insert(
            eoa,
            GenesisAccount {
                code: Default::default(),
                storage: Default::default(),
                balance: U256::one(),
                nonce: 0,
            },
        );
        let mut store = Store::new("prewarm-merkle", EngineType::InMemory).expect("store");
        store.add_initial_state(genesis).await.expect("genesis");
        let parent = store
            .get_block_header(0)
            .expect("header read")
            .expect("genesis header");
        let blockchain = Blockchain::for_test_harness(store.clone());
        let vm_db = StoreVmDatabase::new(store, parent.clone()).expect("vm db");
        let inner: Arc<dyn LevmDatabase> = Arc::new(Box::new(vm_db) as ethrex_vm::DynVmDatabase);
        let cache = CachingDatabase::new(inner, false);
        let touch_slots = |slots: std::ops::RangeInclusive<u64>| {
            for slot in slots {
                cache
                    .get_storage_value(contract, H256::from_low_u64_be(slot))
                    .expect("slot read");
            }
        };
        let pool = test_pool();
        let mut walked_accounts = SeededHashMap::default();
        let mut walked_slots = SeededHashSet::default();
        let mut walk = |stop: bool| {
            warm_merkle_paths(
                &blockchain,
                &parent,
                &cache,
                &mut walked_accounts,
                &mut walked_slots,
                &pool,
                &move || stop,
            )
        };

        // First pass: both accounts plus 20 slots (two chunks).
        cache.get_account_state(contract).expect("account read");
        cache.get_account_state(eoa).expect("account read");
        touch_slots(1..=20);
        assert_eq!(walk(false), 2 + 20);

        // A later pass walks only the new slots; their account was walked before.
        touch_slots(1..=slot_count);
        assert_eq!(walk(false), slot_count - 20);

        // Nothing new: nothing walked.
        assert_eq!(walk(false), 0);

        // A stopped pass walks nothing, and records nothing for later passes.
        let late = Address::repeat_byte(0x1a);
        cache.get_account_state(late).expect("account read");
        assert_eq!(walk(true), 0);
        assert_eq!(walk(false), 1);
    }

    #[cfg(feature = "rayon")]
    #[test]
    fn filter_ready_records_nothing_once_stopped() {
        let (sender, tx) = make_tx(0xaa, 5, 100, 50, 21_000);
        let mut map = FxHashMap::default();
        map.insert(sender, vec![tx]);
        let db = OneReadableSenderDb::new(sender, 5);
        let mut nonces = SenderNonces::default();

        let filtered = filter_ready(map, &db, &mut nonces, &test_pool(), &|| true);

        // A sender skipped by the stop must not be cached as unreadable.
        assert!(filtered.is_none());
        assert!(nonces.is_empty());
        assert_eq!(db.reads(), 0);
    }
}
