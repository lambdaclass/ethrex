//! Adaptive throughput- and latency-ranked peer scheduler for Snap Sync.
//!
//! Tracks per-peer EWMA verified throughput, RTT (and RTT deviation for P95 estimation),
//! live in-flight request counts, failure streaks, cooldown backoff, and invalid-proof bans.
//! Computes per-peer adaptive request budgets (`response_bytes`, `storage_batch_size`,
//! `timeout`, and straggler `hedge_after` thresholds) and enforces bounded concurrency per peer
//! proportional to proven verified throughput.

use ethrex_common::H256;
use rustc_hash::FxHashMap;
use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

/// Minimum adaptive snap response byte budget (256 KiB) for slow/degraded peers.
pub const MIN_ADAPTIVE_RESPONSE_BYTES: u64 = 256 * 1024;
/// Initial probe response byte budget (512 KiB) for unproven peers.
pub const DEFAULT_ADAPTIVE_RESPONSE_BYTES: u64 = 512 * 1024;
/// Maximum adaptive snap response byte budget (2 MiB) for fast proven peers.
pub const MAX_ADAPTIVE_RESPONSE_BYTES: u64 = 2 * 1024 * 1024;

/// Minimum storage account batch size for slow peers.
pub const MIN_ADAPTIVE_STORAGE_BATCH: usize = 64;
/// Default storage account batch size for unproven/medium peers.
pub const DEFAULT_ADAPTIVE_STORAGE_BATCH: usize = 512;
/// Maximum storage account batch size for fast proven peers (`<= CODEC_MAX_STORAGE_LISTS_PER_RESP`).
pub const MAX_ADAPTIVE_STORAGE_BATCH: usize = 960;

/// Lower clamp bound for adaptive peer timeouts (`clamp(3 * ewma_rtt, 1.5s, 6.0s)`).
pub const MIN_ADAPTIVE_TIMEOUT: Duration = Duration::from_millis(1_500);
/// Default timeout for newly seen / unproven peers.
pub const DEFAULT_ADAPTIVE_TIMEOUT: Duration = Duration::from_millis(3_500);
/// Upper clamp bound for adaptive peer timeouts.
pub const MAX_ADAPTIVE_TIMEOUT: Duration = Duration::from_millis(6_000);

/// Minimum straggler hedge wait before firing a speculative request to a faster peer.
pub const MIN_HEDGE_AFTER: Duration = Duration::from_millis(400);
/// Default straggler hedge wait when peer RTT history is still empty.
pub const DEFAULT_HEDGE_AFTER: Duration = Duration::from_millis(1_200);
/// Maximum straggler hedge wait.
pub const MAX_HEDGE_AFTER: Duration = Duration::from_millis(3_000);

/// Maximum pipelined concurrent requests allowed on a single blazing-fast low-RTT snap peer.
pub const MAX_PIPELINED_PER_PEER: usize = 48;
/// Concurrent requests that the snap peers that are both close and fast share.
const NEARBY_FAST_REQUESTS: usize = 48;
/// The most of them for one peer.
const MAX_NEARBY_FAST_CONCURRENCY: usize = 32;
/// Concurrent requests that the peers of the next tier share: good, but further away or busier.
const GOOD_REQUESTS: usize = 48;
/// The most of them for one peer.
const MAX_GOOD_CONCURRENCY: usize = 16;
/// Reference throughput per concurrent request slot (256 KiB/s -> 1 slot).
const THROUGHPUT_PER_SLOT_BPS: f64 = 256.0 * 1024.0;
/// EWMA smoothing factor for throughput and RTT observations.
const EWMA_ALPHA: f64 = 0.25;
/// Initial optimistic throughput estimate for unproven peers (512 KiB/s).
const UNPROVEN_DEFAULT_BPS: f64 = 512.0 * 1024.0;
/// Initial optimistic RTT estimate for unproven peers (300 ms).
const UNPROVEN_DEFAULT_RTT_MS: f64 = 300.0;
/// Explore newly connected unproven peers every N selections once we have enough proven peers.
const EXPLORATION_CADENCE: u64 = 4;
/// Always prioritize probing unproven peers while fewer than this many proven peers exist.
const MIN_PROVEN_PEERS_BEFORE_THROTTLE: usize = 16;
/// Number of invalid-proof strikes before immediately banning the peer from snap selection.
pub const INVALID_PROOF_BAN_STRIKES: u32 = 1;
/// Maximum number of concurrent straggler hedge requests globally to avoid retry storms.
const MAX_CONCURRENT_HEDGES: usize = 64;
/// Maximum number of peer stats retained in memory (idle disconnected peers are LRU-evicted).
const MAX_TRACKED_PEERS: usize = 512;

/// Exponential quarantine duration on invalid-proof strikes (expires so recovered/rotated
/// peers do not permanently exhaust a small peer pool).
fn ban_duration_for_strikes(strikes: u32) -> Duration {
    match strikes {
        0 => Duration::ZERO,
        1 => Duration::from_secs(10 * 60),
        2 => Duration::from_secs(60 * 60),
        _ => Duration::from_secs(6 * 60 * 60),
    }
}

/// Cooldown progression on consecutive timeout/empty failures (rapid backoff).
fn cooldown_for_streak(streak: u32) -> Duration {
    match streak {
        0 => Duration::ZERO,
        1 => Duration::from_millis(1_500),
        2 => Duration::from_secs(4),
        3 => Duration::from_secs(10),
        4 => Duration::from_secs(25),
        _ => Duration::from_secs(60),
    }
}

/// Adaptive request parameters computed for a specific peer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PeerRequestTuning {
    /// Target snap wire response budget in bytes (`256 KiB ..= 2 MiB`).
    pub response_bytes: u64,
    /// Number of storage accounts to include in a single `GetStorageRanges` batch.
    pub storage_batch_size: usize,
    /// Request timeout: `clamp(3 * ewma_rtt, 1.5s, 6.0s)`.
    pub timeout: Duration,
    /// Duration after which a lingering request may be hedged onto a higher-ranked peer.
    pub hedge_after: Duration,
}

impl PeerRequestTuning {
    /// Work that has to be queued for a request not to be hedged. A duplicate then only takes bandwidth
    /// from the queued work, and the slower of the two answers is thrown away.
    pub const UNHEDGED_QUEUE: usize = 64;

    /// Hedges only if little other work is `queued`. Otherwise it gives the peer twice as long, since
    /// the answer of a request that is given up late is also thrown away when it arrives.
    pub fn hedged_near_the_end(mut self, queued: usize) -> Self {
        if queued >= Self::UNHEDGED_QUEUE {
            self.timeout = self.timeout.saturating_mul(2);
            self.hedge_after = self.timeout.saturating_mul(2);
        }
        self
    }
}

impl Default for PeerRequestTuning {
    fn default() -> Self {
        Self {
            response_bytes: DEFAULT_ADAPTIVE_RESPONSE_BYTES,
            storage_batch_size: DEFAULT_ADAPTIVE_STORAGE_BATCH,
            timeout: DEFAULT_ADAPTIVE_TIMEOUT,
            hedge_after: DEFAULT_HEDGE_AFTER,
        }
    }
}

/// Per-peer EWMA performance and health state tracked by [`SnapPeerScheduler`].
#[derive(Debug, Clone)]
pub struct PeerSnapStats {
    pub verified_bytes_per_sec: f64,
    pub ewma_rtt_ms: f64,
    /// EWMA of `|rtt_ms - ewma_rtt_ms|` used to estimate P95 RTT (`ewma + 2 * rtt_var`).
    pub rtt_var_ms: f64,
    pub in_flight_requests: usize,
    pub success_count: u64,
    pub timeout_or_empty_streak: u32,
    pub invalid_proof_strikes: u32,
    pub cooldown_until: Option<Instant>,
    pub ban_until: Option<Instant>,
    pub probe_preemptions: u32,
    pub first_seen: Instant,
    pub last_activity: Instant,
    pub last_success: Option<Instant>,
    pub total_verified_bytes: u64,
}

impl PeerSnapStats {
    fn new(now: Instant) -> Self {
        Self {
            verified_bytes_per_sec: UNPROVEN_DEFAULT_BPS,
            ewma_rtt_ms: UNPROVEN_DEFAULT_RTT_MS,
            rtt_var_ms: UNPROVEN_DEFAULT_RTT_MS * 0.25,
            in_flight_requests: 0,
            success_count: 0,
            timeout_or_empty_streak: 0,
            invalid_proof_strikes: 0,
            cooldown_until: None,
            ban_until: None,
            probe_preemptions: 0,
            first_seen: now,
            last_activity: now,
            last_success: None,
            total_verified_bytes: 0,
        }
    }

    pub fn is_banned(&self, now: Instant) -> bool {
        self.ban_until.is_some_and(|until| until > now)
    }

    pub fn is_in_cooldown(&self, now: Instant) -> bool {
        self.cooldown_until.is_some_and(|until| until > now)
    }

    /// Bounded per-peer pipelining concurrency proportional to proven verified throughput
    /// and latency.
    #[allow(clippy::as_conversions)] // f64 throughput-to-slot count conversion, clamped to [1, MAX_PIPELINED_PER_PEER]
    pub fn max_concurrency(&self, now: Instant) -> usize {
        if self.is_banned(now) {
            return 0;
        }
        if self.success_count == 0 || self.timeout_or_empty_streak > 0 {
            return 1;
        }
        let by_throughput =
            (self.verified_bytes_per_sec / THROUGHPUT_PER_SLOT_BPS).floor() as usize;
        // Fast low-RTT peers answering small complete ranges (e.g. sparse account chunks)
        // still deserve strong pipelining even when responses are range-limited rather than
        // byte-budget-limited.
        let rtt_floor = if self.ewma_rtt_ms <= 50.0 {
            16
        } else if self.ewma_rtt_ms <= 150.0 {
            8
        } else if self.ewma_rtt_ms <= 300.0 {
            4
        } else {
            1
        };
        let mut cap = by_throughput
            .max(rtt_floor)
            .clamp(1, MAX_PIPELINED_PER_PEER);
        // High-latency peers should not build deep queues even on bursts.
        if self.ewma_rtt_ms > 2_500.0 {
            cap = 1;
        } else if self.ewma_rtt_ms > 1_500.0 {
            cap = cap.min(2);
        }
        cap
    }

    /// Estimated P95 RTT in milliseconds.
    pub fn p95_rtt_ms(&self) -> f64 {
        self.ewma_rtt_ms + 2.0 * self.rtt_var_ms
    }

    /// Adaptive request tuning (`response_bytes`, `storage_batch_size`, `timeout`, `hedge_after`).
    #[allow(clippy::as_conversions)] // f64 millisecond timeout/hedge clamping formulas
    pub fn tuning(&self) -> PeerRequestTuning {
        // Fresh unseen peer with no failures or preemptions yet: safe default probe.
        if self.success_count == 0
            && self.timeout_or_empty_streak == 0
            && self.probe_preemptions == 0
        {
            return PeerRequestTuning::default();
        }

        let response_bytes = if self.success_count == 0
            || self.timeout_or_empty_streak > 0
            || self.ewma_rtt_ms > 2_000.0
        {
            MIN_ADAPTIVE_RESPONSE_BYTES
        } else if self.verified_bytes_per_sec >= 3.0 * 1024.0 * 1024.0
            && self.ewma_rtt_ms <= 1_000.0
        {
            MAX_ADAPTIVE_RESPONSE_BYTES // 2 MiB
        } else if self.verified_bytes_per_sec >= 1.5 * 1024.0 * 1024.0
            && self.ewma_rtt_ms <= 1_200.0
        {
            1_536 * 1024 // 1.5 MiB
        } else if self.verified_bytes_per_sec >= 512.0 * 1024.0 {
            1_024 * 1024 // 1 MiB
        } else if self.verified_bytes_per_sec >= 256.0 * 1024.0 {
            DEFAULT_ADAPTIVE_RESPONSE_BYTES // 512 KiB
        } else {
            MIN_ADAPTIVE_RESPONSE_BYTES // 256 KiB
        };

        let storage_batch_size = match response_bytes {
            b if b >= 1_536 * 1024 => MAX_ADAPTIVE_STORAGE_BATCH,
            b if b >= 1_024 * 1024 => 800,
            b if b >= DEFAULT_ADAPTIVE_RESPONSE_BYTES => DEFAULT_ADAPTIVE_STORAGE_BATCH,
            _ => 128,
        }
        .clamp(MIN_ADAPTIVE_STORAGE_BATCH, MAX_ADAPTIVE_STORAGE_BATCH);

        // Adaptive timeout: clamp(3 * ewma_rtt, 1.5s, 6.0s).
        // Also lets an unproven slow peer that timed out at 3.5s step up toward 6.0s with 256 KiB.
        let timeout_ms = (3.0 * self.ewma_rtt_ms).clamp(
            MIN_ADAPTIVE_TIMEOUT.as_millis() as f64,
            MAX_ADAPTIVE_TIMEOUT.as_millis() as f64,
        );
        let timeout = Duration::from_millis(timeout_ms.round() as u64);

        // Hedge after P95 RTT * 1.25, clamped within [400ms, min(3s, timeout/2)].
        let max_hedge_ms = (timeout.as_millis() as f64 * 0.5)
            .min(MAX_HEDGE_AFTER.as_millis() as f64)
            .max(MIN_HEDGE_AFTER.as_millis() as f64);
        let hedge_ms =
            (self.p95_rtt_ms() * 1.25).clamp(MIN_HEDGE_AFTER.as_millis() as f64, max_hedge_ms);
        let hedge_after = Duration::from_millis(hedge_ms.round() as u64);

        PeerRequestTuning {
            response_bytes,
            storage_batch_size,
            timeout,
            hedge_after,
        }
    }

    /// Bounded per-peer pipelining concurrency proportional to proven verified throughput,
    /// latency, and the size of the healthy proven peer pool.
    ///
    /// When only a few peers are connected (cold startup), allows strong pipelining (up to 16)
    /// so initial account/storage download saturates early links immediately. Once a large healthy
    /// pool is available (`> 24` proven peers), tiers per-peer concurrency by recent proven
    /// throughput (`last_success <= 60s`) and RTT so blazing-fast low-RTT peers (`>= 4 MiB/s`,
    /// `<= 300 ms`) pipeline up to `8` requests and fast peers (`>= 1.5 MiB/s`, `<= 500 ms`)
    /// pipeline up to `6`, while slow peers (`> 900 ms` RTT) stay capped at `<= 2` and medium
    /// peers stay capped at `3..=4` so slow links never hoard tasks or trigger hedge storms.
    #[allow(clippy::as_conversions)] // f64 throughput-to-slot count conversion, clamped to [1, MAX_PIPELINED_PER_PEER]
    pub fn max_concurrency_for_pool(&self, proven_pool_size: usize, now: Instant) -> usize {
        const FAST_TIER_FRESHNESS: Duration = Duration::from_secs(60);
        let base = self.max_concurrency(now);
        let recent_fast_eligible = self.success_count > 0
            && self.timeout_or_empty_streak == 0
            && self
                .last_success
                .is_some_and(|ts| now.saturating_duration_since(ts) <= FAST_TIER_FRESHNESS);
        let pool_cap = if proven_pool_size <= 8 {
            16
        } else if proven_pool_size <= 24
            || (recent_fast_eligible
                && self.verified_bytes_per_sec >= 4.0 * 1024.0 * 1024.0
                && self.ewma_rtt_ms <= 300.0)
        {
            8
        } else if recent_fast_eligible
            && self.verified_bytes_per_sec >= 1.5 * 1024.0 * 1024.0
            && self.ewma_rtt_ms <= 500.0
        {
            6
        } else if self.ewma_rtt_ms > 900.0 {
            2
        } else if proven_pool_size <= 48 {
            4
        } else {
            3
        };
        base.min(pool_cap)
    }

    /// The tier with a budget of requests that the peer belongs to, as shown within the last minute.
    fn deep_tier(&self, now: Instant) -> Option<DeepTier> {
        let recent = self.success_count > 0
            && self.timeout_or_empty_streak == 0
            && !self.is_banned(now)
            && self
                .last_success
                .is_some_and(|ts| now.saturating_duration_since(ts) <= Duration::from_secs(60));
        if !recent {
            None
        } else if self.verified_bytes_per_sec >= 4.0 * 1024.0 * 1024.0 && self.ewma_rtt_ms <= 300.0
        {
            Some(DeepTier::NearbyFast)
        } else if self.verified_bytes_per_sec >= 1.5 * 1024.0 * 1024.0 && self.ewma_rtt_ms <= 700.0
        {
            Some(DeepTier::Good)
        } else {
            None
        }
    }

    /// [`Self::max_concurrency_for_pool`], or this peer's part of the requests of its [`DeepTier`] if
    /// that is more. On Mainnet a few such peers deliver most of the state. If one gets too much, its
    /// answers take longer and it drops to a lower tier.
    fn concurrency_cap(&self, proven_pool_size: usize, deep: DeepPeers, now: Instant) -> usize {
        let cap = self.max_concurrency_for_pool(proven_pool_size, now);
        let (requests, peers, most) = match self.deep_tier(now) {
            Some(DeepTier::NearbyFast) => (
                NEARBY_FAST_REQUESTS,
                deep.nearby_fast,
                MAX_NEARBY_FAST_CONCURRENCY,
            ),
            Some(DeepTier::Good) => (GOOD_REQUESTS, deep.good, MAX_GOOD_CONCURRENCY),
            None => return cap,
        };
        let part = requests.checked_div(peers).unwrap_or(requests).min(most);
        cap.max(part.min(self.max_concurrency(now)))
    }

    /// Expected completion time (seconds) for dispatching one more request of `target_bytes`.
    ///
    /// Models real remote snap-server per-connection queueing: remote clients process inbound
    /// snap requests sequentially or with narrow per-peer concurrency (~2), so each already
    /// in-flight request adds `service_s = (rtt_s * 0.5).max(transfer_s)` to expected completion
    /// time rather than assuming unbounded server parallelism.
    #[allow(clippy::as_conversions)] // f64 bandwidth/latency estimator
    pub fn expected_completion_secs(&self, target_bytes: u64) -> f64 {
        let effective_bps = self.verified_bytes_per_sec.max(16.0 * 1024.0);
        let rtt_s = (self.ewma_rtt_ms / 1_000.0).max(0.005);
        let transfer_s = (target_bytes as f64) / effective_bps;
        let service_s = (rtt_s * 0.5).max(transfer_s);
        rtt_s + (1.0 + self.in_flight_requests as f64) * service_s
    }

    /// Ranking score (higher is better): expected verified bytes delivered per second of
    /// completion time for a request of `probe_bytes` (clamped at `MIN_ADAPTIVE_RESPONSE_BYTES`).
    ///
    /// Evaluating both primary and candidate peers at the SAME request size prevents peers whose
    /// uncapped `tuning.response_bytes` is 2 MiB (clamped on the wire) from receiving an artificial
    /// ranking bonus, while letting larger requests (e.g. 1 MiB `GetAccountRange`) accurately
    /// weight bandwidth against RTT when selecting hedges.
    #[allow(clippy::as_conversions)] // f64 peer ranking heuristic
    pub fn rank_score_for_bytes(&self, probe_bytes: u64) -> f64 {
        let probe_bytes = probe_bytes.max(MIN_ADAPTIVE_RESPONSE_BYTES);
        let completion = self.expected_completion_secs(probe_bytes);
        let streak_penalty = 1.0 / (1.0 + self.timeout_or_empty_streak as f64);
        (probe_bytes as f64 / completion) * streak_penalty
    }

    /// Ranking score (higher is better) at the default `512 KiB` request size.
    pub fn rank_score(&self) -> f64 {
        self.rank_score_for_bytes(DEFAULT_ADAPTIVE_RESPONSE_BYTES)
    }
}

/// Snap peers that get more requests at once than the size of the pool allows by itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DeepTier {
    /// At least 4 MiB/s and at most 300 ms.
    NearbyFast,
    /// At least 1.5 MiB/s and at most 700 ms.
    Good,
}

/// How many peers share the requests of each [`DeepTier`].
#[derive(Debug, Clone, Copy, Default)]
struct DeepPeers {
    nearby_fast: usize,
    good: usize,
}

/// RAII guard that decrements a peer's `in_flight_requests` when dropped.
#[must_use = "dropping this guard immediately releases the peer's scheduler in-flight slot"]
#[derive(Debug)]
pub struct SnapInFlightGuard {
    scheduler: Arc<SnapPeerScheduler>,
    peer_id: H256,
}

impl Drop for SnapInFlightGuard {
    fn drop(&mut self) {
        self.scheduler.release_in_flight(self.peer_id);
    }
}

/// RAII guard bounding the number of concurrent straggler hedge requests globally.
#[must_use = "dropping this guard releases the global hedge slot"]
#[derive(Debug)]
pub struct HedgeGuard {
    active_hedges: Arc<AtomicUsize>,
}

impl Drop for HedgeGuard {
    fn drop(&mut self) {
        self.active_hedges.fetch_sub(1, Ordering::Relaxed);
    }
}

/// Summary snapshot of scheduler state for periodic telemetry/logging.
#[derive(Debug, Clone, Copy, Default)]
pub struct SchedulerSummary {
    pub tracked_peers: usize,
    pub proven_peers: usize,
    pub cooled_down_peers: usize,
    pub banned_peers: usize,
    pub total_in_flight: usize,
    pub top_peer_bps: u64,
    pub median_rtt_ms: u64,
}

/// Priority window granted to primary callers (e.g. `GetAccountRange`) after failing to acquire
/// a slot, exceeding AccountRange's 50 ms retry interval so speculative consumers (`EarlyFlatStoragePipeline`)
/// yield cleanly instead of repeatedly reacquiring the last eligible slot.
const PRIMARY_PRIORITY_WINDOW: Duration = Duration::from_millis(250);

#[derive(Debug, Default)]
struct SchedulerInner {
    peers: FxHashMap<H256, PeerSnapStats>,
    selection_count: u64,
    primary_priority_until: Option<Instant>,
}

/// Thread-safe adaptive snap peer scheduler shared across all `PeerHandler` clones.
#[derive(Debug)]
pub struct SnapPeerScheduler {
    inner: Mutex<SchedulerInner>,
    active_hedges: Arc<AtomicUsize>,
}

impl Default for SnapPeerScheduler {
    fn default() -> Self {
        Self::new()
    }
}

/// Scheduler-level slot reservation policy protecting higher-priority callers (e.g.
/// `GetAccountRange`) from starvation by speculative background consumers (e.g.
/// `EarlyFlatStoragePipeline`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SnapSlotReservation {
    /// No reservation (primary account, bulk storage, healing, and bytecode traffic).
    #[default]
    None,
    /// Reserve real eligible request slots across currently non-banned, non-cooling-down peers
    /// (intersected with each connection's remaining physical peer-table request permits):
    /// - When `total_eligible_slots >= 2 * target`: keeps strictly `>= target` eligible slots free
    ///   after this dispatch.
    /// - When `2 <= total_eligible_slots < 2 * target`: keeps strictly `>= total_eligible_slots.div_ceil(2)`
    ///   eligible slots free after this dispatch.
    /// - When `total_eligible_slots == 1`:
    ///   - In a degraded multi-peer pool (`candidate_count > 1`) OR while a primary caller has
    ///     recently been starved (`primary_waiting`), reserves `1` slot (yielding completely).
    ///   - Only in a genuinely single-peer setup (`candidate_count == 1 && !primary_waiting`)
    ///     allows a single dispatch.
    ReserveAtLeast(usize),
}

impl SnapSlotReservation {
    #[inline]
    fn required_free_slots_after_dispatch(
        self,
        total_eligible_slots: usize,
        candidate_count: usize,
        primary_waiting: bool,
    ) -> usize {
        match self {
            Self::None => 0,
            Self::ReserveAtLeast(0) => 0,
            Self::ReserveAtLeast(target) => {
                if total_eligible_slots <= 1 {
                    if candidate_count > 1 || primary_waiting {
                        1
                    } else {
                        0
                    }
                } else if total_eligible_slots < target.saturating_mul(2) {
                    total_eligible_slots.div_ceil(2)
                } else {
                    target
                }
            }
        }
    }
}

impl SnapPeerScheduler {
    pub fn new() -> Self {
        Self {
            inner: Mutex::new(SchedulerInner::default()),
            active_hedges: Arc::new(AtomicUsize::new(0)),
        }
    }

    /// Select the highest-ranked eligible snap peer from `candidates`, atomically reserving
    /// an in-flight slot and returning its adaptive [`PeerRequestTuning`] and RAII guard.
    pub fn select_peer(
        self: &Arc<Self>,
        candidates: &[H256],
        now: Instant,
    ) -> Option<(H256, PeerRequestTuning, SnapInFlightGuard)> {
        let with_unbounded_cap: Vec<(H256, usize)> = candidates
            .iter()
            .copied()
            .map(|id| (id, usize::MAX))
            .collect();
        self.select_peer_internal(
            &with_unbounded_cap,
            None,
            DEFAULT_ADAPTIVE_RESPONSE_BYTES,
            SnapSlotReservation::None,
            now,
        )
    }

    /// Select the highest-ranked eligible snap peer from `candidates` while atomically honoring
    /// `reservation` over actual non-banned, non-cooling-down eligible request slots.
    pub fn select_peer_with_reservation(
        self: &Arc<Self>,
        candidates: &[H256],
        reservation: SnapSlotReservation,
        now: Instant,
    ) -> Option<(H256, PeerRequestTuning, SnapInFlightGuard)> {
        let with_unbounded_cap: Vec<(H256, usize)> = candidates
            .iter()
            .copied()
            .map(|id| (id, usize::MAX))
            .collect();
        self.select_peer_with_reservation_and_capacity(&with_unbounded_cap, reservation, now)
    }

    /// Like [`Self::select_peer_with_reservation`], intersecting scheduler per-peer capacity with
    /// each candidate's physical remaining peer-table connection request permits (`(peer_id, remaining_permits)`).
    pub fn select_peer_with_reservation_and_capacity(
        self: &Arc<Self>,
        candidates: &[(H256, usize)],
        reservation: SnapSlotReservation,
        now: Instant,
    ) -> Option<(H256, PeerRequestTuning, SnapInFlightGuard)> {
        self.select_peer_internal(
            candidates,
            None,
            DEFAULT_ADAPTIVE_RESPONSE_BYTES,
            reservation,
            now,
        )
    }

    /// Select a strictly higher-ranked peer than `primary_peer` to hedge a lingering straggler
    /// evaluated at the default `512 KiB` request size.
    /// Enforces the global concurrent-hedge cap to prevent retry amplification storms.
    pub fn select_hedge_peer(
        self: &Arc<Self>,
        candidates: &[H256],
        primary_peer: H256,
        now: Instant,
    ) -> Option<(H256, PeerRequestTuning, SnapInFlightGuard, HedgeGuard)> {
        self.select_hedge_peer_for_bytes(
            candidates,
            primary_peer,
            DEFAULT_ADAPTIVE_RESPONSE_BYTES,
            now,
        )
    }

    /// Select a strictly higher-ranked peer than `primary_peer` to hedge a lingering straggler
    /// for a request of `probe_bytes` (e.g. `1 MiB` for `GetAccountRange`, `512 KiB` for
    /// `GetStorageRanges`). Enforces the global concurrent-hedge cap.
    pub fn select_hedge_peer_for_bytes(
        self: &Arc<Self>,
        candidates: &[H256],
        primary_peer: H256,
        probe_bytes: u64,
        now: Instant,
    ) -> Option<(H256, PeerRequestTuning, SnapInFlightGuard, HedgeGuard)> {
        let with_unbounded_cap: Vec<(H256, usize)> = candidates
            .iter()
            .copied()
            .map(|id| (id, usize::MAX))
            .collect();
        self.select_hedge_peer_for_bytes_with_capacity(
            &with_unbounded_cap,
            primary_peer,
            probe_bytes,
            now,
        )
    }

    /// Like [`Self::select_hedge_peer_for_bytes`], accepting the full physical-capacity candidate
    /// snapshot (`(peer_id, remaining_permits)`) so `proven_count` and pool-aware concurrency caps
    /// remain consistent with primary selection even when a proven peer has zero remaining physical
    /// permits while still holding an in-flight Snap request.
    pub fn select_hedge_peer_for_bytes_with_capacity(
        self: &Arc<Self>,
        candidates: &[(H256, usize)],
        primary_peer: H256,
        probe_bytes: u64,
        now: Instant,
    ) -> Option<(H256, PeerRequestTuning, SnapInFlightGuard, HedgeGuard)> {
        // Atomically acquire a global hedge slot before taking the mutex.
        let mut current = self.active_hedges.load(Ordering::Relaxed);
        loop {
            if current >= MAX_CONCURRENT_HEDGES {
                return None;
            }
            match self.active_hedges.compare_exchange_weak(
                current,
                current.saturating_add(1),
                Ordering::AcqRel,
                Ordering::Relaxed,
            ) {
                Ok(_) => break,
                Err(actual) => current = actual,
            }
        }
        let hedge_guard = HedgeGuard {
            active_hedges: Arc::clone(&self.active_hedges),
        };

        let (peer_id, tuning, in_flight_guard) = self.select_peer_internal(
            candidates,
            Some(primary_peer),
            probe_bytes,
            SnapSlotReservation::None,
            now,
        )?;
        Some((peer_id, tuning, in_flight_guard, hedge_guard))
    }

    fn select_peer_internal(
        self: &Arc<Self>,
        candidates: &[(H256, usize)],
        hedge_against: Option<H256>,
        probe_bytes: u64,
        reservation: SnapSlotReservation,
        now: Instant,
    ) -> Option<(H256, PeerRequestTuning, SnapInFlightGuard)> {
        if candidates.is_empty() {
            if reservation == SnapSlotReservation::None && hedge_against.is_none() {
                let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                inner.primary_priority_until = now.checked_add(PRIMARY_PRIORITY_WINDOW);
            }
            return None;
        }
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());

        // Ensure every candidate is registered so newly connected peers are visible immediately.
        for &(peer_id, _) in candidates {
            let entry = inner
                .peers
                .entry(peer_id)
                .or_insert_with(|| PeerSnapStats::new(now));
            entry.last_activity = now;
        }

        // Bound memory under long-running peer churn by LRU-evicting idle disconnected entries.
        if inner.peers.len() > MAX_TRACKED_PEERS {
            let excess = inner.peers.len().saturating_sub(MAX_TRACKED_PEERS);
            let mut evictable: Vec<(H256, Instant)> = inner
                .peers
                .iter()
                .filter(|(id, stats)| {
                    stats.in_flight_requests == 0
                        && !stats.is_banned(now)
                        && !candidates.iter().any(|(cid, _)| cid == *id)
                })
                .map(|(id, stats)| (*id, stats.last_activity))
                .collect();
            evictable.sort_unstable_by_key(|(_, ts)| *ts);
            for (id, _) in evictable.into_iter().take(excess) {
                inner.peers.remove(&id);
            }
        }

        // For straggler hedging, compute the primary peer's current score/expected completion
        // at the same `probe_bytes` for both proven and unproven primaries so hedging is always
        // evaluated consistently against the candidate's `rank_score_for_bytes(probe_bytes)`.
        let primary_score = hedge_against.and_then(|primary_id| {
            inner
                .peers
                .get(&primary_id)
                .map(|s| s.rank_score_for_bytes(probe_bytes))
        });

        let proven_count = candidates
            .iter()
            .filter(|(id, conn_rem)| {
                inner.peers.get(id).is_some_and(|s| {
                    (*conn_rem > 0 || s.in_flight_requests > 0)
                        && s.success_count > 0
                        && !s.is_banned(now)
                        && !s.is_in_cooldown(now)
                })
            })
            .count();

        let mut deep = DeepPeers::default();
        for (id, conn_rem) in candidates {
            // A peer whose connection is full of other requests takes no part.
            let usable = inner
                .peers
                .get(id)
                .filter(|s| *conn_rem > 0 || s.in_flight_requests > 0);
            match usable.and_then(|s| s.deep_tier(now)) {
                Some(DeepTier::NearbyFast) => deep.nearby_fast = deep.nearby_fast.saturating_add(1),
                Some(DeepTier::Good) => deep.good = deep.good.saturating_add(1),
                None => {}
            }
        }

        let primary_waiting = inner
            .primary_priority_until
            .is_some_and(|until| now < until);

        if reservation != SnapSlotReservation::None {
            let mut total_eligible_slots = 0usize;
            let mut remaining_eligible_slots = 0usize;
            for &(id, conn_rem) in candidates {
                if Some(id) == hedge_against {
                    continue;
                }
                let Some(s) = inner.peers.get(&id) else {
                    continue;
                };
                if s.is_banned(now) || s.is_in_cooldown(now) {
                    continue;
                }
                let cap = s.concurrency_cap(proven_count, deep, now);
                let sched_free = cap.saturating_sub(s.in_flight_requests);
                let actual_free = sched_free.min(conn_rem);
                // Include `in_flight_requests` even when `conn_rem == 0` so consuming a peer's
                // last physical permit does not shrink `total_eligible_slots` and relax the
                // reservation floor on subsequent dispatches.
                let actual_cap = s.in_flight_requests.saturating_add(actual_free);
                total_eligible_slots = total_eligible_slots.saturating_add(actual_cap);
                remaining_eligible_slots = remaining_eligible_slots.saturating_add(actual_free);
            }
            let min_free_after = reservation.required_free_slots_after_dispatch(
                total_eligible_slots,
                candidates.len(),
                primary_waiting,
            );
            if remaining_eligible_slots <= min_free_after {
                return None;
            }
        }

        let is_explore_turn = hedge_against.is_none()
            && (proven_count < MIN_PROVEN_PEERS_BEFORE_THROTTLE
                || inner.selection_count.is_multiple_of(EXPLORATION_CADENCE));

        // Mild exploration: if an unproven, never-preempted idle peer is ready on an exploration
        // turn, probe the oldest unseen one so newly connected peers get ranked immediately.
        let mut chosen: Option<H256> = None;
        if is_explore_turn {
            chosen = candidates
                .iter()
                .copied()
                .filter(|(id, conn_rem)| *conn_rem > 0 && Some(*id) != hedge_against)
                .filter_map(|(id, _)| {
                    let s = inner.peers.get(&id)?;
                    if s.success_count == 0
                        && s.timeout_or_empty_streak == 0
                        && s.probe_preemptions == 0
                        && !s.is_banned(now)
                        && !s.is_in_cooldown(now)
                        && s.in_flight_requests < s.concurrency_cap(proven_count, deep, now)
                    {
                        Some((id, s.first_seen))
                    } else {
                        None
                    }
                })
                .min_by_key(|(_, first_seen)| *first_seen)
                .map(|(id, _)| id);
        }

        if chosen.is_none() {
            let mut best: Option<(H256, f64)> = None;
            for &(peer_id, conn_rem) in candidates {
                if conn_rem == 0 || Some(peer_id) == hedge_against {
                    continue;
                }
                let Some(stats) = inner.peers.get(&peer_id) else {
                    continue;
                };
                if stats.is_banned(now) || stats.is_in_cooldown(now) {
                    continue;
                }
                if stats.in_flight_requests >= stats.concurrency_cap(proven_count, deep, now) {
                    continue;
                }
                // For hedging, prefer proven peers and require beating the primary peer.
                if let Some(min_score) = primary_score {
                    if stats.success_count == 0 {
                        continue;
                    }
                    let score = stats.rank_score_for_bytes(probe_bytes);
                    if score <= min_score {
                        continue;
                    }
                    if best.is_none_or(|(_, best_score)| score > best_score) {
                        best = Some((peer_id, score));
                    }
                } else {
                    let score = stats.rank_score_for_bytes(probe_bytes);
                    if best.is_none_or(|(_, best_score)| score > best_score) {
                        best = Some((peer_id, score));
                    }
                }
            }
            chosen = best.map(|(id, _)| id);
        }

        let Some(peer_id) = chosen else {
            if reservation == SnapSlotReservation::None && hedge_against.is_none() {
                inner.primary_priority_until = now.checked_add(PRIMARY_PRIORITY_WINDOW);
            }
            return None;
        };
        if reservation == SnapSlotReservation::None && hedge_against.is_none() {
            inner.primary_priority_until = None;
        }
        inner.selection_count = inner.selection_count.saturating_add(1);
        let stats = inner.peers.get_mut(&peer_id)?;
        stats.in_flight_requests = stats.in_flight_requests.saturating_add(1);
        let tuning = stats.tuning();
        drop(inner);

        Some((
            peer_id,
            tuning,
            SnapInFlightGuard {
                scheduler: Arc::clone(self),
                peer_id,
            },
        ))
    }

    fn release_in_flight(&self, peer_id: H256) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(stats) = inner.peers.get_mut(&peer_id) {
            stats.in_flight_requests = stats.in_flight_requests.saturating_sub(1);
        }
    }

    /// Record a proof-verified snap response with its verified payload size and observed wire RTT.
    #[allow(clippy::as_conversions)] // f64 throughput EWMA estimation
    pub fn record_success(&self, peer_id: H256, verified_bytes: u64, rtt: Duration, now: Instant) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let stats = inner
            .peers
            .entry(peer_id)
            .or_insert_with(|| PeerSnapStats::new(now));

        let rtt_ms = (rtt.as_secs_f64() * 1_000.0).max(1.0);
        let sample_bps = (verified_bytes as f64) / (rtt_ms / 1_000.0);
        // Small complete responses (e.g. sparse account chunks or tiny contracts) are
        // range-limited rather than bandwidth-limited; avoid letting them drag down a fast
        // peer's EWMA throughput estimate.
        let exercises_bandwidth = verified_bytes >= 64 * 1024;

        if stats.success_count == 0 {
            stats.ewma_rtt_ms = rtt_ms;
            stats.rtt_var_ms = rtt_ms * 0.25;
            if exercises_bandwidth || sample_bps > stats.verified_bytes_per_sec {
                stats.verified_bytes_per_sec = sample_bps;
            }
        } else {
            let diff = (rtt_ms - stats.ewma_rtt_ms).abs();
            stats.rtt_var_ms = (1.0 - EWMA_ALPHA) * stats.rtt_var_ms + EWMA_ALPHA * diff;
            stats.ewma_rtt_ms = (1.0 - EWMA_ALPHA) * stats.ewma_rtt_ms + EWMA_ALPHA * rtt_ms;
            if exercises_bandwidth || sample_bps > stats.verified_bytes_per_sec {
                stats.verified_bytes_per_sec =
                    (1.0 - EWMA_ALPHA) * stats.verified_bytes_per_sec + EWMA_ALPHA * sample_bps;
            }
        }

        stats.success_count = stats.success_count.saturating_add(1);
        stats.probe_preemptions = 0;
        // Preserve active cooldown and invalid-proof quarantine deadlines so a late
        // pipelined success from an earlier in-flight request cannot prematurely lift
        // backoff or unban the peer.
        if !stats.is_banned(now) && !stats.is_in_cooldown(now) {
            stats.timeout_or_empty_streak = 0;
            stats.cooldown_until = None;
        }
        if !stats.is_banned(now) {
            stats.ban_until = None;
        }
        stats.last_activity = now;
        stats.last_success = Some(now);
        stats.total_verified_bytes = stats.total_verified_bytes.saturating_add(verified_bytes);
    }

    /// Record a timeout, empty refusal, or transport error; applies rapid cooldown backoff.
    pub fn record_timeout_or_empty(&self, peer_id: H256, elapsed: Duration, now: Instant) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let stats = inner
            .peers
            .entry(peer_id)
            .or_insert_with(|| PeerSnapStats::new(now));

        stats.timeout_or_empty_streak = stats.timeout_or_empty_streak.saturating_add(1);
        let elapsed_ms = (elapsed.as_secs_f64() * 1_000.0).max(1.0);
        let penalized_rtt = elapsed_ms.max(stats.ewma_rtt_ms * 1.5).min(10_000.0);
        if stats.success_count == 0 {
            // Unproven peer timed out: adopt observed elapsed directly so next retry adapts
            // its timeout upward toward 6.0s instead of repeating the same 3.5s failure.
            stats.ewma_rtt_ms = stats.ewma_rtt_ms.max(elapsed_ms).min(10_000.0);
        } else {
            stats.ewma_rtt_ms = (1.0 - EWMA_ALPHA) * stats.ewma_rtt_ms + EWMA_ALPHA * penalized_rtt;
        }
        stats.verified_bytes_per_sec = (stats.verified_bytes_per_sec * 0.5).max(8.0 * 1024.0);
        stats.cooldown_until = now.checked_add(cooldown_for_streak(stats.timeout_or_empty_streak));
        stats.last_activity = now;
    }

    /// Record that a hedge beat this primary peer while it was lingering.
    /// Gently increases its RTT estimate without putting it in a hard failure cooldown,
    /// and clears unproven newcomer priority so it cannot starve newly connected peers.
    pub fn record_straggler_preempted(&self, peer_id: H256, elapsed: Duration, now: Instant) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let stats = inner
            .peers
            .entry(peer_id)
            .or_insert_with(|| PeerSnapStats::new(now));
        let elapsed_ms = (elapsed.as_secs_f64() * 1_000.0).max(1.0);
        if elapsed_ms > stats.ewma_rtt_ms {
            let diff = elapsed_ms - stats.ewma_rtt_ms;
            stats.rtt_var_ms = (1.0 - EWMA_ALPHA) * stats.rtt_var_ms + EWMA_ALPHA * diff;
            stats.ewma_rtt_ms = (1.0 - EWMA_ALPHA) * stats.ewma_rtt_ms + EWMA_ALPHA * elapsed_ms;
        }
        stats.probe_preemptions = stats.probe_preemptions.saturating_add(1);
        stats.verified_bytes_per_sec = (stats.verified_bytes_per_sec * 0.85).max(16.0 * 1024.0);
        stats.last_activity = now;
    }

    /// Record an invalid proof or corrupted hash response: immediately demotes/quarantines
    /// the peer with an exponentially growing ban window.
    pub fn record_invalid_proof(&self, peer_id: H256, now: Instant) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let stats = inner
            .peers
            .entry(peer_id)
            .or_insert_with(|| PeerSnapStats::new(now));
        stats.invalid_proof_strikes = stats.invalid_proof_strikes.saturating_add(1);
        stats.verified_bytes_per_sec = 0.0;
        let duration = ban_duration_for_strikes(stats.invalid_proof_strikes);
        stats.ban_until = now.checked_add(duration);
        stats.cooldown_until = now.checked_add(duration);
        stats.last_activity = now;
    }

    /// Inspect a snapshot of a peer's tracked metrics (primarily for diagnostics and tests).
    pub fn stats_for(&self, peer_id: H256) -> Option<PeerSnapStats> {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.peers.get(&peer_id).cloned()
    }

    /// Compute the current adaptive tuning for a peer (falls back to default if unseen).
    pub fn tuning_for(&self, peer_id: H256) -> PeerRequestTuning {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner
            .peers
            .get(&peer_id)
            .map(PeerSnapStats::tuning)
            .unwrap_or_default()
    }

    /// Aggregate summary across currently tracked peers for periodic logs.
    #[allow(clippy::as_conversions)] // f64 telemetry gauges to u64 summary display
    pub fn summary(&self, now: Instant) -> SchedulerSummary {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let mut rtts = Vec::new();
        let mut summary = SchedulerSummary {
            tracked_peers: inner.peers.len(),
            ..Default::default()
        };
        for stats in inner.peers.values() {
            summary.total_in_flight = summary
                .total_in_flight
                .saturating_add(stats.in_flight_requests);
            if stats.is_banned(now) {
                summary.banned_peers = summary.banned_peers.saturating_add(1);
            } else if stats.is_in_cooldown(now) {
                summary.cooled_down_peers = summary.cooled_down_peers.saturating_add(1);
            }
            if stats.success_count > 0 && !stats.is_banned(now) {
                summary.proven_peers = summary.proven_peers.saturating_add(1);
                summary.top_peer_bps = summary
                    .top_peer_bps
                    .max(stats.verified_bytes_per_sec as u64);
                rtts.push(stats.ewma_rtt_ms as u64);
            }
        }
        if !rtts.is_empty() {
            rtts.sort_unstable();
            summary.median_rtt_ms = rtts.get(rtts.len() / 2).copied().unwrap_or(0);
        }
        summary
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn peer(n: u64) -> H256 {
        H256::from_low_u64_be(n)
    }

    #[test]
    fn prefers_fast_peer_over_slow_and_pipelines_fast_peer() {
        let sched = Arc::new(SnapPeerScheduler::new());
        let now = Instant::now();
        let fast = peer(1);
        let slow = peer(2);

        // Fast peer: 4 MiB/s, 80 ms RTT.
        for _ in 0..3 {
            sched.record_success(fast, 320 * 1024, Duration::from_millis(80), now);
        }
        // Slow peer: 64 KiB/s, 1200 ms RTT.
        for _ in 0..3 {
            sched.record_success(slow, 76 * 1024, Duration::from_millis(1_200), now);
        }

        let fast_stats = sched.stats_for(fast).unwrap();
        let slow_stats = sched.stats_for(slow).unwrap();
        assert!(
            fast_stats.max_concurrency(now) >= 6,
            "fast peer should pipeline: {}",
            fast_stats.max_concurrency(now)
        );
        assert_eq!(slow_stats.max_concurrency(now), 1);

        // Even with multiple requests already in flight on `fast`, `fast` stays preferred over `slow`.
        let mut guards = Vec::new();
        for _ in 0..4 {
            let (picked, _tuning, guard) = sched
                .select_peer(&[slow, fast], now)
                .expect("should pick fast peer");
            assert_eq!(picked, fast);
            guards.push(guard);
        }
        assert_eq!(sched.stats_for(fast).unwrap().in_flight_requests, 4);
        drop(guards);
        assert_eq!(sched.stats_for(fast).unwrap().in_flight_requests, 0);
    }

    #[test]
    fn hedges_only_near_the_end_of_the_work() {
        let tuning = PeerRequestTuning::default();
        let queue = PeerRequestTuning::UNHEDGED_QUEUE;
        assert_eq!(tuning.hedged_near_the_end(queue - 1), tuning);
        let unhedged = tuning.hedged_near_the_end(queue);
        assert_eq!(unhedged.timeout, tuning.timeout * 2);
        assert!(unhedged.hedge_after > unhedged.timeout);
    }

    #[test]
    fn timeout_or_empty_applies_cooldown_and_invalid_proof_bans_immediately() {
        let sched = Arc::new(SnapPeerScheduler::new());
        let now = Instant::now();
        let healthy = peer(1);
        let flaky = peer(2);
        let malicious = peer(3);

        sched.record_success(healthy, 512 * 1024, Duration::from_millis(200), now);
        sched.record_success(flaky, 2 * 1024 * 1024, Duration::from_millis(100), now);
        sched.record_success(malicious, 4 * 1024 * 1024, Duration::from_millis(50), now);

        // Malicious peer sends an invalid proof -> quarantined immediately even though it was fastest.
        sched.record_invalid_proof(malicious, now);
        assert!(sched.stats_for(malicious).unwrap().is_banned(now));
        assert_eq!(sched.stats_for(malicious).unwrap().max_concurrency(now), 0);
        assert!(sched.select_peer(&[malicious], now).is_none());

        // Quarantine eventually expires so a recovered peer does not permanently deplete small pools.
        let after_ban = now + Duration::from_secs(10 * 60 + 1);
        assert!(!sched.stats_for(malicious).unwrap().is_banned(after_ban));
        assert!(sched.select_peer(&[malicious], after_ban).is_some());

        // Late pipelined success arriving during an active quarantine must NOT clear the ban.
        let late_success = now + Duration::from_millis(100);
        sched.record_success(
            malicious,
            1024 * 1024,
            Duration::from_millis(80),
            late_success,
        );
        assert!(sched.stats_for(malicious).unwrap().is_banned(late_success));
        assert!(sched.select_peer(&[malicious], late_success).is_none());

        // Flaky peer times out -> enters cooldown; healthy peer is picked instead.
        sched.record_timeout_or_empty(flaky, Duration::from_secs(3), now);
        assert!(sched.stats_for(flaky).unwrap().is_in_cooldown(now));
        let (picked, _, _g) = sched
            .select_peer(&[malicious, flaky, healthy], now)
            .expect("healthy peer must be selected");
        assert_eq!(picked, healthy);

        // Consecutive failures escalate cooldown backoff.
        let first_cooldown = sched.stats_for(flaky).unwrap().cooldown_until.unwrap();
        sched.record_timeout_or_empty(flaky, Duration::from_secs(3), now);
        let second_cooldown = sched.stats_for(flaky).unwrap().cooldown_until.unwrap();
        assert!(second_cooldown > first_cooldown);

        // Once cooldown expires, flaky peer becomes selectable again (with concurrency 1).
        let after_cooldown = second_cooldown + Duration::from_millis(1);
        let (picked_after, _, _g2) = sched
            .select_peer(&[flaky], after_cooldown)
            .expect("flaky peer recovers after cooldown");
        assert_eq!(picked_after, flaky);
    }

    #[test]
    fn explores_newly_connected_peers_promptly() {
        let sched = Arc::new(SnapPeerScheduler::new());
        let t0 = Instant::now();
        let proven = peer(1);
        let newcomer = peer(2);

        sched.record_success(proven, 2 * 1024 * 1024, Duration::from_millis(100), t0);

        // Newly connected peer gets probed quickly while idle (`in_flight == 0`).
        let (first_pick, tuning, guard) = sched
            .select_peer(&[proven, newcomer], t0)
            .expect("should probe newcomer");
        assert_eq!(first_pick, newcomer);
        assert_eq!(tuning.response_bytes, DEFAULT_ADAPTIVE_RESPONSE_BYTES);

        // While newcomer has 1 probe in flight (max_concurrency = 1), proven handles subsequent work.
        let (second_pick, _, _guard2) = sched
            .select_peer(&[proven, newcomer], t0)
            .expect("proven handles work while newcomer is probed");
        assert_eq!(second_pick, proven);
        drop(guard);
    }

    #[test]
    fn adaptive_tuning_scales_response_bytes_batch_size_and_clamps_timeout() {
        let sched = Arc::new(SnapPeerScheduler::new());
        let now = Instant::now();
        let blazing = peer(1);
        let slow = peer(2);
        let ultra_low_rtt = peer(3);
        let very_high_rtt = peer(4);

        // Fast peer: 8 MiB/s, 200 ms RTT -> 2 MiB budget, 600 batch, timeout clamped to 1.5s.
        sched.record_success(blazing, 1_600 * 1024, Duration::from_millis(200), now);
        let fast_tuning = sched.tuning_for(blazing);
        assert_eq!(fast_tuning.response_bytes, MAX_ADAPTIVE_RESPONSE_BYTES);
        assert_eq!(fast_tuning.storage_batch_size, MAX_ADAPTIVE_STORAGE_BATCH);
        assert_eq!(fast_tuning.timeout, MIN_ADAPTIVE_TIMEOUT);

        // Slow peer: 64 KiB/s, 1200 ms RTT -> 256 KiB budget, 128 batch, timeout = 3 * 1.2s = 3.6s.
        sched.record_success(slow, 76 * 1024, Duration::from_millis(1_200), now);
        let slow_tuning = sched.tuning_for(slow);
        assert_eq!(slow_tuning.response_bytes, MIN_ADAPTIVE_RESPONSE_BYTES);
        assert_eq!(slow_tuning.storage_batch_size, 128);
        assert_eq!(slow_tuning.timeout, Duration::from_millis(3_600));

        // Ultra-low RTT (20ms) clamps timeout at 1.5s and hedge_after at 400ms.
        sched.record_success(ultra_low_rtt, 512 * 1024, Duration::from_millis(20), now);
        let low_tuning = sched.tuning_for(ultra_low_rtt);
        assert_eq!(low_tuning.timeout, MIN_ADAPTIVE_TIMEOUT);
        assert_eq!(low_tuning.hedge_after, MIN_HEDGE_AFTER);

        // High RTT (3500ms) clamps timeout at 6.0s and drops budget to 256 KiB.
        sched.record_success(very_high_rtt, 512 * 1024, Duration::from_millis(3_500), now);
        let high_tuning = sched.tuning_for(very_high_rtt);
        assert_eq!(high_tuning.timeout, MAX_ADAPTIVE_TIMEOUT);
        assert_eq!(high_tuning.response_bytes, MIN_ADAPTIVE_RESPONSE_BYTES);
        assert!(high_tuning.hedge_after <= MAX_HEDGE_AFTER);
    }

    #[test]
    fn straggler_hedge_selects_strictly_higher_ranked_peer_and_caps_concurrency() {
        let sched = Arc::new(SnapPeerScheduler::new());
        let now = Instant::now();
        let slow_primary = peer(1);
        let fast_backup = peer(2);
        let slower_other = peer(3);

        sched.record_success(slow_primary, 200 * 1024, Duration::from_millis(900), now);
        sched.record_success(
            fast_backup,
            4 * 1024 * 1024,
            Duration::from_millis(120),
            now,
        );
        sched.record_success(slower_other, 64 * 1024, Duration::from_millis(2_000), now);

        // Hedging slow_primary picks fast_backup, never slow_primary or slower_other.
        let (hedge_peer, _, ig, hg) = sched
            .select_hedge_peer(
                &[slow_primary, slower_other, fast_backup],
                slow_primary,
                now,
            )
            .expect("must hedge onto faster peer");
        assert_eq!(hedge_peer, fast_backup);

        // Hedging fast_backup finds no strictly faster candidate.
        assert!(
            sched
                .select_hedge_peer(&[slow_primary, slower_other, fast_backup], fast_backup, now)
                .is_none()
        );
        drop((ig, hg));

        // Global hedge cap prevents retry amplification storms even when many fast peers exist.
        let mut hedge_guards = Vec::new();
        let fast_peers: Vec<H256> = (10..30).map(peer).collect();
        for &p in &fast_peers {
            sched.record_success(p, 4 * 1024 * 1024, Duration::from_millis(80), now);
        }
        let mut all = fast_peers;
        all.push(slow_primary);
        for _ in 0..MAX_CONCURRENT_HEDGES {
            let (_p, _t, ig, hg) = sched
                .select_hedge_peer(&all, slow_primary, now)
                .expect("under global cap should grant hedge");
            hedge_guards.push((ig, hg));
        }
        assert!(
            sched.select_hedge_peer(&all, slow_primary, now).is_none(),
            "global hedge cap must block additional concurrent hedges"
        );
        drop(hedge_guards);
        assert!(
            sched.select_hedge_peer(&all, slow_primary, now).is_some(),
            "dropping hedge guards must release global hedge slots"
        );
    }

    #[test]
    fn straggler_preemption_nudges_rtt_without_hard_cooldown() {
        let sched = Arc::new(SnapPeerScheduler::new());
        let now = Instant::now();
        let p = peer(7);
        sched.record_success(p, 1024 * 1024, Duration::from_millis(200), now);
        let before = sched.stats_for(p).unwrap();

        sched.record_straggler_preempted(p, Duration::from_millis(1_000), now);
        let after = sched.stats_for(p).unwrap();
        assert!(after.ewma_rtt_ms > before.ewma_rtt_ms);
        assert!(after.verified_bytes_per_sec < before.verified_bytes_per_sec);
        assert!(!after.is_in_cooldown(now));
        assert!(!after.is_banned(now));
    }

    #[test]
    fn unproven_peer_adapts_timeout_and_budget_after_timeout() {
        let sched = Arc::new(SnapPeerScheduler::new());
        let now = Instant::now();
        let slow_unproven = peer(42);

        // First probe fails at default 3.5s timeout -> next retry shrinks budget to 256 KiB
        // and raises timeout to 6.0s so a legitimate 4s peer can succeed.
        sched.record_timeout_or_empty(slow_unproven, DEFAULT_ADAPTIVE_TIMEOUT, now);
        let tuning = sched.tuning_for(slow_unproven);
        assert_eq!(tuning.response_bytes, MIN_ADAPTIVE_RESPONSE_BYTES);
        assert_eq!(tuning.storage_batch_size, 128);
        assert_eq!(tuning.timeout, MAX_ADAPTIVE_TIMEOUT);
    }

    #[test]
    fn preempted_unproven_peer_does_not_starve_fresh_newcomers() {
        let sched = Arc::new(SnapPeerScheduler::new());
        let t0 = Instant::now();
        let lingering = peer(1);
        let fresh = peer(2);

        // Register lingering first, then preempt it via a hedge.
        let (first, _, g1) = sched.select_peer(&[lingering], t0).unwrap();
        assert_eq!(first, lingering);
        drop(g1);
        sched.record_straggler_preempted(lingering, Duration::from_millis(1_500), t0);

        // Now fresh newcomer joins: exploration must probe fresh instead of lingering.
        let (picked, _, _g2) = sched
            .select_peer(&[lingering, fresh], t0 + Duration::from_millis(10))
            .unwrap();
        assert_eq!(picked, fresh);
    }

    #[test]
    fn scheduler_bounds_tracked_peer_state() {
        let sched = Arc::new(SnapPeerScheduler::new());
        let t0 = Instant::now();
        for i in 1..=(MAX_TRACKED_PEERS as u64 + 64) {
            let pid = peer(i);
            let now = t0 + Duration::from_millis(i);
            let _ = sched.select_peer(&[pid], now);
        }
        let summary = sched.summary(t0 + Duration::from_secs(10));
        assert!(
            summary.tracked_peers <= MAX_TRACKED_PEERS,
            "tracked peers must stay bounded: {}",
            summary.tracked_peers
        );
    }

    /// Reproducible isolated before-vs-after benchmark on a heterogeneous Mainnet-like
    /// 30-peer snap pool (fast, medium, slow/straggling, empty/timeout, invalid-proof).
    /// Run with: `cargo test --release -p ethrex-p2p --lib bench_heterogeneous_peer_pool -- --ignored --nocapture`
    #[test]
    #[ignore = "isolated before-vs-after scheduler benchmark"]
    fn bench_heterogeneous_peer_pool() {
        #[derive(Clone, Copy)]
        enum PeerProfile {
            Fast,
            Medium,
            SlowStraggler,
            EmptyTimeout,
            InvalidProof,
        }

        // 30 heterogeneous peers matching Mainnet snap diversity.
        let mut profiles = Vec::new();
        for _ in 0..5 {
            profiles.push(PeerProfile::Fast);
        }
        for _ in 0..10 {
            profiles.push(PeerProfile::Medium);
        }
        for _ in 0..10 {
            profiles.push(PeerProfile::SlowStraggler);
        }
        for _ in 0..3 {
            profiles.push(PeerProfile::EmptyTimeout);
        }
        for _ in 0..2 {
            profiles.push(PeerProfile::InvalidProof);
        }
        let peer_ids: Vec<H256> = (1..=profiles.len() as u64).map(peer).collect();

        // Simulate downloading 256 MiB of verified state (deterministic pseudo-random stalls).
        let target_bytes: u64 = 256 * 1024 * 1024;
        let eval_request =
            |idx: usize, req_bytes: u64, seq: u64, timeout_ms: f64| -> (bool, bool, u64, f64) {
                // Returns (verified, invalid_proof, bytes_delivered, rtt_ms)
                match profiles[idx] {
                    PeerProfile::Fast => {
                        let bytes = req_bytes.min(2 * 1024 * 1024);
                        let rtt = 45.0 + (bytes as f64 / (6.0 * 1024.0 * 1024.0)) * 1_000.0;
                        (true, false, bytes, rtt)
                    }
                    PeerProfile::Medium => {
                        let bytes = req_bytes.min(768 * 1024);
                        let rtt = 220.0 + (bytes as f64 / (600.0 * 1024.0)) * 1_000.0;
                        (true, false, bytes, rtt)
                    }
                    PeerProfile::SlowStraggler => {
                        let bytes = req_bytes.min(256 * 1024);
                        let straggler = seq.is_multiple_of(5);
                        let raw_rtt = if straggler {
                            4_800.0
                        } else {
                            1_100.0 + (bytes as f64 / (128.0 * 1024.0)) * 1_000.0
                        };
                        if raw_rtt > timeout_ms {
                            (false, false, 0, timeout_ms)
                        } else {
                            (true, false, bytes, raw_rtt)
                        }
                    }
                    PeerProfile::EmptyTimeout => (false, false, 0, timeout_ms.min(5_000.0)),
                    PeerProfile::InvalidProof => (false, true, 0, 120.0),
                }
            };

        // 1) BEFORE: Legacy PeerTable score-only load balancer (static 512 KiB, static 5s timeout, no hedging).
        let mut legacy_scores = vec![0i64; profiles.len()];
        let mut legacy_in_flight = vec![0i64; profiles.len()];
        let mut legacy_done_bytes = 0u64;
        let mut legacy_now_ms = 0.0f64;
        let mut legacy_events: Vec<(f64, usize, bool, bool, u64)> = Vec::new();
        let mut legacy_seq = 0u64;
        let mut legacy_invalid_hits = 0u64;
        let max_global_inflight = 64usize;

        while legacy_done_bytes < target_bytes {
            while legacy_events.len() < max_global_inflight {
                let pick = (0..profiles.len())
                    .filter(|&i| {
                        let ratio = (legacy_scores[i] + 50) as f64 / 100.0;
                        let max_req = (100.0 * ratio).max(1.0);
                        (legacy_in_flight[i] as f64) < max_req
                    })
                    .max_by_key(|&i| legacy_scores[i] - legacy_in_flight[i]);
                let Some(idx) = pick else { break };
                legacy_in_flight[idx] += 1;
                legacy_seq += 1;
                let (ok, invalid, bytes, rtt) = eval_request(idx, 512 * 1024, legacy_seq, 5_000.0);
                legacy_events.push((legacy_now_ms + rtt, idx, ok, invalid, bytes));
            }
            let min_pos = legacy_events
                .iter()
                .enumerate()
                .min_by(|(_, a), (_, b)| a.0.total_cmp(&b.0))
                .unwrap()
                .0;
            let (finish_ms, idx, ok, invalid, bytes) = legacy_events.swap_remove(min_pos);
            legacy_now_ms = finish_ms;
            legacy_in_flight[idx] -= 1;
            if ok {
                legacy_scores[idx] = (legacy_scores[idx] + 1).min(50);
                legacy_done_bytes += bytes;
            } else {
                // Legacy client called record_failure (-1) even on invalid proofs.
                if invalid {
                    legacy_invalid_hits += 1;
                }
                legacy_scores[idx] = (legacy_scores[idx] - 1).max(-50);
            }
        }

        // 2) AFTER: SnapPeerScheduler (EWMA throughput/latency, pipelining, adaptive budget/timeout, straggler hedging).
        let sched = Arc::new(SnapPeerScheduler::new());
        let t0 = Instant::now();
        let mut after_done_bytes = 0u64;
        let mut after_now_ms = 0.0f64;
        struct SimEvent {
            finish_ms: f64,
            idx: usize,
            ok: bool,
            invalid: bool,
            bytes: u64,
            observed_rtt: f64,
            guard: SnapInFlightGuard,
            hedge_guard: Option<HedgeGuard>,
        }
        let mut after_events: Vec<SimEvent> = Vec::new();
        let mut after_seq = 0u64;
        let mut after_invalid_hits = 0u64;
        let mut hedges_won = 0u64;

        while after_done_bytes < target_bytes {
            let now_inst = t0 + Duration::from_secs_f64(after_now_ms / 1_000.0);
            while after_events.len() < max_global_inflight {
                let Some((picked_id, tuning, guard)) = sched.select_peer(&peer_ids, now_inst)
                else {
                    break;
                };
                let idx = peer_ids.iter().position(|id| *id == picked_id).unwrap();
                after_seq += 1;
                let (mut ok, mut invalid, mut bytes, mut rtt) = eval_request(
                    idx,
                    tuning.response_bytes,
                    after_seq,
                    tuning.timeout.as_millis() as f64,
                );
                let mut final_idx = idx;
                let hedge_after_ms = tuning.hedge_after.as_millis() as f64;
                let hedge_at = now_inst + Duration::from_secs_f64(hedge_after_ms / 1_000.0);
                if rtt > hedge_after_ms
                    && let Some((hedge_id, hedge_tuning, hedge_guard, hg)) =
                        sched.select_hedge_peer(&peer_ids, picked_id, hedge_at)
                {
                    let h_idx = peer_ids.iter().position(|id| *id == hedge_id).unwrap();
                    let (h_ok, h_inv, h_bytes, h_rtt) = eval_request(
                        h_idx,
                        hedge_tuning.response_bytes,
                        after_seq,
                        hedge_tuning.timeout.as_millis() as f64,
                    );
                    if h_ok && hedge_after_ms + h_rtt < rtt {
                        sched.record_straggler_preempted(
                            picked_id,
                            Duration::from_secs_f64((hedge_after_ms + h_rtt) / 1_000.0),
                            hedge_at,
                        );
                        ok = h_ok;
                        invalid = h_inv;
                        bytes = h_bytes;
                        rtt = hedge_after_ms + h_rtt;
                        final_idx = h_idx;
                        hedges_won += 1;
                        drop(guard);
                        after_events.push(SimEvent {
                            finish_ms: after_now_ms + rtt,
                            idx: final_idx,
                            ok,
                            invalid,
                            bytes,
                            observed_rtt: h_rtt,
                            guard: hedge_guard,
                            hedge_guard: Some(hg),
                        });
                        continue;
                    }
                    drop((hedge_guard, hg));
                }
                after_events.push(SimEvent {
                    finish_ms: after_now_ms + rtt,
                    idx: final_idx,
                    ok,
                    invalid,
                    bytes,
                    observed_rtt: rtt,
                    guard,
                    hedge_guard: None,
                });
            }
            if after_events.is_empty() {
                after_now_ms += 100.0;
                continue;
            }
            let min_pos = after_events
                .iter()
                .enumerate()
                .min_by(|(_, a), (_, b)| a.finish_ms.total_cmp(&b.finish_ms))
                .unwrap()
                .0;
            let SimEvent {
                finish_ms,
                idx,
                ok,
                invalid,
                bytes,
                observed_rtt,
                guard,
                hedge_guard,
            } = after_events.swap_remove(min_pos);
            drop((guard, hedge_guard));
            after_now_ms = finish_ms;
            let now_inst = t0 + Duration::from_secs_f64(after_now_ms / 1_000.0);
            let pid = peer_ids[idx];
            if ok {
                sched.record_success(
                    pid,
                    bytes,
                    Duration::from_secs_f64(observed_rtt / 1_000.0),
                    now_inst,
                );
                after_done_bytes += bytes;
            } else if invalid {
                after_invalid_hits += 1;
                sched.record_invalid_proof(pid, now_inst);
            } else {
                sched.record_timeout_or_empty(
                    pid,
                    Duration::from_secs_f64(observed_rtt / 1_000.0),
                    now_inst,
                );
            }
        }

        let before_mb_s = (target_bytes as f64 / (1024.0 * 1024.0)) / (legacy_now_ms / 1_000.0);
        let after_mb_s = (target_bytes as f64 / (1024.0 * 1024.0)) / (after_now_ms / 1_000.0);
        let speedup = legacy_now_ms / after_now_ms;
        eprintln!(
            "HETEROGENEOUS_30_PEER_256MIB: before_ms={:.1} ({:.2} MiB/s, reqs={}, invalid_hits={}) | after_ms={:.1} ({:.2} MiB/s, reqs={}, invalid_hits={}, hedges_won={}) | speedup={:.2}x",
            legacy_now_ms,
            before_mb_s,
            legacy_seq,
            legacy_invalid_hits,
            after_now_ms,
            after_mb_s,
            after_seq,
            after_invalid_hits,
            hedges_won,
            speedup,
        );
        assert!(after_now_ms < legacy_now_ms);
        assert_eq!(after_invalid_hits, 2); // each invalid-proof peer banned after exactly 1 strike
    }

    #[test]
    fn late_pipelined_success_does_not_clear_active_cooldown() {
        let sched = Arc::new(SnapPeerScheduler::new());
        let p = peer(0x77);
        let t0 = Instant::now();

        // Warm up the peer so it can pipeline multiple in-flight requests.
        for i in 0..4 {
            sched.record_success(
                p,
                1024 * 1024,
                Duration::from_millis(80),
                t0 + Duration::from_millis(i * 20),
            );
        }

        // One pipelined request times out at t1, placing the peer in active cooldown.
        let t1 = t0 + Duration::from_secs(1);
        sched.record_timeout_or_empty(p, Duration::from_millis(3_000), t1);
        let after_timeout = sched.stats_for(p).unwrap();
        assert!(after_timeout.is_in_cooldown(t1));
        assert_eq!(after_timeout.timeout_or_empty_streak, 1);

        // An earlier pipelined request completes 100ms later while cooldown is still active.
        let t_late = t1 + Duration::from_millis(100);
        sched.record_success(p, 512 * 1024, Duration::from_millis(120), t_late);

        let during_cooldown = sched.stats_for(p).unwrap();
        assert!(
            during_cooldown.is_in_cooldown(t_late),
            "late pipelined success must not clear an active cooldown"
        );
        assert_eq!(
            during_cooldown.timeout_or_empty_streak, 1,
            "late pipelined success must retain timeout_or_empty_streak during cooldown"
        );
        assert!(
            sched.select_peer(&[p], t_late).is_none(),
            "peer must remain ineligible until its cooldown expires"
        );

        // Once the cooldown expires, the peer becomes selectable again and a fresh success clears the streak.
        let t_after = t1 + Duration::from_secs(5);
        assert!(sched.select_peer(&[p], t_after).is_some());
        sched.record_success(p, 512 * 1024, Duration::from_millis(100), t_after);
        let recovered = sched.stats_for(p).unwrap();
        assert!(!recovered.is_in_cooldown(t_after));
        assert_eq!(recovered.timeout_or_empty_streak, 0);
    }

    #[test]
    fn lone_nearby_fast_peer_gets_more_requests() {
        let now = Instant::now();
        let in_flight_of_fast = |fast: u64| {
            let sched = Arc::new(SnapPeerScheduler::new());
            let candidates: Vec<H256> = (1..=60).map(peer).collect();
            for (i, &id) in (1..).zip(&candidates) {
                let rtt = if i <= fast { 100 } else { 2_000 };
                for _ in 0..3 {
                    sched.record_success(id, 1024 * 1024, Duration::from_millis(rtt), now);
                }
            }
            let guards: Vec<_> = (0..100)
                .map(|_| sched.select_peer(&candidates, now).expect("free slot"))
                .collect();
            let busiest = (1..=fast)
                .map(|i| sched.stats_for(peer(i)).unwrap().in_flight_requests)
                .max();
            drop(guards);
            busiest.unwrap()
        };
        assert_eq!([1, 2, 6, 10].map(in_flight_of_fast), [32, 24, 8, 8]);

        // Not once its answers take longer, or stopped coming.
        let one = DeepPeers {
            nearby_fast: 1,
            good: 1,
        };
        let sched = SnapPeerScheduler::new();
        sched.record_success(peer(1), 1024 * 1024, Duration::from_millis(100), now);
        let stats = sched.stats_for(peer(1)).unwrap();
        assert_eq!(stats.concurrency_cap(60, one, now), 32);
        assert_eq!(
            stats.concurrency_cap(60, one, now + Duration::from_secs(61)),
            3
        );
        sched.record_success(peer(1), 1024 * 1024, Duration::from_millis(1_500), now);
        let stats = sched.stats_for(peer(1)).unwrap();
        assert_eq!(stats.deep_tier(now), Some(DeepTier::Good));
        assert_eq!(stats.concurrency_cap(60, one, now), 16);
        let four = DeepPeers { good: 4, ..one };
        assert_eq!(stats.concurrency_cap(60, four, now), 12);
        let many = DeepPeers { good: 40, ..one };
        assert_eq!(
            stats.concurrency_cap(60, many, now),
            6,
            "the cap of the pool"
        );
        // Further away still: no longer one of them.
        sched.record_success(peer(1), 1024 * 1024, Duration::from_millis(3_000), now);
        let stats = sched.stats_for(peer(1)).unwrap();
        assert_eq!(stats.deep_tier(now), None);
        assert_eq!(stats.concurrency_cap(60, one, now), 2);
    }

    #[test]
    fn peers_of_a_deep_tier_share_its_requests() {
        let now = Instant::now();
        // Peers 1 and 2 are close and fast, 3 to 6 good, the other 54 slow. The last `full` good ones
        // have no permit left on their connection. Returns what each of the first six gets.
        let fill = |full: u64, reservation: SnapSlotReservation| {
            let sched = Arc::new(SnapPeerScheduler::new());
            let mut candidates = Vec::new();
            for i in 1..=60u64 {
                let (bytes, rtt) = match i {
                    1..=2 => (1024 * 1024, 100),
                    3..=6 => (2 * 1024 * 1024, 400),
                    _ => (1024 * 1024, 2_000),
                };
                for _ in 0..3 {
                    sched.record_success(peer(i), bytes, Duration::from_millis(rtt), now);
                }
                let occupied = (3..=6).contains(&i) && i > 6 - full;
                candidates.push((peer(i), if occupied { 0 } else { 100 }));
            }
            let mut guards = Vec::new();
            while let Some((.., guard)) =
                sched.select_peer_with_reservation_and_capacity(&candidates, reservation, now)
            {
                guards.push(guard);
            }
            let got =
                [1, 2, 3, 4, 5, 6].map(|i| sched.stats_for(peer(i)).unwrap().in_flight_requests);
            (got, guards.len())
        };
        let (got, all) = fill(0, SnapSlotReservation::None);
        assert_eq!(got, [24, 24, 12, 12, 12, 12]);
        assert_eq!(fill(3, SnapSlotReservation::None).0, [24, 24, 16, 0, 0, 0]);
        // A reservation counts the same slots.
        let (_, reserved) = fill(0, SnapSlotReservation::ReserveAtLeast(10));
        assert_eq!(reserved, all - 10);
    }

    #[test]
    fn large_healthy_pool_spreads_80_workers_across_many_distinct_peers() {
        let sched = Arc::new(SnapPeerScheduler::new());
        let now = Instant::now();
        let mut candidates = Vec::with_capacity(100);
        for i in 1u64..=100 {
            let id = peer(i);
            candidates.push(id);
            // 6 blazing-fast peers (~18 MiB/s, 28ms RTT) + 94 solid peers (~2 MiB/s, 250ms RTT).
            if i <= 6 {
                for _ in 0..3 {
                    sched.record_success(id, 512 * 1024, Duration::from_millis(28), now);
                }
            } else {
                for _ in 0..3 {
                    sched.record_success(id, 512 * 1024, Duration::from_millis(250), now);
                }
            }
        }

        let mut guards = Vec::with_capacity(80);
        let mut distinct_peers = std::collections::HashSet::new();
        for _ in 0..80 {
            let (picked, _tuning, guard) = sched
                .select_peer(&candidates, now)
                .expect("pool of 100 peers must satisfy 80 concurrent workers");
            distinct_peers.insert(picked);
            guards.push(guard);
        }

        // Tiered pool-aware concurrency cap (`<= 8` for blazing-fast low-RTT peers, `<= 6` for
        // fast peers, `<= 3` for medium, `<= 2` for slow) + queueing-aware ranking MUST still
        // spread 80 workers across at least 27 distinct peers instead of piling all 80 onto 6!
        assert!(
            distinct_peers.len() >= 27,
            "expected >= 27 distinct peers serving 80 workers, got {}",
            distinct_peers.len()
        );
        for (idx, &id) in candidates.iter().enumerate() {
            let in_flight = sched.stats_for(id).unwrap().in_flight_requests;
            let expected_cap = if idx < 6 { 8 } else { 6 };
            assert!(
                in_flight <= expected_cap,
                "peer {id:?} exceeded tiered pool-aware cap of {expected_cap} (in_flight={in_flight})"
            );
        }
        drop(guards);
    }

    #[test]
    fn hedge_ranking_respects_request_size_for_1mib_account_ranges() {
        let sched = Arc::new(SnapPeerScheduler::new());
        let now = Instant::now();
        let low_rtt_narrow = peer(1);
        let high_bw_backup = peer(2);

        // Primary: low RTT (50ms), 3.90625 MiB/s throughput (204,800 B in 50ms), 1 request in flight.
        //   - At 512 KiB: completion = 0.05 + 2 * 0.128 = 0.306s (score = 1,673.2 KiB/s)
        //   - At 1 MiB:   completion = 0.05 + 2 * 0.256 = 0.562s (score = 1,822.1 KiB/s)
        // Backup: higher RTT (280ms), 8 MiB/s throughput (2.24 MiB in 280ms), 0 in flight.
        //   - At 512 KiB: completion = 0.28 + 0.140 = 0.420s (score = 1,219.0 KiB/s < primary)
        //   - At 1 MiB:   completion = 0.28 + 0.140 = 0.420s (score = 2,438.1 KiB/s > primary)
        for _ in 0..16 {
            sched.record_success(low_rtt_narrow, 204_800, Duration::from_millis(50), now);
            sched.record_success(high_bw_backup, 2_348_810, Duration::from_millis(280), now);
        }

        // Hold 1 in-flight request on `low_rtt_narrow` (the lingering primary request).
        let (picked, _, _primary_guard) = sched
            .select_peer(&[low_rtt_narrow], now)
            .expect("select primary");
        assert_eq!(picked, low_rtt_narrow);

        // At 512 KiB (GetStorageRanges cap), low_rtt_narrow still outranks high_bw_backup so
        // hedging MUST be skipped.
        assert!(
            sched
                .select_hedge_peer_for_bytes(
                    &[low_rtt_narrow, high_bw_backup],
                    low_rtt_narrow,
                    DEFAULT_ADAPTIVE_RESPONSE_BYTES,
                    now,
                )
                .is_none(),
            "512 KiB StorageRanges hedge should NOT pick higher-RTT peer predicted slower at 512 KiB"
        );

        // At 1 MiB (GetAccountRange cap), high_bw_backup finishes substantially faster and MUST
        // be selected as the hedge peer.
        let one_mib = 1_048_576;
        let hedge = sched.select_hedge_peer_for_bytes(
            &[low_rtt_narrow, high_bw_backup],
            low_rtt_narrow,
            one_mib,
            now,
        );
        assert_eq!(
            hedge.map(|(id, _, _, _)| id),
            Some(high_bw_backup),
            "1 MiB AccountRange hedge should select higher-bandwidth peer over lower-RTT narrow primary"
        );
    }

    #[test]
    fn early_storage_reservation_preserves_real_eligible_slots_for_accounts() {
        let sched = Arc::new(SnapPeerScheduler::new());
        let now = Instant::now();

        // Mixed degraded pool of 56 snap-capable peers:
        // - 12 banned (invalid proof)
        // - 12 cooling down (consecutive timeouts)
        // - 32 usable single-slot unproven peers
        let mut candidates = Vec::with_capacity(56);
        for i in 1u64..=56 {
            let id = peer(i);
            candidates.push(id);
            if i <= 12 {
                sched.record_invalid_proof(id, now);
            } else if i <= 24 {
                sched.record_timeout_or_empty(id, Duration::from_secs(5), now);
                sched.record_timeout_or_empty(id, Duration::from_secs(5), now);
            }
        }

        // Speculative early storage with `ReserveAtLeast(8)` MUST stop at 24 slots,
        // leaving 8 real eligible slots free for AccountRange even though 56 peers are listed!
        let mut early_guards = Vec::new();
        for _ in 0..48 {
            match sched.select_peer_with_reservation(
                &candidates,
                SnapSlotReservation::ReserveAtLeast(8),
                now,
            ) {
                Some((_, _, g)) => early_guards.push(g),
                None => break,
            }
        }
        assert_eq!(
            early_guards.len(),
            24,
            "early storage must leave 8 of the 32 real eligible slots free for accounts"
        );

        // AccountRange (no reservation) MUST immediately acquire all 8 reserved slots!
        let mut account_guards = Vec::new();
        for _ in 0..8 {
            let (_, _, g) = sched
                .select_peer(&candidates, now)
                .expect("all 8 reserved slots must remain immediately available to accounts");
            account_guards.push(g);
        }
        assert!(
            sched.select_peer(&candidates, now).is_none(),
            "all 32 usable slots are now accounted for (24 early + 8 account)"
        );

        drop(account_guards);
        drop(early_guards);

        // Single-peer loopback pool with no waiting primary caller (past any prior primary
        // priority window) must still allow 1 dispatch.
        let single = vec![peer(56)];
        let t_idle = now + PRIMARY_PRIORITY_WINDOW;
        let single_pick = sched.select_peer_with_reservation(
            &single,
            SnapSlotReservation::ReserveAtLeast(8),
            t_idle,
        );
        assert!(single_pick.is_some());

        // If a primary caller (AccountRange) is starved while early storage holds that single slot,
        // releasing the slot MUST yield to the primary caller within the priority window instead
        // of letting early storage reacquire it.
        assert!(sched.select_peer(&single, t_idle).is_none());
        drop(single_pick);
        assert!(
            sched
                .select_peer_with_reservation(
                    &single,
                    SnapSlotReservation::ReserveAtLeast(8),
                    t_idle + Duration::from_millis(20),
                )
                .is_none(),
            "early storage must yield single slot to recently starved primary caller"
        );
        let acct_pick = sched.select_peer(&single, t_idle + Duration::from_millis(50));
        assert!(acct_pick.is_some());
        drop(acct_pick);

        // Degraded multi-peer pool reduced to 1 usable slot (9 of 10 peers banned) MUST NOT
        // let early storage consume that single remaining slot.
        let mut degraded_one = Vec::with_capacity(10);
        for i in 101u64..=110 {
            let id = peer(i);
            degraded_one.push(id);
            if i < 110 {
                sched.record_invalid_proof(id, now);
            }
        }
        assert!(
            sched
                .select_peer_with_reservation(
                    &degraded_one,
                    SnapSlotReservation::ReserveAtLeast(8),
                    now,
                )
                .is_none(),
            "degraded multi-peer pool with 1 usable slot must reserve it for primary callers"
        );

        // Empty candidate snapshot (temporary disconnect) MUST still arm primary priority so a
        // reconnecting single peer is yielded to the waiting primary caller instead of early storage.
        let t_disc = t_idle + Duration::from_secs(1);
        assert!(sched.select_peer(&[], t_disc).is_none());
        assert!(
            sched
                .select_peer_with_reservation(
                    &single,
                    SnapSlotReservation::ReserveAtLeast(8),
                    t_disc + Duration::from_millis(20),
                )
                .is_none(),
            "reconnecting single peer after empty-pool primary failure must yield to primary caller"
        );
        let acct_reconnect = sched.select_peer(&single, t_disc + Duration::from_millis(50));
        assert!(acct_reconnect.is_some());
        drop(acct_reconnect);

        // Connection-level capacity partially consumed by non-Snap protocols: 10 proven peers with
        // scheduler concurrency >= 4 each, but only 1 remaining physical peer-table permit each
        // (10 real physical slots total -> ReserveAtLeast(8) must keep >= 5 free, allowing <= 5).
        let mut capped_pool = Vec::with_capacity(10);
        for i in 201u64..=210 {
            let id = peer(i);
            for _ in 0..4 {
                sched.record_success(id, 512 * 1024, Duration::from_millis(50), now);
            }
            capped_pool.push((id, 1usize));
        }
        let mut capped_early = Vec::new();
        for _ in 0..10 {
            match sched.select_peer_with_reservation_and_capacity(
                &capped_pool,
                SnapSlotReservation::ReserveAtLeast(8),
                now,
            ) {
                Some((picked, _, g)) => {
                    // Reflect the 1 consumed connection permit in the remaining physical snapshot.
                    if let Some(entry) = capped_pool.iter_mut().find(|(id, _)| *id == picked) {
                        entry.1 = entry.1.saturating_sub(1);
                    }
                    capped_early.push(g);
                }
                None => break,
            }
        }
        assert_eq!(
            capped_early.len(),
            5,
            "reservation must intersect scheduler capacity with remaining physical connection permits"
        );
        drop(capped_early);
    }

    #[test]
    fn unproven_primary_uses_size_aware_hedge_ranking() {
        let sched = Arc::new(SnapPeerScheduler::new());
        let now = Instant::now();
        let unproven_primary = peer(1);
        let proven_backup = peer(2);

        // Proven backup with 512 KiB/s throughput and 1,100 ms RTT:
        // At 512 KiB: completion = 1.1 + 1.0 = 2.1s -> score = 243.8 KiB/s.
        // Unproven primary (512 KiB/s, 300 ms RTT, 1 in flight):
        // At 512 KiB: completion = 0.3 + 2 * 1.0 = 2.3s -> score = 222.6 KiB/s.
        // Under consistent `rank_score_for_bytes(512 KiB)`, proven_backup beats unproven_primary.
        for _ in 0..16 {
            sched.record_success(proven_backup, 576_716, Duration::from_millis(1_100), now);
        }
        let (picked, _, _primary_guard) = sched
            .select_peer(&[unproven_primary], now)
            .expect("select unproven primary");
        assert_eq!(picked, unproven_primary);

        let hedge = sched.select_hedge_peer_for_bytes(
            &[unproven_primary, proven_backup],
            unproven_primary,
            DEFAULT_ADAPTIVE_RESPONSE_BYTES,
            now,
        );
        assert_eq!(
            hedge.map(|(id, _, _, _)| id),
            Some(proven_backup),
            "unproven primary must be ranked via rank_score_for_bytes(probe_bytes) consistently"
        );
    }

    #[test]
    fn pool_cap_transitions_and_hedge_physical_permit_consistency() {
        let now = Instant::now();
        let sched_cap = Arc::new(SnapPeerScheduler::new());
        let fast_id = peer(99);
        for _ in 0..8 {
            sched_cap.record_success(fast_id, 1_048_576, Duration::from_millis(20), now);
        }
        let fast = sched_cap.stats_for(fast_id).expect("fast stats");
        assert_eq!(fast.max_concurrency_for_pool(8, now), 16);
        assert_eq!(fast.max_concurrency_for_pool(9, now), 8);
        assert_eq!(fast.max_concurrency_for_pool(24, now), 8);
        // Blazing-fast low-RTT peers (>= 4 MiB/s, <= 300 ms) keep 8 pipelined slots even in large pools.
        assert_eq!(fast.max_concurrency_for_pool(25, now), 8);
        assert_eq!(fast.max_concurrency_for_pool(49, now), 8);

        // Medium and slow peers still tighten cleanly as pool size grows.
        let med_id = peer(98);
        for _ in 0..8 {
            sched_cap.record_success(med_id, 512 * 1024, Duration::from_millis(600), now);
        }
        let med = sched_cap.stats_for(med_id).expect("medium stats");
        assert_eq!(med.max_concurrency_for_pool(25, now), 3);
        assert_eq!(med.max_concurrency_for_pool(49, now), 3);

        let slow_id = peer(97);
        for _ in 0..8 {
            sched_cap.record_success(slow_id, 1_024 * 1024, Duration::from_millis(1_100), now);
        }
        let slow = sched_cap.stats_for(slow_id).expect("slow stats");
        assert_eq!(slow.max_concurrency_for_pool(25, now), 2);
        assert_eq!(slow.max_concurrency_for_pool(49, now), 2);

        // Stale fast-tier eligibility expires after 60s of inactivity.
        let stale_now = now + Duration::from_secs(61);
        assert_eq!(fast.max_concurrency_for_pool(49, stale_now), 3);

        // With 9 proven peers, pool-aware cap is 8. Even if proven peers exhaust their remaining
        // physical permits while holding in-flight Snap requests, hedge selection MUST keep
        // `proven_count == 9` (cap 8) and MUST NOT raise the backup peer's cap to 16.
        let sched = Arc::new(SnapPeerScheduler::new());
        let primary = peer(1);
        let fast_backup = peer(2);
        for _ in 0..4 {
            sched.record_success(primary, 64 * 1024, Duration::from_millis(400), now);
        }
        for i in 2u64..=9 {
            for _ in 0..8 {
                sched.record_success(peer(i), 1_048_576, Duration::from_millis(20), now);
            }
        }
        let (_, _, _p_guard) = sched.select_peer(&[primary], now).expect("primary");
        let mut b_guards = Vec::new();
        for _ in 0..8 {
            let (_, _, g) = sched.select_peer(&[fast_backup], now).expect("backup slot");
            b_guards.push(g);
        }
        let mut other_guards = Vec::new();
        for i in 3u64..=9 {
            for _ in 0..8 {
                let (_, _, g) = sched.select_peer(&[peer(i)], now).expect("other slot");
                other_guards.push(g);
            }
        }
        let mut snapshot = vec![(primary, 0usize), (fast_backup, 10usize)];
        for i in 3u64..=9 {
            snapshot.push((peer(i), 0usize));
        }
        assert!(
            sched
                .select_hedge_peer_for_bytes_with_capacity(
                    &snapshot,
                    primary,
                    DEFAULT_ADAPTIVE_RESPONSE_BYTES,
                    now,
                )
                .is_none(),
            "hedge selection must keep proven_count == 9 (cap 8) when peers hold in-flight Snap slots with 0 remaining physical permits"
        );
        drop(other_guards);
        drop(b_guards);

        // Independently verify `conn_rem == 0` dispatch rejection: `fast_backup` now has 0
        // in-flight Snap requests (strictly below its scheduler cap) and outranks `primary`, so
        // hedging MUST reject it when `conn_rem == 0` and MUST select it when `conn_rem == 1`.
        assert!(
            sched
                .select_hedge_peer_for_bytes_with_capacity(
                    &[(primary, 0usize), (fast_backup, 0usize)],
                    primary,
                    DEFAULT_ADAPTIVE_RESPONSE_BYTES,
                    now,
                )
                .is_none(),
            "hedge selection must reject a faster backup whose remaining physical permits are 0"
        );
        let hedge_ok = sched.select_hedge_peer_for_bytes_with_capacity(
            &[(primary, 0usize), (fast_backup, 1usize)],
            primary,
            DEFAULT_ADAPTIVE_RESPONSE_BYTES,
            now,
        );
        assert_eq!(
            hedge_ok.map(|(id, _, _, _)| id),
            Some(fast_backup),
            "hedge selection must pick the faster backup once a physical permit is available"
        );
    }
}
