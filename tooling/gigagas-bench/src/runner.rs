use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::AtomicUsize;
use std::time::Instant;

use anyhow::{Context, Result, ensure};
use ethrex_blockchain::fork_choice::apply_fork_choice;
use ethrex_blockchain::vm::StoreVmDatabase;
use ethrex_blockchain::{Blockchain, BlockchainOptions};
use ethrex_common::H256;
use ethrex_common::types::{BlockHash, Genesis, compute_receipts_root_and_logs_bloom};
use ethrex_crypto::NativeCrypto;
use ethrex_storage::{EngineType, EthrexDbConfig, Store, StoreConfig};
use ethrex_vm::backends::CachingDatabase;
use ethrex_vm::{DynVmDatabase, Evm};
use serde::{Deserialize, Serialize};
use tempfile::TempDir;

use crate::generator::{
    GeneratedBlock, MAX_ACCOUNTS, MAX_TOTAL_BLOCKS, MAX_TOTAL_TXS, generate_corpus,
};
use crate::workloads::WorkloadKind;

/// External EthrexDB sidecar path overrides that could redirect benchmark writes outside the
/// isolated per-pass `TempDir` and mutate a live node's sidecar files.
const DISALLOWED_EXTERNAL_STORAGE_PATH_VARS: [&str; 2] =
    ["ETHREXDB_CODE_SLAB_PATH", "ETHREXDB_SFLT_PATH"];

/// Fail closed if any inherited external EthrexDB sidecar path env var is set to a non-empty value.
pub fn ensure_isolated_storage_env_with<F>(mut lookup: F) -> Result<()>
where
    F: FnMut(&str) -> Option<OsString>,
{
    for var in DISALLOWED_EXTERNAL_STORAGE_PATH_VARS {
        if let Some(val) = lookup(var)
            && !val.is_empty()
        {
            anyhow::bail!(
                "refusing to open benchmark EthrexDB store while `{var}` is set ({}); unset it so the benchmark cannot write outside its isolated temporary directory",
                val.to_string_lossy()
            );
        }
    }
    Ok(())
}

/// Check the current process environment for external EthrexDB sidecar path overrides.
pub fn ensure_isolated_storage_env() -> Result<()> {
    ensure_isolated_storage_env_with(|k| std::env::var_os(k))
}

/// Benchmark execution configuration.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BenchConfig {
    pub workload: WorkloadKind,
    pub blocks: usize,
    pub warmup_blocks: usize,
    pub txs_per_block: usize,
    pub accounts: usize,
    pub conflict_ratio: f64,
    pub threads: usize,
    pub compare_sequential: bool,
    pub seed: u64,
    pub cache_mib: usize,
    pub flat_cache_mib: usize,
    pub datadir: Option<PathBuf>,
}

/// Hardware & runtime environment metadata captured alongside benchmark numbers.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HardwareInfo {
    pub cpu_model: String,
    pub logical_cpus: usize,
    pub threads_requested: usize,
    pub rayon_threads: usize,
    pub storage_engine: String,
    pub parallel_bal_enabled: bool,
    pub crate_nightly_tco_feature: bool,
    #[serde(default)]
    pub crate_jemalloc_feature: bool,
    /// `MALLOC_CONF` of the process, which jemalloc reads at startup.
    #[serde(default)]
    pub malloc_conf: Option<String>,
    /// Corpus generation runs in-process and populates ethrex's process-wide ECDSA signer cache,
    /// mirroring mempool-warmed live blocks. Timed runs therefore reflect warm-sender execution.
    pub sender_cache_mode: String,
    /// FIFO barrier for the block-data persistence worker before execution.
    /// Does not wait for the separate flat-cache or checkpoint workers.
    #[serde(default)]
    pub exec_persistence_isolated: bool,
}

/// Explicit per-pass consensus and persistence verification summary.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VerificationSummary {
    pub e2e_state_roots_verified: bool,
    pub e2e_receipts_recomputed_verified: bool,
    pub e2e_persistence_drained: bool,
    pub e2e_durable_checkpoint_verified: bool,
    pub exec_only_receipts_and_gas_verified: bool,
    pub sequential_parity_verified: Option<bool>,
}

/// Diagnostic import pass only. These overlapping timings are not additive.
#[cfg(feature = "bench-profile")]
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct ImportProfile {
    pub vm_ms: f64,
    pub read_worker_ms: f64,
    pub precompile_worker_ms: f64,
    pub trie_ms: f64,
    pub trie_drain_ms: f64,
    pub store_enqueue_ms: f64,
    pub persist_wait_ms: f64,
    pub persist_worker_ms: Option<f64>,
}

#[cfg(feature = "bench-profile")]
impl ImportProfile {
    fn take() -> Self {
        use ethrex_common::bench_profile::*;
        Self {
            vm_ms: VM.take_ms(),
            read_worker_ms: READ.take_ms(),
            precompile_worker_ms: PRECOMPILE.take_ms(),
            trie_ms: TRIE.take_ms(),
            trie_drain_ms: DRAIN.take_ms(),
            store_enqueue_ms: STORE.take_ms(),
            persist_wait_ms: 0.0,
            persist_worker_ms: None,
        }
    }
}

/// Per-block verified timing & consensus-root metrics.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BlockMetrics {
    #[cfg(feature = "bench-profile")]
    pub profile: ImportProfile,
    pub block_number: u64,
    pub tx_count: usize,
    pub unique_senders: usize,
    pub sender_reuse_txs: usize,
    pub hot_target_txs: usize,
    pub gas_used: u64,
    pub exec_ms: f64,
    pub e2e_pipeline_ms: f64,
    pub e2e_fcu_ms: f64,
    pub exec_gigagas_per_sec: f64,
    pub e2e_pipeline_gigagas_per_sec: f64,
    pub state_root: String,
    pub receipts_root: String,
    pub seq_exec_ms: Option<f64>,
    pub seq_e2e_pipeline_ms: Option<f64>,
    pub seq_e2e_fcu_ms: Option<f64>,
}

/// Sequential baseline comparison metrics (`--compare-sequential`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SequentialComparison {
    pub total_seq_exec_ms: f64,
    pub total_seq_e2e_pipeline_ms: f64,
    pub total_seq_e2e_fcu_ms: f64,
    pub seq_e2e_persistence_drain_ms: f64,
    pub seq_e2e_durable_checkpoint_ms: f64,
    pub total_seq_e2e_durable_ms: f64,
    pub mean_seq_exec_ms: f64,
    pub mean_seq_e2e_pipeline_ms: f64,
    pub seq_exec_gigagas_per_sec: f64,
    pub seq_e2e_pipeline_gigagas_per_sec: f64,
    pub seq_e2e_durable_gigagas_per_sec: f64,
    pub seq_exec_tps: f64,
    pub seq_e2e_pipeline_tps: f64,
    pub seq_e2e_durable_tps: f64,
    /// Only populated when BAL parallel execution (`rayon`) is actually enabled; `None` in
    /// sequential-only builds so run-to-run noise is never reported as parallel speedup.
    pub exec_speedup: Option<f64>,
    pub e2e_pipeline_speedup: Option<f64>,
    pub e2e_durable_speedup: Option<f64>,
    pub state_roots_matched: bool,
}

/// Complete report for one workload run.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkloadReport {
    pub workload: WorkloadKind,
    pub config: BenchConfig,
    pub hardware: HardwareInfo,
    pub verification: VerificationSummary,
    pub total_measured_blocks: usize,
    pub total_txs: usize,
    pub total_gas: u64,
    pub mean_unique_senders_per_block: f64,
    pub mean_sender_reuse_txs_per_block: f64,
    pub mean_hot_target_txs_per_block: f64,
    pub generation_ms: f64,
    pub total_exec_ms: f64,
    pub total_e2e_pipeline_ms: f64,
    pub total_e2e_fcu_ms: f64,
    pub e2e_persistence_drain_ms: f64,
    pub e2e_durable_checkpoint_ms: f64,
    pub total_e2e_durable_ms: f64,
    pub mean_exec_ms: f64,
    pub median_exec_ms: f64,
    pub min_exec_ms: f64,
    pub max_exec_ms: f64,
    pub mean_e2e_pipeline_ms: f64,
    pub median_e2e_pipeline_ms: f64,
    pub min_e2e_pipeline_ms: f64,
    pub max_e2e_pipeline_ms: f64,
    pub exec_gigagas_per_sec: f64,
    pub e2e_pipeline_gigagas_per_sec: f64,
    pub e2e_durable_gigagas_per_sec: f64,
    pub exec_tps: f64,
    pub e2e_pipeline_tps: f64,
    pub e2e_durable_tps: f64,
    /// Process-lifetime peak RSS (`VmHWM`) in MiB observed up to the end of this workload.
    /// When running `--workload all` in one process, this reflects the cumulative process high-water mark.
    pub process_peak_rss_mib: Option<f64>,
    pub sequential: Option<SequentialComparison>,
    pub blocks: Vec<BlockMetrics>,
}

/// Active storage engine name compiled into this binary.
pub fn active_storage_engine_name() -> &'static str {
    #[cfg(feature = "ethrexdb")]
    {
        "ethrexdb-v6"
    }
    #[cfg(not(feature = "ethrexdb"))]
    {
        "in-memory"
    }
}

/// Detect host CPU model and thread configuration safely without `unsafe` or external crates.
pub fn detect_hardware(threads_requested: usize) -> HardwareInfo {
    let cpu_model = read_linux_cpu_model().unwrap_or_else(|| "unknown".to_string());
    let logical_cpus = std::thread::available_parallelism()
        .map(usize::from)
        .unwrap_or(threads_requested.max(1));
    HardwareInfo {
        cpu_model,
        logical_cpus,
        threads_requested,
        rayon_threads: rayon::current_num_threads(),
        storage_engine: active_storage_engine_name().to_string(),
        parallel_bal_enabled: cfg!(feature = "rayon"),
        crate_nightly_tco_feature: cfg!(feature = "nightly-tco"),
        crate_jemalloc_feature: cfg!(feature = "jemalloc"),
        malloc_conf: std::env::var("MALLOC_CONF").ok(),
        sender_cache_mode: "warm-in-process".to_string(),
        exec_persistence_isolated: true,
    }
}

fn read_linux_cpu_model() -> Option<String> {
    let cpuinfo = std::fs::read_to_string("/proc/cpuinfo").ok()?;
    for line in cpuinfo.lines() {
        if let Some(rest) = line.strip_prefix("model name")
            && let Some((_, val)) = rest.split_once(':')
        {
            let trimmed = val.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_string());
            }
        }
    }
    None
}

/// Read process peak RSS (`VmHWM`) in MiB from `/proc/self/status` on Linux.
pub fn read_peak_rss_mib() -> Option<f64> {
    let status = std::fs::read_to_string("/proc/self/status").ok()?;
    for line in status.lines() {
        if let Some(rest) = line.strip_prefix("VmHWM:") {
            let kib_str = rest.split_whitespace().next()?;
            let kib: u64 = kib_str.parse().ok()?;
            return Some(kib as f64 / 1024.0);
        }
    }
    None
}

struct OpenedStore {
    store: Store,
    _tempdir: Option<TempDir>,
}

/// Open an isolated per-pass store.
///
/// Safety invariants:
/// - NEVER recursively deletes any pre-existing user directory.
/// - Under `--features ethrexdb`, fails closed if inherited external sidecar path env vars
///   (`ETHREXDB_CODE_SLAB_PATH`, `ETHREXDB_SFLT_PATH`) are set so benchmark writes cannot escape
///   the isolated per-pass `TempDir`.
/// - In-memory builds touch no disk paths.
fn open_bench_store(config: &BenchConfig, pass_label: &str) -> Result<OpenedStore> {
    #[cfg(feature = "ethrexdb")]
    {
        ensure_isolated_storage_env()?;
        let prefix = format!("ethrex-gigagas-{}-{pass_label}-", config.workload.as_str());
        let tempdir = match &config.datadir {
            Some(base) => {
                std::fs::create_dir_all(base)
                    .with_context(|| format!("create benchmark base dir {}", base.display()))?;
                tempfile::Builder::new()
                    .prefix(&prefix)
                    .tempdir_in(base)
                    .with_context(|| {
                        format!(
                            "create isolated benchmark tempdir inside {}",
                            base.display()
                        )
                    })?
            }
            None => tempfile::Builder::new()
                .prefix(&prefix)
                .tempdir()
                .context("create temporary benchmark datadir")?,
        };
        let store = open_store_at(tempdir.path(), config)?;
        Ok(OpenedStore {
            store,
            _tempdir: Some(tempdir),
        })
    }
    #[cfg(not(feature = "ethrexdb"))]
    {
        let _ = (pass_label, open_store_at, config);
        let store =
            Store::new("gigagas-inmem", EngineType::InMemory).context("open InMemory store")?;
        Ok(OpenedStore {
            store,
            _tempdir: None,
        })
    }
}

pub(crate) fn open_store_at(path: &Path, config: &BenchConfig) -> Result<Store> {
    #[cfg(feature = "ethrexdb")]
    {
        let mut store_cfg = StoreConfig::with_history_cache_size(32 * 1024 * 1024);
        store_cfg.code_cache_size = Some(64 * 1024 * 1024);
        store_cfg.ethrexdb = EthrexDbConfig {
            cache_bytes: Some(config.cache_mib.saturating_mul(1024 * 1024)),
            flat_cache_mib: Some(config.flat_cache_mib),
            workers: Some(config.threads.clamp(1, 8)),
            code_slab_path: None,
            sflt_path: None,
            ..EthrexDbConfig::default()
        };
        Store::new_with_config(path, EngineType::EthrexDbHybrid, store_cfg)
            .with_context(|| format!("open EthrexDbHybrid store at {}", path.display()))
    }
    #[cfg(not(feature = "ethrexdb"))]
    {
        let _ = (path, config, StoreConfig::default, EthrexDbConfig::default);
        Store::new("gigagas-inmem", EngineType::InMemory).context("open InMemory store")
    }
}

fn parallel_blockchain_options() -> BlockchainOptions {
    BlockchainOptions {
        min_tip_wei: 0,
        mempool_prewarm_enabled: false,
        bal_parallel_exec_enabled: true,
        bal_prefetch_enabled: true,
        bal_parallel_trie_enabled: true,
        ..BlockchainOptions::default()
    }
}

fn sequential_blockchain_options() -> BlockchainOptions {
    BlockchainOptions {
        min_tip_wei: 0,
        mempool_prewarm_enabled: false,
        bal_parallel_exec_enabled: false,
        bal_prefetch_enabled: false,
        bal_parallel_trie_enabled: false,
        ..BlockchainOptions::default()
    }
}

async fn init_store(
    config: &BenchConfig,
    genesis: &Genesis,
    pass_label: &str,
) -> Result<(OpenedStore, BlockHash)> {
    let mut opened = open_bench_store(config, pass_label)?;
    opened
        .store
        .add_initial_state(genesis.clone())
        .await
        .with_context(|| format!("initialize genesis state for pass `{pass_label}`"))?;
    let genesis_hash = opened
        .store
        .get_block_header(0)
        .context("read genesis header")?
        .context("genesis header missing after add_initial_state")?
        .hash();
    Ok((opened, genesis_hash))
}

struct E2ePassResult {
    #[cfg(feature = "bench-profile")]
    profiles: Vec<ImportProfile>,
    pipeline_ms: Vec<f64>,
    fcu_ms: Vec<f64>,
    persistence_drain_ms: f64,
    durable_checkpoint_ms: f64,
    durable_checkpoint_verified: bool,
    state_roots: Vec<H256>,
    receipts_roots: Vec<H256>,
}

/// Run an isolated end-to-end pass through `Blockchain::add_block_pipeline_bal`, measuring:
/// - `pipeline_ms`: `add_block_pipeline_bal` (block import pipeline: body check + BAL exec + Merkle state root + commit enqueue)
/// - `fcu_ms`: `apply_fork_choice` (canonical head update + FCU maintenance)
/// - `persistence_drain_ms`: `wait_for_persistence_idle_since` (async block-data worker drain + deferred error check)
/// - `durable_checkpoint_ms`: `flush_all_cfs` (forces durable EthrexDB state checkpoint + SST flush; verifies `inline_merkle_v2_durable_head_block` equals final block)
async fn run_e2e_pass(
    config: &BenchConfig,
    genesis: &Genesis,
    blocks: &[GeneratedBlock],
    parallel: bool,
    pass_label: &str,
) -> Result<E2ePassResult> {
    let effective_parallel = parallel && cfg!(feature = "rayon") && !config.workload.osaka();
    let (opened, genesis_hash) = init_store(config, genesis, pass_label).await?;
    let opts = if effective_parallel {
        parallel_blockchain_options()
    } else {
        sequential_blockchain_options()
    };
    #[cfg(feature = "bench-profile")]
    let opts = BlockchainOptions {
        perf_logs_enabled: true,
        ..opts
    };
    #[cfg(feature = "bench-profile")]
    let mut profiles = Vec::with_capacity(config.blocks);
    let blockchain = Blockchain::new(opened.store.clone(), opts);

    let mut parent_hash = genesis_hash;
    let mut pipeline_ms = Vec::with_capacity(config.blocks);
    let mut fcu_ms = Vec::with_capacity(config.blocks);
    let mut state_roots = Vec::with_capacity(config.blocks);
    let mut receipts_roots = Vec::with_capacity(config.blocks);
    let mut persist_epoch_before_measured = opened.store.persistence_error_epoch();
    #[cfg(feature = "cpu-profile")]
    let mut profiler = None;

    for (idx, item) in blocks.iter().enumerate() {
        if idx == config.warmup_blocks {
            // Drain warmup persistence and checkpoint warmup state before starting the measured
            // window so warmup I/O does not bleed into measured persistence or checkpoint timings.
            opened
                .store
                .wait_for_persistence_idle_since(persist_epoch_before_measured)
                .await
                .with_context(|| format!("warmup persistence drain failed in `{pass_label}`"))?;
            opened
                .store
                .flush_all_cfs()
                .with_context(|| format!("warmup durable checkpoint failed in `{pass_label}`"))?;
            persist_epoch_before_measured = opened.store.persistence_error_epoch();
            #[cfg(feature = "cpu-profile")]
            if pass_label == "par-e2e" && std::env::var_os("GIGAGAS_FOLDED").is_some() {
                profiler = Some(
                    pprof::ProfilerGuardBuilder::default()
                        .frequency(499)
                        .blocklist(&["libc", "libgcc", "libpthread", "linux-vdso"])
                        .build()?,
                );
            }
        }

        let blk = &item.block;
        let bal = item.bal.clone();
        // Clone owned input block BEFORE starting the timer so measurement excludes harness cloning.
        let blk_owned = blk.clone();

        #[cfg(feature = "bench-profile")]
        let before = {
            ImportProfile::take();
            blockchain.try_persist_stats_snapshot()
        };
        let t0 = Instant::now();
        let ret = blockchain
            .add_block_pipeline_bal(blk_owned, bal.clone())
            .with_context(|| {
                format!(
                    "pass `{pass_label}` add_block_pipeline_bal failed at block {}",
                    blk.header.number
                )
            })?;
        let elapsed_pipeline_ms = t0.elapsed().as_secs_f64() * 1_000.0;

        if effective_parallel || config.workload.osaka() {
            ensure!(
                ret.is_none(),
                "unexpected rebuilt BAL during import of block {}",
                blk.header.number
            );
        } else {
            let rebuilt_bal = ret.with_context(|| {
                format!(
                    "sequential pass `{pass_label}` at block {} did not return rebuilt BAL",
                    blk.header.number
                )
            })?;
            ensure!(
                Some(&rebuilt_bal) == bal.as_deref(),
                "sequential rebuilt BAL diverged from expected BAL at block {}",
                blk.header.number
            );
        }

        let t_fcu = Instant::now();
        apply_fork_choice(&opened.store, blk.hash(), parent_hash, genesis_hash, None)
            .await
            .map_err(|e| {
                anyhow::anyhow!(
                    "apply_fork_choice failed at block {} in pass `{pass_label}`: {e:?}",
                    blk.header.number
                )
            })?;
        let elapsed_fcu_ms = t_fcu.elapsed().as_secs_f64() * 1_000.0;
        parent_hash = blk.hash();

        if idx >= config.warmup_blocks {
            #[cfg(feature = "bench-profile")]
            {
                let mut profile = ImportProfile::take();
                let wait = Instant::now();
                opened
                    .store
                    .wait_for_persistence_idle_since(persist_epoch_before_measured)
                    .await?;
                profile.persist_wait_ms = wait.elapsed().as_secs_f64() * 1000.0;
                if let (Some(old), Some(new)) = (before, blockchain.try_persist_stats_snapshot())
                    && new.completed_blocks == old.completed_blocks + 1
                {
                    profile.persist_worker_ms = Some(new.last_block_persist.as_secs_f64() * 1000.0);
                }
                profiles.push(profile);
            }
            pipeline_ms.push(elapsed_pipeline_ms);
            fcu_ms.push(elapsed_fcu_ms);
        }
    }

    // Drain asynchronous block-data persistence and propagate any deferred flush error.
    let t_drain = Instant::now();
    opened
        .store
        .wait_for_persistence_idle_since(persist_epoch_before_measured)
        .await
        .with_context(|| format!("persistence drain failed in pass `{pass_label}`"))?;
    let persistence_drain_ms = t_drain.elapsed().as_secs_f64() * 1_000.0;
    #[cfg(feature = "bench-profile")]
    let persistence_drain_ms =
        persistence_drain_ms + profiles.iter().map(|p| p.persist_wait_ms).sum::<f64>();

    // Force a durable on-disk EthrexDB state checkpoint + column-family flush so durable state
    // write cost is measured explicitly even for runs shorter than the configured FCU checkpoint lag.
    let t_ckpt = Instant::now();
    opened
        .store
        .flush_all_cfs()
        .with_context(|| format!("durable checkpoint flush failed in pass `{pass_label}`"))?;
    let durable_checkpoint_ms = t_ckpt.elapsed().as_secs_f64() * 1_000.0;

    #[cfg(feature = "cpu-profile")]
    if let Some(guard) = profiler {
        use std::io::Write;
        let report = guard.report().build()?;
        drop(guard);
        ensure!(!report.data.is_empty(), "no CPU samples");
        let path = std::env::var_os("GIGAGAS_FOLDED").context("missing profile path")?;
        let mut file = std::io::BufWriter::new(std::fs::File::create_new(path)?);
        for (stack, count) in report.data {
            write!(file, "{}", stack.thread_name_or_id().replace(';', "_"))?;
            for symbol in stack.frames.iter().rev().flat_map(|f| f.iter().rev()) {
                write!(file, ";{}", symbol.name().replace(';', "_"))?;
            }
            writeln!(file, " {count}")?;
        }
        file.flush()?;
    }

    let durable_checkpoint_verified = if opened.store.is_inline_merkle_v2() {
        let last_blk = &blocks
            .last()
            .context("measured corpus must contain at least one block")?
            .block;
        let expected_durable = (
            last_blk.header.number,
            last_blk.hash(),
            last_blk.header.state_root,
        );
        let actual_durable = opened.store.inline_merkle_v2_durable_head_block();
        ensure!(
            actual_durable == Some(expected_durable),
            "durable EthrexDB checkpoint head mismatch in pass `{pass_label}`: got {actual_durable:?}, expected Some({expected_durable:?})"
        );
        true
    } else {
        false
    };

    // The importer validates the computed trie root and execution gas against the
    // generated header. Reading the header back checks persistence only. We also
    // recompute the receipt root and logs bloom from stored receipts after
    // persistence drain and durable checkpointing.
    for item in &blocks[config.warmup_blocks..] {
        let blk = &item.block;
        let stored_hdr = opened
            .store
            .get_block_header_by_hash(blk.hash())
            .context("read stored block header")?
            .with_context(|| format!("stored header missing for block {}", blk.header.number))?;
        ensure!(
            stored_hdr.state_root == blk.header.state_root,
            "state_root mismatch at block {}: got {:#x}, expected {:#x}",
            blk.header.number,
            stored_hdr.state_root,
            blk.header.state_root
        );
        ensure!(
            stored_hdr.receipts_root == blk.header.receipts_root,
            "receipts_root mismatch at block {}: got {:#x}, expected {:#x}",
            blk.header.number,
            stored_hdr.receipts_root,
            blk.header.receipts_root
        );
        ensure!(
            stored_hdr.gas_used == blk.header.gas_used,
            "gas_used mismatch at block {}: got {}, expected {}",
            blk.header.number,
            stored_hdr.gas_used,
            blk.header.gas_used
        );
        ensure!(
            stored_hdr.block_access_list_hash == blk.header.block_access_list_hash,
            "block_access_list_hash mismatch at block {}",
            blk.header.number
        );
        let stored_receipts = opened
            .store
            .get_receipts_for_block(&blk.hash())
            .await
            .with_context(|| format!("read stored receipts at block {}", blk.header.number))?;
        ensure!(
            stored_receipts.len() == blk.body.transactions.len(),
            "stored receipts count mismatch at block {}: got {}, expected {}",
            blk.header.number,
            stored_receipts.len(),
            blk.body.transactions.len()
        );
        let (recomputed_receipts_root, recomputed_bloom) =
            compute_receipts_root_and_logs_bloom(&stored_receipts, &NativeCrypto);
        ensure!(
            recomputed_receipts_root == blk.header.receipts_root
                && recomputed_bloom == blk.header.logs_bloom,
            "stored receipts root or logs bloom mismatch after drain at block {}",
            blk.header.number
        );
        state_roots.push(stored_hdr.state_root);
        receipts_roots.push(recomputed_receipts_root);
    }

    Ok(E2ePassResult {
        #[cfg(feature = "bench-profile")]
        profiles,
        pipeline_ms,
        fcu_ms,
        persistence_drain_ms,
        durable_checkpoint_ms,
        durable_checkpoint_verified,
        state_roots,
        receipts_roots,
    })
}

/// Run an exec-only pass measuring EVM execution (BAL validation + LEVM execution + receipts +
/// system calls + withdrawals) against real committed parent state (`StoreVmDatabase` +
/// `CachingDatabase`, without cross-block `FlatStateCache`), excluding Merkle trie hashing and
/// DB persistence.
async fn run_exec_only_pass(
    config: &BenchConfig,
    genesis: &Genesis,
    blocks: &[GeneratedBlock],
    parallel: bool,
    pass_label: &str,
) -> Result<Vec<f64>> {
    let effective_parallel = parallel && cfg!(feature = "rayon") && !config.workload.osaka();
    let (opened, genesis_hash) = init_store(config, genesis, pass_label).await?;
    let advance_opts = if effective_parallel {
        parallel_blockchain_options()
    } else {
        sequential_blockchain_options()
    };
    let blockchain = Blockchain::new(opened.store.clone(), advance_opts);
    let crypto: Arc<dyn ethrex_crypto::Crypto> = Arc::new(NativeCrypto);
    let persist_epoch = opened.store.persistence_error_epoch();

    let mut parent_header = opened
        .store
        .get_block_header(0)
        .context("read genesis header for exec-only pass")?
        .context("genesis header missing for exec-only pass")?;
    let mut parent_hash = genesis_hash;
    let mut exec_ms = Vec::with_capacity(config.blocks);

    for (idx, item) in blocks.iter().enumerate() {
        let blk = &item.block;
        let bal = item.bal.clone();

        // The previous advance enqueues persistence asynchronously. Drain it before
        // opening the next parent view, including at the warmup boundary. The full
        // import pass intentionally retains its normal execution/persistence overlap.
        if idx != 0 {
            opened
                .store
                .wait_for_persistence_idle_since(persist_epoch)
                .await
                .with_context(|| format!("drain before executing block {}", blk.header.number))?;
        }

        // Exercise the exact selected exec-only path during BOTH warmup and measured blocks,
        // discarding warmup timings so caches and worker pools warm identically.
        let store_db =
            StoreVmDatabase::new_with_state_view(opened.store.clone(), parent_header.clone())
                .with_context(|| {
                    format!(
                        "open StoreVmDatabase at parent block {}",
                        parent_header.number
                    )
                })?;
        let wrapped_db: DynVmDatabase = Box::new(store_db);
        let caching_db = Arc::new(CachingDatabase::new(Arc::new(wrapped_db), true));
        let mut evm = Evm::new_from_db_for_l1(caching_db, Arc::clone(&crypto));
        let queue_len = AtomicUsize::new(0);

        let t0 = Instant::now();
        let (res, ret_bal) = if effective_parallel {
            evm.execute_block_pipeline(blk, None, &queue_len, bal.clone(), true, None)
        } else {
            evm.execute_block(blk)
        }
        .with_context(|| {
            format!(
                "exec-only pass `{pass_label}` failed at block {}",
                blk.header.number
            )
        })?;
        let elapsed_ms = t0.elapsed().as_secs_f64() * 1_000.0;

        if effective_parallel || config.workload.osaka() {
            ensure!(
                ret_bal.is_none(),
                "unexpected rebuilt BAL during execution of block {}",
                blk.header.number
            );
        } else {
            let rebuilt_bal = ret_bal.with_context(|| {
                format!(
                    "sequential exec-only block {} did not return rebuilt BAL",
                    blk.header.number
                )
            })?;
            ensure!(
                Some(&rebuilt_bal) == bal.as_deref(),
                "sequential exec-only BAL diverged at block {}",
                blk.header.number
            );
        }
        ensure!(
            res.block_gas_used == blk.header.gas_used,
            "exec-only gas_used mismatch at block {}: got {}, expected {}",
            blk.header.number,
            res.block_gas_used,
            blk.header.gas_used
        );
        let (calc_receipts_root, calc_bloom) =
            compute_receipts_root_and_logs_bloom(&res.receipts, &NativeCrypto);
        ensure!(
            calc_receipts_root == blk.header.receipts_root && calc_bloom == blk.header.logs_bloom,
            "exec-only receipts_root/logs_bloom mismatch at block {}",
            blk.header.number
        );

        if idx >= config.warmup_blocks {
            exec_ms.push(elapsed_ms);
        }

        // Advance the backing store to block N outside the exec-only timer so block N+1 reads
        // committed parent state from the same storage engine.
        blockchain
            .add_block_pipeline_bal(blk.clone(), bal)
            .with_context(|| {
                format!(
                    "advance backing store at block {} in pass `{pass_label}`",
                    blk.header.number
                )
            })?;
        apply_fork_choice(&opened.store, blk.hash(), parent_hash, genesis_hash, None)
            .await
            .map_err(|e| {
                anyhow::anyhow!(
                    "apply_fork_choice failed advancing store at block {}: {e:?}",
                    blk.header.number
                )
            })?;
        parent_hash = blk.hash();
        parent_header = blk.header.clone();
    }

    opened
        .store
        .wait_for_persistence_idle_since(persist_epoch)
        .await
        .with_context(|| format!("exec-only backing store drain failed in `{pass_label}`"))?;

    Ok(exec_ms)
}

fn summarize_ms(values: &[f64]) -> (f64, f64, f64, f64, f64) {
    let total: f64 = values.iter().sum();
    let mean = if values.is_empty() {
        0.0
    } else {
        total / values.len() as f64
    };
    let mut sorted = values.to_vec();
    sorted.sort_by(|a, b| a.total_cmp(b));
    let min = sorted.first().copied().unwrap_or(0.0);
    let max = sorted.last().copied().unwrap_or(0.0);
    let median = if sorted.is_empty() {
        0.0
    } else if sorted.len() % 2 == 1 {
        sorted[sorted.len() / 2]
    } else {
        0.5 * (sorted[sorted.len() / 2 - 1] + sorted[sorted.len() / 2])
    };
    (total, mean, median, min, max)
}

fn gigagas_per_sec(gas: u64, ms: f64) -> Result<f64> {
    ensure!(
        ms.is_finite() && ms > 0.0,
        "invalid non-positive timing sample: {ms} ms"
    );
    Ok((gas as f64) / (ms / 1_000.0) / 1_000_000_000.0)
}

fn tps(txs: usize, ms: f64) -> Result<f64> {
    ensure!(
        ms.is_finite() && ms > 0.0,
        "invalid non-positive timing sample: {ms} ms"
    );
    Ok((txs as f64) / (ms / 1_000.0))
}

fn ratio_opt(numer: f64, denom: f64) -> Option<f64> {
    if numer.is_finite() && denom.is_finite() && denom > 0.0 {
        Some(numer / denom)
    } else {
        None
    }
}

/// Run the full benchmark for one workload:
/// 1. Generate deterministic, cryptographically valid blocks with fork-appropriate headers.
/// 2. Measure isolated end-to-end block import pipeline + FCU + persistence drain + durable checkpoint.
/// 3. Measure isolated exec-only execution against committed parent state.
/// 4. Optionally run a forced-sequential baseline (`--compare-sequential`) verifying 100%
///    bit-identical state roots, receipts roots, gas used, and BALs on every block.
pub async fn run_workload(config: BenchConfig) -> Result<WorkloadReport> {
    ensure!(
        !config.compare_sequential || !config.workload.osaka(),
        "--compare-sequential is unavailable for Osaka because execution already runs sequentially"
    );
    ensure!(config.blocks >= 1, "--blocks must be >= 1");
    ensure!(config.threads >= 1, "--threads must be >= 1");
    let max_txs = config.workload.max_txs_per_block();
    ensure!(
        (1..=max_txs).contains(&config.txs_per_block),
        "--txs-per-block for {} must be in 1..={max_txs}",
        config.workload.as_str()
    );
    ensure!(
        (2..=MAX_ACCOUNTS).contains(&config.accounts),
        "--accounts must be in 2..={MAX_ACCOUNTS}"
    );
    ensure!(
        (0.0..=1.0).contains(&config.conflict_ratio),
        "--conflict-ratio must be in [0.0, 1.0]"
    );
    if config.conflict_ratio > 0.0
        && matches!(
            config.workload,
            WorkloadKind::EthTransfers | WorkloadKind::Erc20Transfers
        )
    {
        ensure!(
            config.accounts >= 3,
            "--accounts must be >= 3 when --conflict-ratio > 0 for {}",
            config.workload.as_str()
        );
    }
    let total_blocks = config
        .warmup_blocks
        .checked_add(config.blocks)
        .context("warmup_blocks + blocks overflowed usize")?;
    ensure!(
        total_blocks <= MAX_TOTAL_BLOCKS,
        "warmup_blocks + blocks ({total_blocks}) exceeds maximum {MAX_TOTAL_BLOCKS}"
    );
    let total_corpus_txs = total_blocks
        .checked_mul(config.txs_per_block)
        .context("total_blocks * txs_per_block overflowed usize")?;
    ensure!(
        total_corpus_txs <= MAX_TOTAL_TXS,
        "total corpus transactions ({total_corpus_txs}) exceeds maximum {MAX_TOTAL_TXS}"
    );

    #[cfg(feature = "ethrexdb")]
    ensure_isolated_storage_env()?;

    let gen_start = Instant::now();
    let corpus = generate_corpus(
        config.workload,
        total_blocks,
        config.txs_per_block,
        config.accounts,
        config.conflict_ratio,
        config.seed,
    )
    .await?;
    let generation_ms = gen_start.elapsed().as_secs_f64() * 1_000.0;

    let e2e = run_e2e_pass(&config, &corpus.genesis, &corpus.blocks, true, "par-e2e").await?;
    let exec_ms =
        run_exec_only_pass(&config, &corpus.genesis, &corpus.blocks, true, "par-exec").await?;

    let (seq_e2e_opt, seq_exec_opt) = if config.compare_sequential {
        let se = run_e2e_pass(&config, &corpus.genesis, &corpus.blocks, false, "seq-e2e").await?;
        let sx =
            run_exec_only_pass(&config, &corpus.genesis, &corpus.blocks, false, "seq-exec").await?;
        ensure!(
            se.state_roots == e2e.state_roots && se.receipts_roots == e2e.receipts_roots,
            "state/receipts root mismatch between primary and sequential execution!"
        );
        (Some(se), Some(sx))
    } else {
        (None, None)
    };

    let measured = &corpus.blocks[config.warmup_blocks..];
    let mut total_txs: usize = 0;
    let mut total_gas: u64 = 0;
    let mut sum_unique_senders: usize = 0;
    let mut sum_sender_reuse_txs: usize = 0;
    let mut sum_hot_target_txs: usize = 0;
    let mut block_metrics = Vec::with_capacity(measured.len());

    for (i, item) in measured.iter().enumerate() {
        let tx_count = item.block.body.transactions.len();
        let gas_used = item.block.header.gas_used;
        total_txs = total_txs.saturating_add(tx_count);
        total_gas = total_gas.saturating_add(gas_used);
        sum_unique_senders = sum_unique_senders.saturating_add(item.stats.unique_senders);
        sum_sender_reuse_txs = sum_sender_reuse_txs.saturating_add(item.stats.sender_reuse_txs);
        sum_hot_target_txs = sum_hot_target_txs.saturating_add(item.stats.hot_target_txs);

        let b_exec_ms = exec_ms[i];
        let b_pipeline_ms = e2e.pipeline_ms[i];
        let b_fcu_ms = e2e.fcu_ms[i];
        block_metrics.push(BlockMetrics {
            #[cfg(feature = "bench-profile")]
            profile: e2e.profiles[i],
            block_number: item.block.header.number,
            tx_count,
            unique_senders: item.stats.unique_senders,
            sender_reuse_txs: item.stats.sender_reuse_txs,
            hot_target_txs: item.stats.hot_target_txs,
            gas_used,
            exec_ms: b_exec_ms,
            e2e_pipeline_ms: b_pipeline_ms,
            e2e_fcu_ms: b_fcu_ms,
            exec_gigagas_per_sec: gigagas_per_sec(gas_used, b_exec_ms)?,
            e2e_pipeline_gigagas_per_sec: gigagas_per_sec(gas_used, b_pipeline_ms)?,
            state_root: format!("{:#x}", e2e.state_roots[i]),
            receipts_root: format!("{:#x}", e2e.receipts_roots[i]),
            seq_exec_ms: seq_exec_opt.as_ref().map(|v| v[i]),
            seq_e2e_pipeline_ms: seq_e2e_opt.as_ref().map(|v| v.pipeline_ms[i]),
            seq_e2e_fcu_ms: seq_e2e_opt.as_ref().map(|v| v.fcu_ms[i]),
        });
    }

    let (total_exec_ms, mean_exec_ms, median_exec_ms, min_exec_ms, max_exec_ms) =
        summarize_ms(&exec_ms);
    let (
        total_e2e_pipeline_ms,
        mean_e2e_pipeline_ms,
        median_e2e_pipeline_ms,
        min_e2e_pipeline_ms,
        max_e2e_pipeline_ms,
    ) = summarize_ms(&e2e.pipeline_ms);
    let total_e2e_fcu_ms: f64 = e2e.fcu_ms.iter().sum();
    let total_e2e_durable_ms = total_e2e_pipeline_ms
        + total_e2e_fcu_ms
        + e2e.persistence_drain_ms
        + e2e.durable_checkpoint_ms;

    let report_speedups = cfg!(feature = "rayon") && !config.workload.osaka();
    let sequential = match (seq_e2e_opt, seq_exec_opt) {
        (Some(se), Some(sx)) => {
            let (total_seq_exec_ms, mean_seq_exec_ms, _, _, _) = summarize_ms(&sx);
            let (total_seq_e2e_pipeline_ms, mean_seq_e2e_pipeline_ms, _, _, _) =
                summarize_ms(&se.pipeline_ms);
            let total_seq_e2e_fcu_ms: f64 = se.fcu_ms.iter().sum();
            let total_seq_e2e_durable_ms = total_seq_e2e_pipeline_ms
                + total_seq_e2e_fcu_ms
                + se.persistence_drain_ms
                + se.durable_checkpoint_ms;
            Some(SequentialComparison {
                total_seq_exec_ms,
                total_seq_e2e_pipeline_ms,
                total_seq_e2e_fcu_ms,
                seq_e2e_persistence_drain_ms: se.persistence_drain_ms,
                seq_e2e_durable_checkpoint_ms: se.durable_checkpoint_ms,
                total_seq_e2e_durable_ms,
                mean_seq_exec_ms,
                mean_seq_e2e_pipeline_ms,
                seq_exec_gigagas_per_sec: gigagas_per_sec(total_gas, total_seq_exec_ms)?,
                seq_e2e_pipeline_gigagas_per_sec: gigagas_per_sec(
                    total_gas,
                    total_seq_e2e_pipeline_ms,
                )?,
                seq_e2e_durable_gigagas_per_sec: gigagas_per_sec(
                    total_gas,
                    total_seq_e2e_durable_ms,
                )?,
                seq_exec_tps: tps(total_txs, total_seq_exec_ms)?,
                seq_e2e_pipeline_tps: tps(total_txs, total_seq_e2e_pipeline_ms)?,
                seq_e2e_durable_tps: tps(total_txs, total_seq_e2e_durable_ms)?,
                exec_speedup: report_speedups
                    .then(|| ratio_opt(total_seq_exec_ms, total_exec_ms))
                    .flatten(),
                e2e_pipeline_speedup: report_speedups
                    .then(|| ratio_opt(total_seq_e2e_pipeline_ms, total_e2e_pipeline_ms))
                    .flatten(),
                e2e_durable_speedup: report_speedups
                    .then(|| ratio_opt(total_seq_e2e_durable_ms, total_e2e_durable_ms))
                    .flatten(),
                state_roots_matched: true,
            })
        }
        _ => None,
    };

    let measured_f64 = measured.len().max(1) as f64;
    let verification = VerificationSummary {
        e2e_state_roots_verified: true,
        e2e_receipts_recomputed_verified: true,
        e2e_persistence_drained: true,
        e2e_durable_checkpoint_verified: e2e.durable_checkpoint_verified,
        exec_only_receipts_and_gas_verified: true,
        sequential_parity_verified: sequential.as_ref().map(|s| s.state_roots_matched),
    };

    Ok(WorkloadReport {
        workload: config.workload,
        hardware: HardwareInfo {
            parallel_bal_enabled: report_speedups,
            ..detect_hardware(config.threads)
        },
        verification,
        config,
        total_measured_blocks: measured.len(),
        total_txs,
        total_gas,
        mean_unique_senders_per_block: sum_unique_senders as f64 / measured_f64,
        mean_sender_reuse_txs_per_block: sum_sender_reuse_txs as f64 / measured_f64,
        mean_hot_target_txs_per_block: sum_hot_target_txs as f64 / measured_f64,
        generation_ms,
        total_exec_ms,
        total_e2e_pipeline_ms,
        total_e2e_fcu_ms,
        e2e_persistence_drain_ms: e2e.persistence_drain_ms,
        e2e_durable_checkpoint_ms: e2e.durable_checkpoint_ms,
        total_e2e_durable_ms,
        mean_exec_ms,
        median_exec_ms,
        min_exec_ms,
        max_exec_ms,
        mean_e2e_pipeline_ms,
        median_e2e_pipeline_ms,
        min_e2e_pipeline_ms,
        max_e2e_pipeline_ms,
        exec_gigagas_per_sec: gigagas_per_sec(total_gas, total_exec_ms)?,
        e2e_pipeline_gigagas_per_sec: gigagas_per_sec(total_gas, total_e2e_pipeline_ms)?,
        e2e_durable_gigagas_per_sec: gigagas_per_sec(total_gas, total_e2e_durable_ms)?,
        exec_tps: tps(total_txs, total_exec_ms)?,
        e2e_pipeline_tps: tps(total_txs, total_e2e_pipeline_ms)?,
        e2e_durable_tps: tps(total_txs, total_e2e_durable_ms)?,
        process_peak_rss_mib: read_peak_rss_mib(),
        sequential,
        blocks: block_metrics,
    })
}

#[cfg(test)]
#[tokio::test]
async fn osaka_pipeline_rejects_incorrect_state_root() -> Result<()> {
    use ethrex_blockchain::error::{ChainError, InvalidBlockError};

    let mut cfg = crate::tests::small_config(WorkloadKind::OsakaCold, 0.0);
    cfg.warmup_blocks = 0;
    cfg.blocks = 1;
    cfg.compare_sequential = false;
    let mut corpus = generate_corpus(cfg.workload, 1, 4, 16, 0.0, cfg.seed).await?;
    let header = &mut corpus.blocks[0].block.header;
    header.state_root.0[0] ^= 1;
    header.hash.take();
    let err = run_e2e_pass(&cfg, &corpus.genesis, &corpus.blocks, true, "wrong-root")
        .await
        .err()
        .expect("import must reject a forged state root");
    assert!(
        matches!(
            err.downcast_ref::<ChainError>(),
            Some(ChainError::InvalidBlock(
                InvalidBlockError::StateRootMismatch
            ))
        ),
        "unexpected import failure: {err:#}"
    );
    Ok(())
}
