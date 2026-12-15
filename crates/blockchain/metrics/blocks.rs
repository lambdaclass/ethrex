use prometheus::Histogram;
use prometheus::HistogramOpts;
use prometheus::HistogramVec;
use prometheus::core::Collector;
use prometheus::{Encoder, Gauge, IntGauge, Registry, TextEncoder};
use std::sync::LazyLock;
use std::sync::atomic::{Ordering, fence};
use std::time::Instant;

use crate::{GasTier, ImportSource, MetricsError, RestartWindow};

pub static METRICS_BLOCKS: LazyLock<MetricsBlocks> = LazyLock::new(MetricsBlocks::default);

/// Pre-resolved lock-free child handles for one `ImportSource` slice of `block_phase_ms`.
#[derive(Debug, Clone)]
struct PhaseHandles {
    setup: Histogram,
    validate: Histogram,
    exec: Histogram,
    merkle_drain: Histogram,
    store: Histogram,
    total: Histogram,
}

impl PhaseHandles {
    fn resolve(vec: &HistogramVec, source: ImportSource) -> Self {
        let s = source.as_str();
        Self {
            setup: vec.with_label_values(&[s, "setup"]),
            validate: vec.with_label_values(&[s, "validate"]),
            exec: vec.with_label_values(&[s, "exec"]),
            merkle_drain: vec.with_label_values(&[s, "merkle_drain"]),
            store: vec.with_label_values(&[s, "store"]),
            total: vec.with_label_values(&[s, "total"]),
        }
    }
}

/// Pre-resolved lock-free child handles for one `ImportSource` slice of
/// `block_total_by_gas_tier_ms`.
#[derive(Debug, Clone)]
struct GasTierHandles {
    lt_15m: Histogram,
    from_15m_to_25m: Histogram,
    from_25m_to_35m: Histogram,
    ge_35m: Histogram,
}

impl GasTierHandles {
    fn resolve(vec: &HistogramVec, source: ImportSource) -> Self {
        let s = source.as_str();
        Self {
            lt_15m: vec.with_label_values(&[s, GasTier::Lt15M.as_str()]),
            from_15m_to_25m: vec.with_label_values(&[s, GasTier::From15MTo25M.as_str()]),
            from_25m_to_35m: vec.with_label_values(&[s, GasTier::From25MTo35M.as_str()]),
            ge_35m: vec.with_label_values(&[s, GasTier::Ge35M.as_str()]),
        }
    }
}

#[derive(Debug, Clone)]
pub struct MetricsBlocks {
    gas_limit: Gauge,
    /// Keeps track of the block number of the last processed block
    block_number: IntGauge,
    gigagas: Gauge,
    gigagas_histogram: Histogram,
    gigagas_block_building: Gauge,
    block_building_ms: IntGauge,
    block_building_base_fee: IntGauge,
    gas_used: Gauge,
    transaction_count: IntGauge,
    execution_ms: Gauge,
    merkle_ms: Gauge,
    store_ms: Gauge,
    /// Keeps track of the head block number
    head_height: IntGauge,
    // Pipeline-specific metrics
    /// Initial pre-execution block validation time on the executor (header, tx types, body,
    /// and BAL size check), in milliseconds
    validate_ms: Gauge,
    /// Time spent on merkle operations concurrent with execution
    merkle_concurrent_ms: Gauge,
    /// Time spent draining merkle queue after execution completes
    merkle_drain_ms: Gauge,
    /// Percentage of merkle work done concurrently with execution
    merkle_overlap_pct: Gauge,
    /// Total warmer thread execution time in milliseconds
    warmer_ms: Gauge,
    /// Warmer finished early (positive) or late (negative) relative to exec, in ms
    warmer_early_ms: Gauge,
    /// Per-block duration of each import phase (`setup`, `validate` [executor initial
    /// pre-execution validation: header, tx types, body, and BAL size check], `exec`,
    /// `merkle_drain`, `store`, `total`) sliced by import source (`new_payload` vs
    /// `pipeline`), in ms. Recorded for completed imports only, so all phase/tier/backlog
    /// series share one population.
    block_phase_ms: HistogramVec,
    phases_new_payload: PhaseHandles,
    phases_pipeline: PhaseHandles,
    /// Total completed block import duration sliced by import source and coarse gas-used tier,
    /// in ms.
    block_total_by_gas_tier_ms: HistogramVec,
    gas_tiers_new_payload: GasTierHandles,
    gas_tiers_pipeline: GasTierHandles,
    /// End-to-end Auth-RPC `engine_newPayload*` latency from authenticated Auth-RPC ingress
    /// (body-budget layer entry, before body read) through completed HTTP response
    /// construction, sliced by restart window captured at ingress, in ms.
    newpayload_ingress_to_response_ms: HistogramVec,
    // Pre-resolved child handles of `newpayload_ingress_to_response_ms` (lock-free hot path).
    ingress_cold_0_5m: Histogram,
    ingress_warming_5_15m: Histogram,
    ingress_warm_15m_plus: Histogram,
    /// Time an admitted `engine_newPayload` request spent from Auth-RPC HTTP ingress until
    /// block executor channel handoff (body read, JSON parse, tx decode, header lookup), in ms.
    newpayload_pre_enqueue_ms: Histogram,
    /// Time an engine payload waited on the block executor channel before dequeue, in ms.
    newpayload_queue_wait_ms: Histogram,
    /// Block persist jobs submitted (awaiting bounded-channel admission, queued, or running
    /// in the background) when a completed block's import started, sliced by import source
    /// (`new_payload` vs `pipeline`).
    persist_backlog_at_block_start: HistogramVec,
    persist_backlog_new_payload: Histogram,
    persist_backlog_pipeline: Histogram,
    /// Duration of each completed background persist worker block job, in ms.
    persist_block_ms: Histogram,
    /// Time a block persist job waited from submission (including any bounded-channel
    /// admission backpressure) until worker pickup, in ms.
    persist_queue_wait_ms: Histogram,
    /// Time readers blocked waiting for an in-flight trie diff-layer to install, in ms.
    persist_trie_root_wait_ms: Histogram,
    /// How long the background persist worker spent on its most recent block, in ms.
    persist_last_block_ms: Gauge,
}

/// Millisecond buckets fine enough to separate a 25 ms block from a 40 ms one, and wide
/// enough to place multi-second outliers.
fn ms_buckets() -> Vec<f64> {
    vec![
        0.5, 1.0, 2.0, 3.0, 5.0, 7.5, 10.0, 15.0, 20.0, 25.0, 30.0, 35.0, 40.0, 50.0, 60.0, 75.0,
        100.0, 125.0, 150.0, 200.0, 250.0, 300.0, 400.0, 500.0, 750.0, 1000.0, 2000.0, 5000.0,
    ]
}

impl Default for MetricsBlocks {
    fn default() -> Self {
        Self::new()
    }
}

impl MetricsBlocks {
    pub fn new() -> Self {
        let _ = crate::init_boot_instant();

        let block_phase_ms = HistogramVec::new(
            HistogramOpts::new(
                "block_phase_ms",
                "Per-block duration of each completed block import phase (setup, initial executor validate, exec, merkle_drain, store [post-exec/merkle finalization including remaining warmer join, witness generation, BAL encoding, and block storage], total) in milliseconds",
            )
            .buckets(ms_buckets()),
            &["source", "phase"],
        )
        .expect("Failed to create block_phase_ms metric");
        let phases_new_payload = PhaseHandles::resolve(&block_phase_ms, ImportSource::NewPayload);
        let phases_pipeline = PhaseHandles::resolve(&block_phase_ms, ImportSource::Pipeline);

        let block_total_by_gas_tier_ms = HistogramVec::new(
            HistogramOpts::new(
                "block_total_by_gas_tier_ms",
                "Total completed block import duration sliced by source and gas-used tier, in milliseconds",
            )
            .buckets(ms_buckets()),
            &["source", "gas_tier"],
        )
        .expect("Failed to create block_total_by_gas_tier_ms metric");
        let gas_tiers_new_payload =
            GasTierHandles::resolve(&block_total_by_gas_tier_ms, ImportSource::NewPayload);
        let gas_tiers_pipeline =
            GasTierHandles::resolve(&block_total_by_gas_tier_ms, ImportSource::Pipeline);

        let newpayload_ingress_to_response_ms = HistogramVec::new(
            HistogramOpts::new(
                "newpayload_ingress_to_response_ms",
                "End-to-end Auth-RPC engine_newPayload latency from authenticated Auth-RPC ingress (before body read) to response, sliced by ingress restart window, in milliseconds",
            )
            .buckets(ms_buckets()),
            &["window"],
        )
        .expect("Failed to create newpayload_ingress_to_response_ms metric");
        let ingress_cold_0_5m = newpayload_ingress_to_response_ms
            .with_label_values(&[RestartWindow::Cold0To5m.as_str()]);
        let ingress_warming_5_15m = newpayload_ingress_to_response_ms
            .with_label_values(&[RestartWindow::Warming5To15m.as_str()]);
        let ingress_warm_15m_plus = newpayload_ingress_to_response_ms
            .with_label_values(&[RestartWindow::Warm15mPlus.as_str()]);

        let persist_backlog_at_block_start = HistogramVec::new(
            HistogramOpts::new(
                "persist_backlog_at_block_start",
                "Block persist jobs submitted (awaiting channel admission, queued, or running) when a completed block's import started",
            )
            .buckets(vec![0.0, 1.0, 2.0, 3.0, 4.0, 6.0, 8.0, 16.0, 32.0]),
            &["source"],
        )
        .expect("Failed to create persist_backlog_at_block_start metric");
        let persist_backlog_new_payload =
            persist_backlog_at_block_start.with_label_values(&[ImportSource::NewPayload.as_str()]);
        let persist_backlog_pipeline =
            persist_backlog_at_block_start.with_label_values(&[ImportSource::Pipeline.as_str()]);

        MetricsBlocks {
            gas_limit: Gauge::new(
                "gas_limit",
                "Keeps track of the percentage of gas limit used by the last processed block",
            )
            .expect("Failed to create gas_limit metric"),
            block_number: IntGauge::new(
                "block_number",
                "Keeps track of the block number for the last processed block",
            )
            .expect("Failed to create block_number metric"),
            gigagas: Gauge::new(
                "gigagas",
                "Keeps track of the block execution throughput through gigagas/s",
            )
            .expect("Failed to create gigagas metric"),
            gigagas_histogram: Histogram::with_opts(
                HistogramOpts::new(
                    "gigagas_histogram",
                    "Histogram of the block execution throughput through gigagas/s",
                )
                .buckets({
                    let mut buckets = vec![0.0];
                    // 0.0 is added separately; next 5 buckets cover 0.03 to 0.15 Ggas (30 Mgas resolution)
                    buckets.extend(prometheus::linear_buckets(0.03, 0.03, 5).expect("Invalid bucket params"));
                    // 0.16 to 1.5 Ggas (10 Mgas resolution) -- 0.15 is covered by the previous bucket range
                    buckets.extend(prometheus::linear_buckets(0.16, 0.01, 135).expect("Invalid bucket params"));
                    // 1.6 to 2.0 Ggas (100 Mgas resolution)
                    buckets.extend(prometheus::linear_buckets(1.6, 0.1, 5).expect("Invalid bucket params"));
                    // High values
                    buckets.extend(vec![2.5, 3.0, 4.0, 5.0, 10.0, 20.0]);
                    buckets
                }),
            )
            .expect("Failed to create gigagas_histogram metric"),
            gigagas_block_building: Gauge::new(
                "gigagas_block_building",
                "Keeps track of the block building throughput through gigagas/s",
            )
            .expect("Failed to create gigagas_block_building metric"),
            block_building_ms: IntGauge::new(
                "block_building_ms",
                "Keeps track of the block building throughput through miliseconds",
            )
            .expect("Failed to create block_building_ms metric"),
            block_building_base_fee: IntGauge::new(
                "block_building_base_fee",
                "Keeps track of the block building base fee",
            )
            .expect("Failed to create block_building_base_fee metric"),
            gas_used: Gauge::new(
                "gas_used",
                "Keeps track of the gas used in the last processed block",
            )
            .expect("Failed to create gas_used metric"),
            head_height: IntGauge::new(
                "head_height",
                "Keeps track of the block number for the head of the chain",
            )
            .expect("Failed to create head_height metric"),
            execution_ms: Gauge::new(
                "execution_ms",
                "Keeps track of the execution time spent in block execution in miliseconds",
            )
            .expect("Failed to create execution_ms metric"),
            merkle_ms: Gauge::new(
                "merkle_ms",
                "Keeps track of the execution time spent in block merkelization in miliseconds",
            )
            .expect("Failed to create merkle_ms metric"),
            store_ms: Gauge::new(
                "store_ms",
                "Post-exec/merkle block finalization time (remaining warmer join, witness generation, BAL encoding, and block storage) in milliseconds",
            )
            .expect("Failed to create store_ms metric"),
            transaction_count: IntGauge::new(
                "transaction_count",
                "Keeps track of transaction count in a block",
            )
            .expect("Failed to create transaction_count metric"),
            validate_ms: Gauge::new(
                "validate_ms",
                "Initial pre-execution block validation time on the executor (header, tx types, body, and BAL size check) in milliseconds",
            )
            .expect("Failed to create validate_ms metric"),
            merkle_concurrent_ms: Gauge::new(
                "merkle_concurrent_ms",
                "Wall-clock overlap between the merkleizer thread lifetime and VM execution in milliseconds (includes waiting for streamed updates)",
            )
            .expect("Failed to create merkle_concurrent_ms metric"),
            merkle_drain_ms: Gauge::new(
                "merkle_drain_ms",
                "Time spent draining merkle queue after execution completes in milliseconds",
            )
            .expect("Failed to create merkle_drain_ms metric"),
            merkle_overlap_pct: Gauge::new(
                "merkle_overlap_pct",
                "Percentage of merkleizer wall-clock lifetime overlapping VM execution (includes waiting for streamed updates)",
            )
            .expect("Failed to create merkle_overlap_pct metric"),
            warmer_ms: Gauge::new(
                "warmer_ms",
                "Total warmer thread execution time in milliseconds",
            )
            .expect("Failed to create warmer_ms metric"),
            warmer_early_ms: Gauge::new(
                "warmer_early_ms",
                "Warmer finished early (positive) or late (negative) relative to exec in milliseconds",
            )
            .expect("Failed to create warmer_early_ms metric"),
            block_phase_ms,
            phases_new_payload,
            phases_pipeline,
            block_total_by_gas_tier_ms,
            gas_tiers_new_payload,
            gas_tiers_pipeline,
            newpayload_ingress_to_response_ms,
            ingress_cold_0_5m,
            ingress_warming_5_15m,
            ingress_warm_15m_plus,
            newpayload_pre_enqueue_ms: Histogram::with_opts(
                HistogramOpts::new(
                    "newpayload_pre_enqueue_ms",
                    "Time an admitted engine payload spent from Auth-RPC HTTP ingress until block executor handoff, in milliseconds",
                )
                .buckets(ms_buckets()),
            )
            .expect("Failed to create newpayload_pre_enqueue_ms metric"),
            newpayload_queue_wait_ms: Histogram::with_opts(
                HistogramOpts::new(
                    "newpayload_queue_wait_ms",
                    "Time an engine payload waited for the block executor before dequeue, in milliseconds",
                )
                .buckets(ms_buckets()),
            )
            .expect("Failed to create newpayload_queue_wait_ms metric"),
            persist_backlog_at_block_start,
            persist_backlog_new_payload,
            persist_backlog_pipeline,
            persist_block_ms: Histogram::with_opts(
                HistogramOpts::new(
                    "persist_block_ms",
                    "Duration of each completed background persist worker block job, in milliseconds",
                )
                .buckets(ms_buckets()),
            )
            .expect("Failed to create persist_block_ms metric"),
            persist_queue_wait_ms: Histogram::with_opts(
                HistogramOpts::new(
                    "persist_queue_wait_ms",
                    "Time a block persist job waited from submission (including bounded-channel backpressure) until worker pickup, in milliseconds",
                )
                .buckets(ms_buckets()),
            )
            .expect("Failed to create persist_queue_wait_ms metric"),
            persist_trie_root_wait_ms: Histogram::with_opts(
                HistogramOpts::new(
                    "persist_trie_root_wait_ms",
                    "Time readers blocked waiting for an in-flight trie diff-layer to install, in milliseconds",
                )
                .buckets(ms_buckets()),
            )
            .expect("Failed to create persist_trie_root_wait_ms metric"),
            persist_last_block_ms: Gauge::new(
                "persist_last_block_ms",
                "How long the background persist worker spent on its most recent block, in milliseconds",
            )
            .expect("Failed to create persist_last_block_ms metric"),
        }
    }

    /// Records one completed block import's phases, in ms (lock-free atomic observations).
    #[inline]
    #[allow(clippy::too_many_arguments)]
    pub fn observe_block_phases(
        &self,
        source: ImportSource,
        setup_ms: f64,
        validate_ms: f64,
        exec_ms: f64,
        merkle_drain_ms: f64,
        store_ms: f64,
        total_ms: f64,
    ) {
        let handles = match source {
            ImportSource::NewPayload => &self.phases_new_payload,
            ImportSource::Pipeline => &self.phases_pipeline,
        };
        handles.setup.observe(setup_ms);
        handles.validate.observe(validate_ms);
        handles.exec.observe(exec_ms);
        handles.merkle_drain.observe(merkle_drain_ms);
        handles.store.observe(store_ms);
        handles.total.observe(total_ms);
    }

    /// Records a completed block's total import duration under its source and coarse gas tier,
    /// in ms.
    #[inline]
    pub fn observe_block_total_by_gas_tier_ms(
        &self,
        source: ImportSource,
        gas_used: u64,
        total_ms: f64,
    ) {
        let handles = match source {
            ImportSource::NewPayload => &self.gas_tiers_new_payload,
            ImportSource::Pipeline => &self.gas_tiers_pipeline,
        };
        match GasTier::from_gas_used(gas_used) {
            GasTier::Lt15M => handles.lt_15m.observe(total_ms),
            GasTier::From15MTo25M => handles.from_15m_to_25m.observe(total_ms),
            GasTier::From25MTo35M => handles.from_25m_to_35m.observe(total_ms),
            GasTier::Ge35M => handles.ge_35m.observe(total_ms),
        }
    }

    /// Records end-to-end Auth-RPC `engine_newPayload*` latency from HTTP ingress to response,
    /// bucketed by the shared restart-age window captured at `ingress_at`, in ms.
    #[inline]
    pub fn observe_newpayload_ingress_to_response_ms_at(&self, ingress_at: Instant, ms: f64) {
        let window = RestartWindow::from_age_secs(crate::restart_age_secs_at(ingress_at));
        self.observe_newpayload_ingress_to_response_ms_in_window(window, ms);
    }

    /// Records `engine_newPayload*` ingress-to-response latency in an explicit restart window.
    #[inline]
    pub fn observe_newpayload_ingress_to_response_ms_in_window(
        &self,
        window: RestartWindow,
        ms: f64,
    ) {
        match window {
            RestartWindow::Cold0To5m => self.ingress_cold_0_5m.observe(ms),
            RestartWindow::Warming5To15m => self.ingress_warming_5_15m.observe(ms),
            RestartWindow::Warm15mPlus => self.ingress_warm_15m_plus.observe(ms),
        }
    }

    #[inline]
    pub fn observe_newpayload_pre_enqueue_ms(&self, ms: f64) {
        self.newpayload_pre_enqueue_ms.observe(ms);
    }

    #[inline]
    pub fn observe_newpayload_queue_wait_ms(&self, ms: f64) {
        self.newpayload_queue_wait_ms.observe(ms);
    }

    #[inline]
    pub fn observe_persist_backlog_at_block_start(&self, source: ImportSource, backlog: usize) {
        match source {
            ImportSource::NewPayload => self.persist_backlog_new_payload.observe(backlog as f64),
            ImportSource::Pipeline => self.persist_backlog_pipeline.observe(backlog as f64),
        }
    }

    /// Publishes a completed persist job's duration and queue wait with a release fence so
    /// [`Self::gather_metrics`] never exposes an initial `0` `persist_last_block_ms` gauge
    /// once `persist_block_ms` has observed its first sample.
    #[inline]
    pub fn observe_persist_completion(&self, persist_ms: f64, queue_wait_ms: f64) {
        self.persist_last_block_ms.set(persist_ms);
        fence(Ordering::Release);
        self.persist_queue_wait_ms.observe(queue_wait_ms);
        self.persist_block_ms.observe(persist_ms);
    }

    #[inline]
    pub fn observe_persist_trie_root_wait_ms(&self, ms: f64) {
        self.persist_trie_root_wait_ms.observe(ms);
    }

    pub fn set_transaction_count(&self, transaction_count: i64) {
        self.transaction_count.set(transaction_count);
    }

    pub fn set_execution_ms(&self, execution_ms: f64) {
        self.execution_ms.set(execution_ms);
    }

    pub fn set_merkle_ms(&self, merkle_ms: f64) {
        self.merkle_ms.set(merkle_ms);
    }

    pub fn set_store_ms(&self, store_ms: f64) {
        self.store_ms.set(store_ms);
    }

    pub fn set_latest_block_gas_limit(&self, gas_limit: f64) {
        self.gas_limit.set(gas_limit);
    }

    pub fn set_latest_gigagas(&self, gigagas: f64) {
        self.gigagas.set(gigagas);
        self.gigagas_histogram.observe(gigagas);
    }

    pub fn set_latest_gigagas_block_building(&self, gigagas: f64) {
        self.gigagas_block_building.set(gigagas);
    }

    pub fn set_block_building_ms(&self, ms: i64) {
        self.block_building_ms.set(ms);
    }

    pub fn set_block_building_base_fee(&self, base_fee: i64) {
        self.block_building_base_fee.set(base_fee);
    }

    pub fn set_block_number(&self, block_number: u64) {
        self.block_number.set(block_number.cast_signed());
    }

    pub fn set_head_height(&self, head_height: u64) {
        self.head_height.set(head_height.cast_signed());
    }

    pub fn set_latest_gas_used(&self, gas_used: f64) {
        self.gas_used.set(gas_used);
    }

    pub fn set_validate_ms(&self, validate_ms: f64) {
        self.validate_ms.set(validate_ms);
    }

    pub fn set_merkle_concurrent_ms(&self, merkle_concurrent_ms: f64) {
        self.merkle_concurrent_ms.set(merkle_concurrent_ms);
    }

    pub fn set_merkle_drain_ms(&self, merkle_drain_ms: f64) {
        self.merkle_drain_ms.set(merkle_drain_ms);
    }

    pub fn set_merkle_overlap_pct(&self, merkle_overlap_pct: f64) {
        self.merkle_overlap_pct.set(merkle_overlap_pct);
    }

    pub fn set_warmer_ms(&self, warmer_ms: f64) {
        self.warmer_ms.set(warmer_ms);
    }

    pub fn set_warmer_early_ms(&self, warmer_early_ms: f64) {
        self.warmer_early_ms.set(warmer_early_ms);
    }

    pub fn gather_metrics(&self) -> Result<String, MetricsError> {
        let r = Registry::new();

        // Always expose tail/pipeline/ingress/persist histograms so cold-start and pre-block-1
        // `engine_newPayload` observations are immediately scrapeable.
        r.register(Box::new(self.block_phase_ms.clone()))
            .map_err(|e| MetricsError::PrometheusErr(e.to_string()))?;
        r.register(Box::new(self.block_total_by_gas_tier_ms.clone()))
            .map_err(|e| MetricsError::PrometheusErr(e.to_string()))?;
        r.register(Box::new(self.newpayload_ingress_to_response_ms.clone()))
            .map_err(|e| MetricsError::PrometheusErr(e.to_string()))?;
        r.register(Box::new(self.newpayload_pre_enqueue_ms.clone()))
            .map_err(|e| MetricsError::PrometheusErr(e.to_string()))?;
        r.register(Box::new(self.newpayload_queue_wait_ms.clone()))
            .map_err(|e| MetricsError::PrometheusErr(e.to_string()))?;
        r.register(Box::new(self.persist_backlog_at_block_start.clone()))
            .map_err(|e| MetricsError::PrometheusErr(e.to_string()))?;
        r.register(Box::new(self.persist_block_ms.clone()))
            .map_err(|e| MetricsError::PrometheusErr(e.to_string()))?;
        r.register(Box::new(self.persist_queue_wait_ms.clone()))
            .map_err(|e| MetricsError::PrometheusErr(e.to_string()))?;
        r.register(Box::new(self.persist_trie_root_wait_ms.clone()))
            .map_err(|e| MetricsError::PrometheusErr(e.to_string()))?;

        // Keep legacy last-block gauges gated until at least one block has been processed so
        // dashboards do not see uninitialized `0` gauges right after startup.
        if self.block_number.get() > 0 {
            r.register(Box::new(self.gas_limit.clone()))
                .map_err(|e| MetricsError::PrometheusErr(e.to_string()))?;
            r.register(Box::new(self.block_number.clone()))
                .map_err(|e| MetricsError::PrometheusErr(e.to_string()))?;
            r.register(Box::new(self.gigagas.clone()))
                .map_err(|e| MetricsError::PrometheusErr(e.to_string()))?;
            r.register(Box::new(self.gigagas_histogram.clone()))
                .map_err(|e| MetricsError::PrometheusErr(e.to_string()))?;
            r.register(Box::new(self.gigagas_block_building.clone()))
                .map_err(|e| MetricsError::PrometheusErr(e.to_string()))?;
            r.register(Box::new(self.gas_used.clone()))
                .map_err(|e| MetricsError::PrometheusErr(e.to_string()))?;
            r.register(Box::new(self.block_building_base_fee.clone()))
                .map_err(|e| MetricsError::PrometheusErr(e.to_string()))?;
            r.register(Box::new(self.block_building_ms.clone()))
                .map_err(|e| MetricsError::PrometheusErr(e.to_string()))?;
            r.register(Box::new(self.head_height.clone()))
                .map_err(|e| MetricsError::PrometheusErr(e.to_string()))?;
            r.register(Box::new(self.store_ms.clone()))
                .map_err(|e| MetricsError::PrometheusErr(e.to_string()))?;
            r.register(Box::new(self.execution_ms.clone()))
                .map_err(|e| MetricsError::PrometheusErr(e.to_string()))?;
            r.register(Box::new(self.merkle_ms.clone()))
                .map_err(|e| MetricsError::PrometheusErr(e.to_string()))?;
            r.register(Box::new(self.transaction_count.clone()))
                .map_err(|e| MetricsError::PrometheusErr(e.to_string()))?;
            r.register(Box::new(self.validate_ms.clone()))
                .map_err(|e| MetricsError::PrometheusErr(e.to_string()))?;
            r.register(Box::new(self.merkle_concurrent_ms.clone()))
                .map_err(|e| MetricsError::PrometheusErr(e.to_string()))?;
            r.register(Box::new(self.merkle_drain_ms.clone()))
                .map_err(|e| MetricsError::PrometheusErr(e.to_string()))?;
            r.register(Box::new(self.merkle_overlap_pct.clone()))
                .map_err(|e| MetricsError::PrometheusErr(e.to_string()))?;
            r.register(Box::new(self.warmer_ms.clone()))
                .map_err(|e| MetricsError::PrometheusErr(e.to_string()))?;
            r.register(Box::new(self.warmer_early_ms.clone()))
                .map_err(|e| MetricsError::PrometheusErr(e.to_string()))?;
        }

        let encoder = TextEncoder::new();
        let mut metric_families = r.gather();

        // Collect `persist_last_block_ms` *after* gathering `persist_block_ms`, gated on the
        // exact gathered histogram sample count. Paired with `observe_persist_completion`'s
        // release fence, this ensures a scrape never omits `persist_last_block_ms` when
        // `persist_block_ms_count > 0` and never exposes the initial `0` gauge value.
        let has_persist_sample = metric_families.iter().any(|mf| {
            mf.name() == "persist_block_ms"
                && mf
                    .get_metric()
                    .first()
                    .is_some_and(|m| m.get_histogram().get_sample_count() > 0)
        });
        if has_persist_sample {
            fence(Ordering::Acquire);
            metric_families.extend(self.persist_last_block_ms.collect());
            metric_families.sort_by(|a, b| a.name().cmp(b.name()));
        }

        let mut buffer = Vec::new();
        encoder
            .encode(&metric_families, &mut buffer)
            .map_err(|e| MetricsError::PrometheusErr(e.to_string()))?;

        let res = String::from_utf8(buffer)?;

        Ok(res)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        GAS_TIER_HEAVY_MIN, GAS_TIER_LIGHT_MAX, GAS_TIER_MEDIUM_MAX, RESTART_WINDOW_COLD_MAX_SECS,
        RESTART_WINDOW_WARMING_MAX_SECS,
    };

    #[test]
    fn gas_tier_boundaries() {
        assert_eq!(GasTier::from_gas_used(0), GasTier::Lt15M);
        assert_eq!(
            GasTier::from_gas_used(GAS_TIER_LIGHT_MAX - 1),
            GasTier::Lt15M
        );
        assert_eq!(
            GasTier::from_gas_used(GAS_TIER_LIGHT_MAX),
            GasTier::From15MTo25M
        );
        assert_eq!(
            GasTier::from_gas_used(GAS_TIER_MEDIUM_MAX - 1),
            GasTier::From15MTo25M
        );
        assert_eq!(
            GasTier::from_gas_used(GAS_TIER_MEDIUM_MAX),
            GasTier::From25MTo35M
        );
        assert_eq!(
            GasTier::from_gas_used(GAS_TIER_HEAVY_MIN - 1),
            GasTier::From25MTo35M
        );
        assert_eq!(GasTier::from_gas_used(GAS_TIER_HEAVY_MIN), GasTier::Ge35M);
        assert_eq!(GasTier::from_gas_used(60_000_000), GasTier::Ge35M);
    }

    #[test]
    fn restart_window_boundaries() {
        assert_eq!(RestartWindow::from_age_secs(0), RestartWindow::Cold0To5m);
        assert_eq!(
            RestartWindow::from_age_secs(RESTART_WINDOW_COLD_MAX_SECS - 1),
            RestartWindow::Cold0To5m
        );
        assert_eq!(
            RestartWindow::from_age_secs(RESTART_WINDOW_COLD_MAX_SECS),
            RestartWindow::Warming5To15m
        );
        assert_eq!(
            RestartWindow::from_age_secs(RESTART_WINDOW_WARMING_MAX_SECS - 1),
            RestartWindow::Warming5To15m
        );
        assert_eq!(
            RestartWindow::from_age_secs(RESTART_WINDOW_WARMING_MAX_SECS),
            RestartWindow::Warm15mPlus
        );
    }

    #[test]
    fn gather_exposes_histograms_before_first_block_and_gates_legacy_gauges() {
        let m = MetricsBlocks::new();
        m.observe_newpayload_ingress_to_response_ms_in_window(RestartWindow::Cold0To5m, 12.5);
        m.observe_newpayload_pre_enqueue_ms(1.2);
        m.observe_newpayload_queue_wait_ms(0.4);
        m.observe_persist_backlog_at_block_start(ImportSource::NewPayload, 2);
        m.observe_persist_completion(8.0, 0.7);
        m.observe_persist_trie_root_wait_ms(3.1);

        let pre_block = m.gather_metrics().expect("gather pre-block metrics");
        assert!(
            pre_block.contains("newpayload_ingress_to_response_ms_count{window=\"cold_0_5m\"} 1")
        );
        assert!(pre_block.contains("newpayload_pre_enqueue_ms_count 1"));
        assert!(pre_block.contains("newpayload_queue_wait_ms_count 1"));
        assert!(
            pre_block.contains("persist_backlog_at_block_start_count{source=\"new_payload\"} 1")
        );
        assert!(pre_block.contains("persist_backlog_at_block_start_count{source=\"pipeline\"} 0"));
        assert!(pre_block.contains("persist_block_ms_count 1"));
        assert!(pre_block.contains("persist_queue_wait_ms_count 1"));
        assert!(pre_block.contains("persist_trie_root_wait_ms_count 1"));
        assert!(
            pre_block.contains("block_phase_ms_count{phase=\"exec\",source=\"new_payload\"} 0")
        );
        assert!(pre_block.contains(
            "block_total_by_gas_tier_ms_count{gas_tier=\"ge_35m\",source=\"new_payload\"} 0"
        ));
        // Legacy last-block gauges remain hidden until block_number > 0; `persist_last_block_ms`
        // follows `persist_block_ms` completions independently of `block_number`.
        assert!(!pre_block.contains("block_number "));
        assert!(pre_block.contains("persist_last_block_ms 8"));

        let empty = MetricsBlocks::new();
        let empty_scrape = empty.gather_metrics().expect("gather empty metrics");
        assert!(!empty_scrape.contains("persist_last_block_ms "));
        empty.observe_persist_completion(6.5, 0.25);
        let after_persist_only = empty.gather_metrics().expect("gather after persist only");
        assert!(after_persist_only.contains("persist_last_block_ms 6.5"));
        assert!(!after_persist_only.contains("block_number "));

        m.set_block_number(1);
        m.observe_block_phases(ImportSource::NewPayload, 0.5, 1.0, 20.0, 5.0, 2.0, 28.5);
        m.observe_block_total_by_gas_tier_ms(ImportSource::NewPayload, 36_000_000, 28.5);
        m.observe_block_phases(ImportSource::Pipeline, 0.2, 0.5, 8.0, 1.0, 0.8, 10.5);
        m.observe_block_total_by_gas_tier_ms(ImportSource::Pipeline, 10_000_000, 10.5);

        let post_block = m.gather_metrics().expect("gather post-block metrics");
        assert!(post_block.contains("block_number 1"));
        assert!(post_block.contains("persist_last_block_ms 8"));
        for phase in [
            "setup",
            "validate",
            "exec",
            "merkle_drain",
            "store",
            "total",
        ] {
            assert!(
                post_block.contains(&format!(
                    "block_phase_ms_count{{phase=\"{phase}\",source=\"new_payload\"}} 1"
                )),
                "missing new_payload phase {phase}"
            );
            assert!(
                post_block.contains(&format!(
                    "block_phase_ms_count{{phase=\"{phase}\",source=\"pipeline\"}} 1"
                )),
                "missing pipeline phase {phase}"
            );
        }
        assert!(post_block.contains(
            "block_total_by_gas_tier_ms_count{gas_tier=\"ge_35m\",source=\"new_payload\"} 1"
        ));
        assert!(post_block.contains(
            "block_total_by_gas_tier_ms_count{gas_tier=\"lt_15m\",source=\"pipeline\"} 1"
        ));
    }

    #[test]
    fn observe_newpayload_ingress_to_response_ms_at_routes_exact_restart_window_labels() {
        let boot = crate::init_boot_instant();
        let m = MetricsBlocks::new();
        m.observe_newpayload_ingress_to_response_ms_at(
            boot + std::time::Duration::from_secs(RESTART_WINDOW_COLD_MAX_SECS - 1),
            11.0,
        );
        m.observe_newpayload_ingress_to_response_ms_at(
            boot + std::time::Duration::from_secs(RESTART_WINDOW_COLD_MAX_SECS),
            22.0,
        );
        m.observe_newpayload_ingress_to_response_ms_at(
            boot + std::time::Duration::from_secs(RESTART_WINDOW_WARMING_MAX_SECS - 1),
            33.0,
        );
        m.observe_newpayload_ingress_to_response_ms_at(
            boot + std::time::Duration::from_secs(RESTART_WINDOW_WARMING_MAX_SECS),
            44.0,
        );

        let text = m.gather_metrics().expect("gather restart-window metrics");
        assert!(text.contains("newpayload_ingress_to_response_ms_count{window=\"cold_0_5m\"} 1"));
        assert!(text.contains("newpayload_ingress_to_response_ms_sum{window=\"cold_0_5m\"} 11"));
        assert!(
            text.contains("newpayload_ingress_to_response_ms_count{window=\"warming_5_15m\"} 2")
        );
        assert!(
            text.contains("newpayload_ingress_to_response_ms_sum{window=\"warming_5_15m\"} 55")
        );
        assert!(
            text.contains("newpayload_ingress_to_response_ms_count{window=\"warm_15m_plus\"} 1")
        );
        assert!(
            text.contains("newpayload_ingress_to_response_ms_sum{window=\"warm_15m_plus\"} 44")
        );
    }
}
