use prometheus::{IntGauge, register_int_gauge};
use std::sync::LazyLock;

pub static METRICS_DB: LazyLock<MetricsDB> = LazyLock::new(MetricsDB::default);

#[derive(Debug, Clone)]
pub struct MetricsDB {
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

    pub fn set_history_cache(&self, used: u64, capacity: u64) {
        self.block_cache_usage_bytes.set(used as i64);
        self.block_cache_capacity_bytes.set(capacity as i64);
    }

    /// Set the backfill frontier (lowest block with full chain data).
    pub fn set_backfill_frontier(&self, block: u64) {
        self.backfill_frontier_block.set(block as i64);
    }
}
