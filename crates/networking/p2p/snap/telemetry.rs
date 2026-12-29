//! Honest separated Snap Sync telemetry.
//!
//! Separates all five performance buckets so shared-storage-root deduplication never
//! inflates wire slot rates:
//! 1. `network_bytes_per_sec`: actual proof-verified wire RLP payload bytes/sec.
//! 2. `unique_verified_slots_per_sec` (+ `shared_root_dedup_slots`): truly downloaded &
//!    proof-verified unique slots/sec (excluding interval overruns and shared-root fanout)
//!    vs. slots reused across accounts sharing a storage root.
//! 3. `persisted_slots_per_sec`: storage slots actually written to storage/DB.
//! 4. Stage time breakdown: `wait_peer_ms` (wall-clock coordinator wait for peers/responses),
//!    `verify_cpu_ms`, and `disk_write_ms`.
//! 5. Post-download time breakdown: `rebuild_ms` and `healing_ms` (RAII-guarded so error
//!    paths and early exits are always accounted).

use std::{
    sync::atomic::{AtomicU64, Ordering},
    time::{Duration, Instant},
};

/// Global process-wide snap sync telemetry counters.
pub static SNAP_TELEMETRY: SnapTelemetry = SnapTelemetry::new();

/// Bytes of received RLPx frames, compressed as on the wire, by what they carry.
pub static WIRE_BYTES: WireBytes = WireBytes::new();

/// What a received frame carries.
#[derive(Clone, Copy, Debug)]
#[repr(usize)]
pub enum WireKind {
    Headers,
    Accounts,
    Storage,
    Codes,
    OtherSnap,
    Transactions,
    OtherEth,
    /// Responses that came after their request was given up, such as the slower one of a hedged
    /// request.
    Discarded,
}

#[derive(Debug)]
pub struct WireBytes([AtomicU64; 8]);

impl WireBytes {
    pub const fn new() -> Self {
        Self([const { AtomicU64::new(0) }; 8])
    }

    #[inline]
    #[allow(clippy::as_conversions)] // the discriminant of a `repr(usize)` enum
    pub fn record(&self, kind: WireKind, bytes: u64) {
        if let Some(counter) = self.0.get(kind as usize) {
            counter.fetch_add(bytes, Ordering::Relaxed);
        }
    }

    /// Bytes of contract storage, and of it together with the headers, accounts and bytecodes, which are
    /// complete before it. Other traffic goes on.
    #[allow(clippy::as_conversions)] // the discriminant of a `repr(usize)` enum
    pub fn storage_and_all(&self) -> (u64, u64) {
        let get = |kind: WireKind| {
            self.0
                .get(kind as usize)
                .map_or(0, |n| n.load(Ordering::Relaxed))
        };
        let storage = get(WireKind::Storage);
        let done_before = [WireKind::Headers, WireKind::Accounts, WireKind::Codes]
            .into_iter()
            .map(get)
            .sum::<u64>();
        (storage, storage.saturating_add(done_before))
    }

    /// Totals since the start of the process, in MB.
    pub fn log(&self) {
        let [
            headers,
            accounts,
            storage,
            codes,
            other_snap,
            transactions,
            other_eth,
            discarded,
        ] = std::array::from_fn(|i| {
            self.0.get(i).map_or(0, |n| n.load(Ordering::Relaxed)) / 1_000_000
        });
        tracing::info!(
            headers,
            accounts,
            storage,
            codes,
            other_snap,
            transactions,
            other_eth,
            discarded,
            "Received MB by kind"
        );
    }
}

impl Default for WireBytes {
    fn default() -> Self {
        Self::new()
    }
}

/// RAII timer that records elapsed duration into either `rebuild_ms` or `healing_ms`
/// when dropped (covering normal completion, early returns, and error exits).
#[must_use = "dropping this guard immediately records the phase duration"]
pub struct PhaseTimerGuard<'a> {
    telemetry: &'a SnapTelemetry,
    kind: PhaseTimerKind,
    started: Instant,
}

#[derive(Clone, Copy)]
enum PhaseTimerKind {
    Rebuild,
    Healing,
}

impl Drop for PhaseTimerGuard<'_> {
    fn drop(&mut self) {
        let elapsed = self.started.elapsed();
        match self.kind {
            PhaseTimerKind::Rebuild => self.telemetry.record_rebuild(elapsed),
            PhaseTimerKind::Healing => self.telemetry.record_healing(elapsed),
        }
    }
}

/// Lock-free atomic telemetry counters for Snap Sync.
///
/// Durations are accumulated internally in microseconds so thousands of sub-millisecond
/// verification or write batches never truncate to zero.
#[derive(Debug)]
pub struct SnapTelemetry {
    pub verified_network_bytes: AtomicU64,
    pub unique_verified_slots: AtomicU64,
    pub shared_root_dedup_slots: AtomicU64,
    pub persisted_slots: AtomicU64,
    wait_peer_us: AtomicU64,
    verify_cpu_us: AtomicU64,
    disk_write_us: AtomicU64,
    rebuild_us: AtomicU64,
    healing_us: AtomicU64,
    pub hedges_triggered: AtomicU64,
    pub hedges_won: AtomicU64,
}

impl Default for SnapTelemetry {
    fn default() -> Self {
        Self::new()
    }
}

impl SnapTelemetry {
    pub const fn new() -> Self {
        Self {
            verified_network_bytes: AtomicU64::new(0),
            unique_verified_slots: AtomicU64::new(0),
            shared_root_dedup_slots: AtomicU64::new(0),
            persisted_slots: AtomicU64::new(0),
            wait_peer_us: AtomicU64::new(0),
            verify_cpu_us: AtomicU64::new(0),
            disk_write_us: AtomicU64::new(0),
            rebuild_us: AtomicU64::new(0),
            healing_us: AtomicU64::new(0),
            hedges_triggered: AtomicU64::new(0),
            hedges_won: AtomicU64::new(0),
        }
    }

    #[inline]
    pub fn record_verified_network_bytes(&self, bytes: u64) {
        if bytes > 0 {
            self.verified_network_bytes
                .fetch_add(bytes, Ordering::Relaxed);
        }
    }

    /// Record a proof-verified storage batch for a single unique storage root owned by
    /// `owner_count` accounts.
    ///
    /// - `unique_slots` increments `unique_verified_slots` (never inflated by `owner_count`).
    /// - `(owner_count.saturating_sub(1)) * unique_slots` increments `shared_root_dedup_slots`.
    /// - `verified_wire_bytes` increments `verified_network_bytes`.
    #[inline]
    pub fn record_storage_batch_verified(
        &self,
        unique_slots: usize,
        owner_count: usize,
        verified_wire_bytes: u64,
    ) {
        let unique = u64::try_from(unique_slots).unwrap_or(u64::MAX);
        if unique > 0 {
            self.unique_verified_slots
                .fetch_add(unique, Ordering::Relaxed);
            let dedup = u64::try_from(owner_count.saturating_sub(1))
                .unwrap_or(u64::MAX)
                .saturating_mul(unique);
            if dedup > 0 {
                self.shared_root_dedup_slots
                    .fetch_add(dedup, Ordering::Relaxed);
            }
        }
        self.record_verified_network_bytes(verified_wire_bytes);
    }

    #[inline]
    pub fn record_shared_root_cache_hit(&self, owner_count: usize, slots_per_owner: usize) {
        let dedup = u64::try_from(owner_count)
            .unwrap_or(u64::MAX)
            .saturating_mul(u64::try_from(slots_per_owner).unwrap_or(u64::MAX));
        if dedup > 0 {
            self.shared_root_dedup_slots
                .fetch_add(dedup, Ordering::Relaxed);
        }
    }

    #[inline]
    pub fn record_persisted_slots(&self, slots: u64) {
        if slots > 0 {
            self.persisted_slots.fetch_add(slots, Ordering::Relaxed);
        }
    }

    #[inline]
    pub fn record_wait_peer(&self, duration: Duration) {
        let us = u64::try_from(duration.as_micros()).unwrap_or(u64::MAX);
        if us > 0 {
            self.wait_peer_us.fetch_add(us, Ordering::Relaxed);
        }
    }

    #[inline]
    pub fn record_verify_cpu(&self, duration: Duration) {
        let us = u64::try_from(duration.as_micros()).unwrap_or(u64::MAX);
        if us > 0 {
            self.verify_cpu_us.fetch_add(us, Ordering::Relaxed);
        }
    }

    #[inline]
    pub fn record_disk_write(&self, duration: Duration) {
        let us = u64::try_from(duration.as_micros()).unwrap_or(u64::MAX);
        if us > 0 {
            self.disk_write_us.fetch_add(us, Ordering::Relaxed);
        }
    }

    #[inline]
    pub fn record_rebuild(&self, duration: Duration) {
        let us = u64::try_from(duration.as_micros()).unwrap_or(u64::MAX);
        if us > 0 {
            self.rebuild_us.fetch_add(us, Ordering::Relaxed);
        }
    }

    #[inline]
    pub fn record_healing(&self, duration: Duration) {
        let us = u64::try_from(duration.as_micros()).unwrap_or(u64::MAX);
        if us > 0 {
            self.healing_us.fetch_add(us, Ordering::Relaxed);
        }
    }

    /// Start an RAII guard that records elapsed rebuild time on drop (even on errors).
    pub fn time_rebuild(&self) -> PhaseTimerGuard<'_> {
        PhaseTimerGuard {
            telemetry: self,
            kind: PhaseTimerKind::Rebuild,
            started: Instant::now(),
        }
    }

    /// Start an RAII guard that records elapsed healing time on drop (even on errors).
    pub fn time_healing(&self) -> PhaseTimerGuard<'_> {
        PhaseTimerGuard {
            telemetry: self,
            kind: PhaseTimerKind::Healing,
            started: Instant::now(),
        }
    }

    #[inline]
    pub fn record_hedge_triggered(&self) {
        self.hedges_triggered.fetch_add(1, Ordering::Relaxed);
    }

    #[inline]
    pub fn record_hedge_won(&self) {
        self.hedges_won.fetch_add(1, Ordering::Relaxed);
    }

    /// Capture a consistent point-in-time snapshot of all counters.
    pub fn snapshot(&self) -> SnapTelemetrySnapshot {
        SnapTelemetrySnapshot {
            verified_network_bytes: self.verified_network_bytes.load(Ordering::Relaxed),
            unique_verified_slots: self.unique_verified_slots.load(Ordering::Relaxed),
            shared_root_dedup_slots: self.shared_root_dedup_slots.load(Ordering::Relaxed),
            persisted_slots: self.persisted_slots.load(Ordering::Relaxed),
            wait_peer_ms: self.wait_peer_us.load(Ordering::Relaxed) / 1_000,
            verify_cpu_ms: self.verify_cpu_us.load(Ordering::Relaxed) / 1_000,
            disk_write_ms: self.disk_write_us.load(Ordering::Relaxed) / 1_000,
            rebuild_ms: self.rebuild_us.load(Ordering::Relaxed) / 1_000,
            healing_ms: self.healing_us.load(Ordering::Relaxed) / 1_000,
            hedges_triggered: self.hedges_triggered.load(Ordering::Relaxed),
            hedges_won: self.hedges_won.load(Ordering::Relaxed),
        }
    }
}

/// Cumulative snapshot of [`SnapTelemetry`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SnapTelemetrySnapshot {
    pub verified_network_bytes: u64,
    pub unique_verified_slots: u64,
    pub shared_root_dedup_slots: u64,
    pub persisted_slots: u64,
    pub wait_peer_ms: u64,
    pub verify_cpu_ms: u64,
    pub disk_write_ms: u64,
    pub rebuild_ms: u64,
    pub healing_ms: u64,
    pub hedges_triggered: u64,
    pub hedges_won: u64,
}

/// Interval rates + delta counters computed between two snapshots.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SnapTelemetryReport {
    pub network_bytes_per_sec: u64,
    pub unique_verified_slots_per_sec: u64,
    pub persisted_slots_per_sec: u64,
    pub shared_root_dedup_slots: u64,
    pub wait_peer_ms: u64,
    pub verify_cpu_ms: u64,
    pub disk_write_ms: u64,
    pub rebuild_ms: u64,
    pub healing_ms: u64,
    pub hedges_triggered: u64,
    pub hedges_won: u64,
}

impl SnapTelemetrySnapshot {
    /// Compute interval throughput rates and delta counters since `earlier` over `elapsed`.
    #[allow(clippy::as_conversions)] // f64 throughput rate conversion for diagnostic telemetry
    pub fn report_since(&self, earlier: &Self, elapsed: Duration) -> SnapTelemetryReport {
        let secs = elapsed.as_secs_f64();
        let rate = |delta: u64| -> u64 {
            if secs > 0.0 {
                (delta as f64 / secs) as u64
            } else {
                0
            }
        };

        SnapTelemetryReport {
            network_bytes_per_sec: rate(
                self.verified_network_bytes
                    .saturating_sub(earlier.verified_network_bytes),
            ),
            unique_verified_slots_per_sec: rate(
                self.unique_verified_slots
                    .saturating_sub(earlier.unique_verified_slots),
            ),
            persisted_slots_per_sec: rate(
                self.persisted_slots.saturating_sub(earlier.persisted_slots),
            ),
            shared_root_dedup_slots: self
                .shared_root_dedup_slots
                .saturating_sub(earlier.shared_root_dedup_slots),
            wait_peer_ms: self.wait_peer_ms.saturating_sub(earlier.wait_peer_ms),
            verify_cpu_ms: self.verify_cpu_ms.saturating_sub(earlier.verify_cpu_ms),
            disk_write_ms: self.disk_write_ms.saturating_sub(earlier.disk_write_ms),
            rebuild_ms: self.rebuild_ms.saturating_sub(earlier.rebuild_ms),
            healing_ms: self.healing_ms.saturating_sub(earlier.healing_ms),
            hedges_triggered: self
                .hedges_triggered
                .saturating_sub(earlier.hedges_triggered),
            hedges_won: self.hedges_won.saturating_sub(earlier.hedges_won),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shared_storage_root_dedup_never_inflates_unique_verified_slots() {
        let telemetry = SnapTelemetry::new();
        let start = telemetry.snapshot();

        // One unique storage root with 1_000 slots shared by 50 identical proxy accounts.
        // Wire download verified 1_000 unique slots (~64 KiB); 49_000 slots are dedup reuse;
        // DB persisted all 50_000 account-scoped slots.
        telemetry.record_storage_batch_verified(1_000, 50, 64 * 1024);
        telemetry.record_persisted_slots(50_000);

        // Plus one single-owner contract with 2_000 unique slots (~128 KiB).
        telemetry.record_storage_batch_verified(2_000, 1, 128 * 1024);
        telemetry.record_persisted_slots(2_000);

        telemetry.record_wait_peer(Duration::from_millis(120));
        telemetry.record_verify_cpu(Duration::from_micros(45_600));
        telemetry.record_disk_write(Duration::from_millis(80));
        telemetry.record_rebuild(Duration::from_millis(250));
        telemetry.record_healing(Duration::from_millis(90));

        let end = telemetry.snapshot();
        assert_eq!(end.unique_verified_slots, 3_000);
        assert_eq!(end.shared_root_dedup_slots, 49_000);
        assert_eq!(end.persisted_slots, 52_000);
        assert_eq!(end.verified_network_bytes, 192 * 1024);
        assert_eq!(end.wait_peer_ms, 120);
        assert_eq!(end.verify_cpu_ms, 45);
        assert_eq!(end.disk_write_ms, 80);
        assert_eq!(end.rebuild_ms, 250);
        assert_eq!(end.healing_ms, 90);

        let report = end.report_since(&start, Duration::from_secs(2));
        assert_eq!(report.unique_verified_slots_per_sec, 1_500);
        assert_eq!(report.persisted_slots_per_sec, 26_000);
        assert_eq!(report.network_bytes_per_sec, 96 * 1024);
        assert_eq!(report.shared_root_dedup_slots, 49_000);
        assert_eq!(report.wait_peer_ms, 120);
        assert_eq!(report.verify_cpu_ms, 45);
        assert_eq!(report.disk_write_ms, 80);
        assert_eq!(report.rebuild_ms, 250);
        assert_eq!(report.healing_ms, 90);
    }

    #[test]
    fn sub_millisecond_durations_accumulate_without_truncation_loss() {
        let telemetry = SnapTelemetry::new();
        for _ in 0..100 {
            telemetry.record_verify_cpu(Duration::from_micros(250));
        }
        let snap = telemetry.snapshot();
        assert_eq!(snap.verify_cpu_ms, 25);
    }

    #[test]
    fn phase_timer_guards_record_on_early_exit() {
        let telemetry = SnapTelemetry::new();
        {
            let _g = telemetry.time_rebuild();
            std::thread::sleep(Duration::from_millis(3));
        }
        {
            let _g = telemetry.time_healing();
            std::thread::sleep(Duration::from_millis(3));
        }
        let snap = telemetry.snapshot();
        assert!(snap.rebuild_ms >= 2);
        assert!(snap.healing_ms >= 2);
    }
}
