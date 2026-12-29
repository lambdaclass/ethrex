use prometheus::{IntGauge, register_int_gauge};
use std::sync::LazyLock;

pub static METRICS_DB: LazyLock<MetricsDB> = LazyLock::new(MetricsDB::default);

#[derive(Debug, Clone)]
pub struct MetricsDB {
    instant_checked: IntGauge,
    instant_total: IntGauge,
    instant_transferred: IntGauge,
    instant_failures: IntGauge,
    instant_phase: IntGauge,
    block_cache_usage_bytes: IntGauge,
    block_cache_capacity_bytes: IntGauge,
    backfill_frontier_block: IntGauge,
}

impl Default for MetricsDB {
    fn default() -> Self {
        Self::new()
    }
}

impl MetricsDB {
    pub fn new() -> Self {
        Self {
            instant_checked: register_int_gauge!(
                "ethrex_instant_boot_checked_chunks",
                "Chunks checked and synced in this hydration pass"
            )
            .expect("register checked chunks"),
            instant_total: register_int_gauge!(
                "ethrex_instant_boot_total_chunks",
                "Required snapshot chunks"
            )
            .expect("register total chunks"),
            instant_transferred: register_int_gauge!(
                "ethrex_instant_boot_downloaded_bytes",
                "Compressed bytes accepted in this process"
            )
            .expect("register accepted bytes"),
            instant_failures: register_int_gauge!(
                "ethrex_instant_boot_failures",
                "Hydration failures in this process"
            )
            .expect("register hydration failures"),
            instant_phase: register_int_gauge!(
                "ethrex_instant_boot_phase",
                "0 disabled, 1 hydrating, 2 verifying, 3 verified awaiting restart, 4 failed"
            )
            .expect("register phase"),
            block_cache_usage_bytes: register_int_gauge!(
                "ethrex_db_block_cache_usage_bytes",
                "Bytes charged to chain history value and SST caches"
            )
            .expect("register history cache usage"),
            block_cache_capacity_bytes: register_int_gauge!(
                "ethrex_db_block_cache_capacity_bytes",
                "Combined capacity of chain history value and SST caches"
            )
            .expect("register history cache capacity"),
            backfill_frontier_block: register_int_gauge!(
                "ethrex_db_backfill_frontier_block",
                "Lowest block with full chain data on disk (history-backfill frontier)"
            )
            .expect("register backfill frontier"),
        }
    }

    pub fn set_instant_boot(&self, status: &serde_json::Value) {
        let value = |key: &str| status[key].as_i64().unwrap_or_default();
        self.instant_checked.set(value("checkedChunks"));
        self.instant_total.set(value("totalChunks"));
        self.instant_transferred.set(value("downloadedBytes"));
        self.instant_failures.set(value("failures"));
        self.instant_phase.set(match status["phase"].as_str() {
            Some("Verified") => 3,
            Some("Failed") => 4,
            Some("Verifying") => 2,
            _ => 1,
        });
    }

    pub fn set_history_cache(&self, used: u64, capacity: u64) {
        self.block_cache_usage_bytes.set(used as i64);
        self.block_cache_capacity_bytes.set(capacity as i64);
    }

    /// Set the backfill frontier (lowest block with full chain data).
    pub fn set_backfill_frontier(&self, block: u64) {
        self.backfill_frontier_block.set(block as i64);
    }
}
