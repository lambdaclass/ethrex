//! Prometheus metrics of the archive: the blocks it covers, its size on disk by column
//! family, its RocksDB internals, and how its writes and historical reads perform.
//!
//! They register in the Prometheus default registry, which the node's metrics endpoint
//! serves, the first time anything records one. Their names follow the main database's
//! `ethrex_db_*` metrics with an `ethrex_archive_` prefix, and the RocksDB gauges read the
//! same properties. Registration does not panic: if it fails, the archive keeps working
//! without metrics and says so once.

use std::{sync::LazyLock, time::Duration};

use prometheus::{
    Histogram, HistogramOpts, HistogramVec, IntCounter, IntCounterVec, IntGauge, IntGaugeVec, Opts,
    core::{Collector, MetricVec, MetricVecBuilder},
};
use tracing::warn;

use crate::{
    index::HistoryCf,
    store::{
        ACCOUNT_FLAT_HISTORY, ACCOUNT_TRIE_HISTORY, ArchiveMode, STORAGE_FLAT_HISTORY,
        STORAGE_TRIE_HISTORY,
    },
};

/// Commit duration buckets: one block's write takes well under a millisecond, a batch of a
/// hundred blocks synced to disk can take seconds.
const COMMIT_DURATION_BUCKETS: &[f64] = &[
    0.000_5, 0.001, 0.002_5, 0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0, 30.0,
];

/// Read duration buckets: one seek, microseconds from the block cache, milliseconds from
/// disk.
const READ_DURATION_BUCKETS: &[f64] = &[
    0.000_005, 0.000_01, 0.000_025, 0.000_05, 0.000_1, 0.000_25, 0.000_5, 0.001, 0.002_5, 0.005,
    0.01, 0.025, 0.05, 0.1,
];

/// The `kind` label of a historical read, per history column family in [`history_index`]
/// order.
const READ_KINDS: [&str; 4] = ["account", "storage", "account_trie", "storage_trie"];

/// The `cf` label of written history entries, in [`history_index`] order.
const HISTORY_CFS: [&str; 4] = [
    ACCOUNT_FLAT_HISTORY,
    STORAGE_FLAT_HISTORY,
    ACCOUNT_TRIE_HISTORY,
    STORAGE_TRIE_HISTORY,
];

/// Position of `cf` in [`READ_KINDS`] and [`HISTORY_CFS`].
pub(crate) fn history_index(cf: HistoryCf) -> usize {
    match cf {
        HistoryCf::AccountFlat => 0,
        HistoryCf::StorageFlat => 1,
        HistoryCf::AccountTrie => 2,
        HistoryCf::StorageTrie => 3,
    }
}

/// What one archive write archived and removed, recorded once the write has landed.
#[derive(Debug, Default)]
pub(crate) struct ArchiveWrite {
    /// Blocks archived.
    pub layers: u64,
    /// History entries written, per column family in [`history_index`] order.
    pub entries: [u64; 4],
    /// Whether the write removed archived blocks: a deep reorg applied, or blocks archived
    /// for a main-database commit that never landed rolled back.
    pub truncates: bool,
    /// Trie history entries a sparse archive left out: nodes the interval being written had
    /// already recorded.
    pub trie_entries_skipped: u64,
    /// SST files a bulk write ingested (none for a write through the WAL).
    pub ingested_files: u64,
    /// Bytes of those files.
    pub ingested_bytes: u64,
}

/// One column family's RocksDB properties, as the main database's metrics read them.
#[derive(Debug, Clone, Copy)]
pub(crate) struct ColumnFamilySample {
    pub name: &'static str,
    pub live_sst_bytes: u64,
    pub total_sst_bytes: u64,
    pub live_data_bytes: u64,
    pub num_keys: u64,
    pub num_files: u64,
    pub pending_compaction_bytes: u64,
    pub memtable_bytes: u64,
}

/// A sample of the archive's coverage and RocksDB state.
#[derive(Debug, Clone)]
pub(crate) struct ArchiveSample {
    pub mode: ArchiveMode,
    pub lowest_block: Option<u64>,
    pub highest_block: Option<u64>,
    pub pivot_block: Option<u64>,
    pub column_families: Vec<ColumnFamilySample>,
    pub block_cache_usage_bytes: u64,
    pub block_cache_capacity_bytes: u64,
    pub block_cache_pinned_bytes: u64,
    pub running_compactions: u64,
}

/// Records a historical read of `cf` that took `elapsed`.
pub(crate) fn record_read(cf: HistoryCf, elapsed: Duration) {
    if let Some(metrics) = METRICS.as_ref() {
        let index = history_index(cf);
        metrics.reads[index].inc();
        metrics.read_durations[index].observe(elapsed.as_secs_f64());
    }
}

/// Records an archive write for a main-database commit that took `elapsed`.
pub(crate) fn record_commit(elapsed: Duration) {
    if let Some(metrics) = METRICS.as_ref() {
        metrics.commits.inc();
        metrics.commit_duration.observe(elapsed.as_secs_f64());
    }
}

/// Records what a write that has landed archived and removed.
pub(crate) fn record_write(write: &ArchiveWrite) {
    if let Some(metrics) = METRICS.as_ref() {
        metrics.committed_layers.inc_by(write.layers);
        for (counter, entries) in metrics.committed_entries.iter().zip(write.entries) {
            counter.inc_by(entries);
        }
        if write.truncates {
            metrics.reorg_truncations.inc();
        }
        metrics
            .sparse_trie_entries_skipped
            .inc_by(write.trie_entries_skipped);
        if write.ingested_files > 0 {
            metrics.bulk_ingests.inc();
            metrics.bulk_ingested_files.inc_by(write.ingested_files);
            metrics.bulk_ingested_bytes.inc_by(write.ingested_bytes);
        }
    }
}

/// Records a sparse archive's trie rebuild, which took `elapsed`.
pub(crate) fn record_sparse_overlay_build(elapsed: Duration) {
    if let Some(metrics) = METRICS.as_ref() {
        metrics.sparse_overlay_builds.inc();
        metrics
            .sparse_overlay_build_duration
            .observe(elapsed.as_secs_f64());
    }
}

/// Records a sparse archive's trie read from the rebuilt tries it keeps.
pub(crate) fn record_sparse_overlay_hit() {
    if let Some(metrics) = METRICS.as_ref() {
        metrics.sparse_overlay_hits.inc();
    }
}

/// Records the active Ethereum fork at the archive's highest archived block.
///
/// Clears previous fork labels so `ethrex_archive_fork_info{fork="<name>"}` always exports a
/// single series with value `1` for the current fork.
pub fn record_current_fork(fork_name: &str) {
    let Some(metrics) = METRICS.as_ref() else {
        return;
    };
    metrics.fork_info.reset();
    set_labelled(&metrics.fork_info, fork_name, 1);
}

/// Records the network tip block height that archive sync is targeting.
pub fn record_sync_target_block(target_block: u64) {
    if let Some(metrics) = METRICS.as_ref() {
        metrics.sync_target_block.set(gauge(target_block));
    }
}

/// Updates coverage bounds gauges immediately after an archive commit or rollback.
pub(crate) fn record_bounds(lowest_block: Option<u64>, highest_block: Option<u64>) {
    let Some(metrics) = METRICS.as_ref() else {
        return;
    };
    metrics.lowest_block.set(gauge(lowest_block.unwrap_or(0)));
    metrics.highest_block.set(gauge(highest_block.unwrap_or(0)));
    let span = match (lowest_block, highest_block) {
        (Some(lowest), Some(highest)) if highest >= lowest => (highest - lowest).saturating_add(1),
        _ => 0,
    };
    metrics.span_blocks.set(gauge(span));
}

/// Sets the coverage and RocksDB gauges from `sample`.
pub(crate) fn record_sample(sample: &ArchiveSample) {
    let Some(metrics) = METRICS.as_ref() else {
        return;
    };
    set_labelled(&metrics.info, &sample.mode.to_string(), 1);
    metrics
        .lowest_block
        .set(gauge(sample.lowest_block.unwrap_or(0)));
    metrics
        .highest_block
        .set(gauge(sample.highest_block.unwrap_or(0)));
    metrics
        .pivot_block
        .set(gauge(sample.pivot_block.unwrap_or(0)));
    let span = match (sample.lowest_block, sample.highest_block) {
        (Some(lowest), Some(highest)) if highest >= lowest => (highest - lowest).saturating_add(1),
        _ => 0,
    };
    metrics.span_blocks.set(gauge(span));

    let mut total_live_sst_bytes = 0u64;
    let mut total_memtable_bytes = 0u64;
    for cf in &sample.column_families {
        set_labelled(&metrics.cf_size_bytes, cf.name, cf.live_sst_bytes);
        set_labelled(&metrics.cf_total_sst_bytes, cf.name, cf.total_sst_bytes);
        set_labelled(&metrics.cf_live_data_bytes, cf.name, cf.live_data_bytes);
        set_labelled(&metrics.cf_num_keys, cf.name, cf.num_keys);
        set_labelled(&metrics.cf_num_files, cf.name, cf.num_files);
        set_labelled(
            &metrics.cf_pending_compaction_bytes,
            cf.name,
            cf.pending_compaction_bytes,
        );
        set_labelled(&metrics.cf_memtable_bytes, cf.name, cf.memtable_bytes);
        total_live_sst_bytes = total_live_sst_bytes.saturating_add(cf.live_sst_bytes);
        total_memtable_bytes = total_memtable_bytes.saturating_add(cf.memtable_bytes);
    }
    metrics
        .total_live_sst_bytes
        .set(gauge(total_live_sst_bytes));
    metrics
        .total_memtable_bytes
        .set(gauge(total_memtable_bytes));
    metrics
        .running_compactions
        .set(gauge(sample.running_compactions));
    metrics
        .block_cache_usage_bytes
        .set(gauge(sample.block_cache_usage_bytes));
    metrics
        .block_cache_capacity_bytes
        .set(gauge(sample.block_cache_capacity_bytes));
    metrics
        .block_cache_pinned_bytes
        .set(gauge(sample.block_cache_pinned_bytes));
}

/// Sets the series of `vec` labelled `label` to `value`.
fn set_labelled(vec: &IntGaugeVec, label: &str, value: u64) {
    if let Ok(series) = vec.get_metric_with_label_values(&[label]) {
        series.set(gauge(value));
    }
}

/// A gauge value, saturating at the largest one Prometheus' integer gauges hold.
fn gauge(value: u64) -> i64 {
    i64::try_from(value).unwrap_or(i64::MAX)
}

static METRICS: LazyLock<Option<ArchiveMetrics>> = LazyLock::new(|| match ArchiveMetrics::new() {
    Ok(metrics) => Some(metrics),
    Err(error) => {
        warn!("archive metrics are disabled: they could not be registered: {error}");
        None
    }
});

struct ArchiveMetrics {
    // Coverage and mode.
    info: IntGaugeVec,
    fork_info: IntGaugeVec,
    lowest_block: IntGauge,
    highest_block: IntGauge,
    pivot_block: IntGauge,
    span_blocks: IntGauge,
    sync_target_block: IntGauge,

    // Per column family (label `cf`).
    cf_size_bytes: IntGaugeVec,
    cf_total_sst_bytes: IntGaugeVec,
    cf_live_data_bytes: IntGaugeVec,
    cf_num_keys: IntGaugeVec,
    cf_num_files: IntGaugeVec,
    cf_pending_compaction_bytes: IntGaugeVec,
    cf_memtable_bytes: IntGaugeVec,

    // Database-wide.
    total_live_sst_bytes: IntGauge,
    total_memtable_bytes: IntGauge,
    running_compactions: IntGauge,
    block_cache_usage_bytes: IntGauge,
    block_cache_capacity_bytes: IntGauge,
    block_cache_pinned_bytes: IntGauge,

    // Writes.
    commits: IntCounter,
    committed_layers: IntCounter,
    /// `ethrex_archive_committed_entries_total` per history column family.
    committed_entries: [IntCounter; 4],
    commit_duration: Histogram,
    reorg_truncations: IntCounter,
    sparse_trie_entries_skipped: IntCounter,
    bulk_ingests: IntCounter,
    bulk_ingested_files: IntCounter,
    bulk_ingested_bytes: IntCounter,

    // Sparse trie rebuilds.
    sparse_overlay_builds: IntCounter,
    sparse_overlay_hits: IntCounter,
    sparse_overlay_build_duration: Histogram,

    // Historical reads, per kind.
    reads: [IntCounter; 4],
    read_durations: [Histogram; 4],
}

impl ArchiveMetrics {
    fn new() -> Result<Self, prometheus::Error> {
        let int_gauge = |name: &str, help: &str| register(IntGauge::new(name, help)?);
        let int_gauge_vec = |name: &str, help: &str, label: &str| {
            register(IntGaugeVec::new(Opts::new(name, help), &[label])?)
        };
        let int_counter = |name: &str, help: &str| register(IntCounter::new(name, help)?);

        let committed_entries = register(IntCounterVec::new(
            Opts::new(
                "ethrex_archive_committed_entries_total",
                "History entries the archive wrote, per column family",
            ),
            &["cf"],
        )?)?;
        let reads = register(IntCounterVec::new(
            Opts::new(
                "ethrex_archive_reads_total",
                "Historical reads served by the archive, per kind",
            ),
            &["kind"],
        )?)?;
        let read_durations = register(HistogramVec::new(
            HistogramOpts::new(
                "ethrex_archive_read_duration_seconds",
                "Duration of one historical read, per kind",
            )
            .buckets(READ_DURATION_BUCKETS.to_vec()),
            &["kind"],
        )?)?;

        Ok(Self {
            info: int_gauge_vec(
                "ethrex_archive_info",
                "Set to 1 for the mode the archive keeps history in",
                "mode",
            )?,
            fork_info: int_gauge_vec(
                "ethrex_archive_fork_info",
                "Set to 1 for the active Ethereum fork at the archive's highest archived block",
                "fork",
            )?,
            lowest_block: int_gauge(
                "ethrex_archive_lowest_block",
                "Lowest block whose state the archive serves",
            )?,
            highest_block: int_gauge(
                "ethrex_archive_highest_block",
                "Highest block the archive has archived",
            )?,
            pivot_block: int_gauge(
                "ethrex_archive_pivot_block",
                "SnapSync pivot block awaiting historical backfill, or 0 once genesis-complete",
            )?,
            span_blocks: int_gauge(
                "ethrex_archive_span_blocks",
                "Blocks whose state the archive serves: highest - lowest + 1, or 0 when empty",
            )?,
            sync_target_block: int_gauge(
                "ethrex_archive_sync_target_block",
                "Network tip target block height the archive sync is catching up to",
            )?,
            cf_size_bytes: int_gauge_vec(
                "ethrex_archive_cf_size_bytes",
                "Live SST bytes on disk per archive column family",
                "cf",
            )?,
            cf_total_sst_bytes: int_gauge_vec(
                "ethrex_archive_cf_total_sst_bytes",
                "Total SST bytes per archive CF including not-yet-compacted (for space amplification)",
                "cf",
            )?,
            cf_live_data_bytes: int_gauge_vec(
                "ethrex_archive_cf_live_data_bytes",
                "Estimated live (logical) data bytes per archive column family",
                "cf",
            )?,
            cf_num_keys: int_gauge_vec(
                "ethrex_archive_cf_num_keys",
                "Estimated number of keys per archive column family",
                "cf",
            )?,
            cf_num_files: int_gauge_vec(
                "ethrex_archive_cf_num_files",
                "Live SST file count per archive column family",
                "cf",
            )?,
            cf_pending_compaction_bytes: int_gauge_vec(
                "ethrex_archive_cf_pending_compaction_bytes",
                "Estimated pending compaction bytes per archive column family (write-debt)",
                "cf",
            )?,
            cf_memtable_bytes: int_gauge_vec(
                "ethrex_archive_cf_memtable_bytes",
                "Current memtable bytes per archive column family",
                "cf",
            )?,
            total_live_sst_bytes: int_gauge(
                "ethrex_archive_total_live_sst_bytes",
                "Total live SST bytes on disk across all archive column families",
            )?,
            total_memtable_bytes: int_gauge(
                "ethrex_archive_total_memtable_bytes",
                "Total memtable bytes across all archive column families",
            )?,
            running_compactions: int_gauge(
                "ethrex_archive_running_compactions",
                "Number of currently running compactions in the archive database",
            )?,
            block_cache_usage_bytes: int_gauge(
                "ethrex_archive_block_cache_usage_bytes",
                "Archive block cache bytes in use",
            )?,
            block_cache_capacity_bytes: int_gauge(
                "ethrex_archive_block_cache_capacity_bytes",
                "Archive block cache capacity in bytes",
            )?,
            block_cache_pinned_bytes: int_gauge(
                "ethrex_archive_block_cache_pinned_bytes",
                "Archive block cache bytes pinned (index/filter blocks)",
            )?,
            commits: int_counter(
                "ethrex_archive_commits_total",
                "Archive writes made for main-database commits, including deep reorgs staged",
            )?,
            committed_layers: int_counter(
                "ethrex_archive_committed_layers_total",
                "Blocks archived, counted when they land (a deep reorg's blocks when it is applied)",
            )?,
            committed_entries: children(&committed_entries, HISTORY_CFS)?,
            commit_duration: register(Histogram::with_opts(
                HistogramOpts::new(
                    "ethrex_archive_commit_duration_seconds",
                    "Duration of the archive write made for one main-database commit",
                )
                .buckets(COMMIT_DURATION_BUCKETS.to_vec()),
            )?)?,
            reorg_truncations: int_counter(
                "ethrex_archive_reorg_truncations_total",
                "Archive writes that removed archived blocks: a deep reorg applied, or blocks \
                 archived for a main-database commit that never landed rolled back",
            )?,
            sparse_trie_entries_skipped: int_counter(
                "ethrex_archive_sparse_trie_entries_skipped_total",
                "Trie history entries a sparse archive left out because the checkpoint \
                 interval being written had already recorded the node",
            )?,
            bulk_ingests: int_counter(
                "ethrex_archive_bulk_ingests_total",
                "Archive writes made by ingesting SST files instead of through the WAL",
            )?,
            bulk_ingested_files: int_counter(
                "ethrex_archive_bulk_ingested_files_total",
                "SST files bulk archive writes ingested",
            )?,
            bulk_ingested_bytes: int_counter(
                "ethrex_archive_bulk_ingested_bytes_total",
                "Bytes of the SST files bulk archive writes ingested",
            )?,
            sparse_overlay_builds: int_counter(
                "ethrex_archive_sparse_overlay_builds_total",
                "Account tries a sparse archive rebuilt from a checkpoint",
            )?,
            sparse_overlay_hits: int_counter(
                "ethrex_archive_sparse_overlay_hits_total",
                "Account tries a sparse archive served from the rebuilt tries it keeps",
            )?,
            sparse_overlay_build_duration: register(Histogram::with_opts(
                HistogramOpts::new(
                    "ethrex_archive_sparse_overlay_build_duration_seconds",
                    "Duration of one account trie rebuild from a checkpoint",
                )
                .buckets(COMMIT_DURATION_BUCKETS.to_vec()),
            )?)?,
            reads: children(&reads, READ_KINDS)?,
            read_durations: children(&read_durations, READ_KINDS)?,
        })
    }
}

/// Registers `metric` in the default registry.
fn register<M: Collector + Clone + 'static>(metric: M) -> Result<M, prometheus::Error> {
    prometheus::register(Box::new(metric.clone()))?;
    Ok(metric)
}

/// The series of `vec` for each of `labels`, created now so they are exported (at zero)
/// before their first use.
fn children<P: MetricVecBuilder>(
    vec: &MetricVec<P>,
    labels: [&str; 4],
) -> Result<[P::M; 4], prometheus::Error> {
    let [first, second, third, fourth] = labels;
    Ok([
        vec.get_metric_with_label_values(&[first])?,
        vec.get_metric_with_label_values(&[second])?,
        vec.get_metric_with_label_values(&[third])?,
        vec.get_metric_with_label_values(&[fourth])?,
    ])
}
