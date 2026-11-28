use std::fmt;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

/// What the block warmer and execution did with one block, printed as one metrics line.
/// Every counter is an atomic add, so warming workers and execution count without waiting on
/// each other.
#[derive(Default)]
pub struct WarmerStats {
    /// Units that ran at least one discovery pass.
    pub(super) discovery_units: AtomicU64,
    /// Discovery passes run, over all units.
    pub(super) discovery_rounds: AtomicU64,
    /// Storage slots discovery rounds fetched, counted as they are taken from the block's
    /// budget, before dropping those another unit cached in the meantime.
    pub(super) discovered_slots: AtomicU64,
    /// Accounts discovery rounds fetched.
    pub(super) discovered_accounts: AtomicU64,
    /// Codes discovery rounds fetched, for missed codes and lengths and for fetched accounts.
    pub(super) discovered_codes: AtomicU64,
    /// Time discovery rounds spent fetching, summed over units. Units fetch at the same time,
    /// so this can exceed the block's own time.
    pub(super) discovery_io_nanos: AtomicU64,
    /// Whether discovery used up the block's slot budget.
    pub(super) slots_budget_exhausted: AtomicBool,
    /// Discovery passes that waited for other units' passes to end, to keep the gas of the
    /// passes running at once within the block's gas limit.
    pub(super) gas_cap_waits: AtomicU64,
    /// Warming units and I/O jobs that panicked. Their keys stay cold and execution reads them
    /// itself.
    pub(super) warm_panics: AtomicU64,
    /// Whether warming took the store for cold when the block's warming started, which turns
    /// discovery on for every unit.
    pub(super) store_cold: AtomicBool,
    /// Read times the block's warming fetches fed to the cold-store gauge, and how many of them
    /// were long enough to count as disk reads.
    pub(super) read_samples: AtomicU64,
    pub(super) slow_read_samples: AtomicU64,
    /// Units that started discovering up front for a heavy contract call.
    pub(super) tier1_candidates: AtomicU64,
    /// Units handed to discovery after their direct run waited on the disk for too many slots.
    pub(super) tier2_handoffs: AtomicU64,
    /// Transactions read ahead while execution ran them.
    pub(super) tier3_inflight_started: AtomicU64,
    /// Storage reads of a transaction being read ahead that execution still found missing
    /// from the cache once its read-ahead had started. Shared with the observer that counts
    /// execution's misses.
    pub(super) late_misses_after_tier3: Arc<AtomicU64>,
    /// Transactions execution took the warmed result of.
    reused: AtomicU64,
    /// Transactions with a warmed result that read something execution has changed, so
    /// execution ran them itself.
    rejected: AtomicU64,
    /// Transactions execution reached before the warmer left a result for them.
    missing: AtomicU64,
    reused_gas: AtomicU64,
    rejected_gas: AtomicU64,
    missing_gas: AtomicU64,
}

/// What execution did with a transaction's warmed result.
pub(crate) enum WarmedOutcome {
    Reused,
    Rejected,
    Missing,
}

impl WarmerStats {
    /// Counts a transaction execution handled as `outcome`, with the gas it used.
    pub(crate) fn count_execution(&self, outcome: WarmedOutcome, gas_used: u64) {
        let (count, gas) = match outcome {
            WarmedOutcome::Reused => (&self.reused, &self.reused_gas),
            WarmedOutcome::Rejected => (&self.rejected, &self.rejected_gas),
            WarmedOutcome::Missing => (&self.missing, &self.missing_gas),
        };
        count.fetch_add(1, Ordering::Relaxed);
        gas.fetch_add(gas_used, Ordering::Relaxed);
    }
}

/// The share of recent warming reads that went to the disk, in parts per million, as the
/// line is written at the end of the block.
#[cfg(feature = "rayon")]
fn disk_read_share_ppm() -> u64 {
    super::io::disk_read_share_ppm()
}

#[cfg(not(feature = "rayon"))]
fn disk_read_share_ppm() -> u64 {
    0
}

/// Space-separated `key=value` pairs.
impl fmt::Display for WarmerStats {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let load = |counter: &AtomicU64| counter.load(Ordering::Relaxed);
        let io_ms =
            std::time::Duration::from_nanos(load(&self.discovery_io_nanos)).as_secs_f64() * 1000.0;
        write!(
            f,
            "discovery_units={} discovery_rounds={} discovered_slots={} discovered_accounts={} \
             discovered_codes={} discovery_io_ms={io_ms:.2} slots_budget_exhausted={} \
             gas_cap_waits={} warm_panics={} tier1_candidates={} tier2_handoffs={} \
             tier3_inflight_started={} late_misses_after_tier3={} reused={} rejected={} \
             missing={} reused_gas={} rejected_gas={} missing_gas={} \
             disk_read_share_ppm={} store_cold={} read_samples={} slow_read_samples={}",
            load(&self.discovery_units),
            load(&self.discovery_rounds),
            load(&self.discovered_slots),
            load(&self.discovered_accounts),
            load(&self.discovered_codes),
            u8::from(self.slots_budget_exhausted.load(Ordering::Relaxed)),
            load(&self.gas_cap_waits),
            load(&self.warm_panics),
            load(&self.tier1_candidates),
            load(&self.tier2_handoffs),
            load(&self.tier3_inflight_started),
            self.late_misses_after_tier3.load(Ordering::Relaxed),
            load(&self.reused),
            load(&self.rejected),
            load(&self.missing),
            load(&self.reused_gas),
            load(&self.rejected_gas),
            load(&self.missing_gas),
            disk_read_share_ppm(),
            u8::from(self.store_cold.load(Ordering::Relaxed)),
            load(&self.read_samples),
            load(&self.slow_read_samples),
        )
    }
}
