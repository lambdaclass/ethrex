#![forbid(unsafe_code)]
#![deny(clippy::unwrap_used)]

use std::path::PathBuf;

use anyhow::{Context, Result, ensure};
use clap::{Parser, ValueEnum};
use ethrex_gigagas_bench::{
    BenchConfig, MAX_ACCOUNTS, MAX_TOTAL_BLOCKS, MAX_TOTAL_TXS, WorkloadKind, WorkloadReport,
    run_workload,
};
use serde::Serialize;

#[cfg(all(feature = "jemalloc", not(target_env = "msvc")))]
#[global_allocator]
static ALLOC: tikv_jemallocator::Jemalloc = tikv_jemallocator::Jemalloc;

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum CliWorkload {
    #[value(name = "eth-transfers")]
    EthTransfers,
    #[value(name = "erc20-transfers")]
    Erc20Transfers,
    #[value(name = "mixed-defi")]
    MixedDefi,
    #[value(name = "sha256")]
    Sha256,
    OsakaMixed,
    OsakaCold,
    OsakaChurn,
    OsakaJumpStatic,
    OsakaJumpComputed,
    OsakaDirty,
    OsakaDelegateOnce,
    OsakaDelegated,
    OsakaCalls,
    OsakaNested,

    #[value(name = "all")]
    All,
}

impl CliWorkload {
    fn expand(self) -> Vec<WorkloadKind> {
        match self {
            CliWorkload::EthTransfers => vec![WorkloadKind::EthTransfers],
            CliWorkload::Erc20Transfers => vec![WorkloadKind::Erc20Transfers],
            CliWorkload::MixedDefi => vec![WorkloadKind::MixedDefi],
            CliWorkload::Sha256 => vec![WorkloadKind::Sha256],
            CliWorkload::OsakaMixed => vec![WorkloadKind::OsakaMixed],
            CliWorkload::OsakaChurn => vec![WorkloadKind::OsakaChurn],
            CliWorkload::OsakaCold => vec![WorkloadKind::OsakaCold],
            CliWorkload::OsakaJumpStatic => vec![WorkloadKind::OsakaJumpStatic],
            CliWorkload::OsakaJumpComputed => vec![WorkloadKind::OsakaJumpComputed],
            CliWorkload::OsakaDirty => vec![WorkloadKind::OsakaDirty],
            CliWorkload::OsakaDelegateOnce => vec![WorkloadKind::OsakaDelegateOnce],
            CliWorkload::OsakaDelegated => vec![WorkloadKind::OsakaDelegated],
            CliWorkload::OsakaCalls => vec![WorkloadKind::OsakaCalls],
            CliWorkload::OsakaNested => vec![WorkloadKind::OsakaNested],
            CliWorkload::All => WorkloadKind::ALL.to_vec(),
        }
    }
}

/// Reproducible Osaka and Amsterdam Gigagas/s benchmark for ethrex + EthrexDB v6.
#[derive(Debug, Parser)]
#[command(name = "ethrex-gigagas-bench", version, about)]
struct Cli {
    /// Workload profile to benchmark.
    #[arg(long, value_enum, default_value_t = CliWorkload::All)]
    workload: CliWorkload,

    /// Number of measured blocks per workload.
    #[arg(long, default_value_t = 5)]
    blocks: usize,

    /// Number of untimed warmup blocks before measurement.
    #[arg(long, default_value_t = 1)]
    warmup_blocks: usize,

    /// Number of signed EIP-1559 transactions per block (defaults to 4000, or to what a block of the
    /// workload holds if that is less).
    #[arg(long)]
    txs_per_block: Option<usize>,

    /// Total funded benchmark accounts (defaults to max(2 * txs_per_block + 1, 1024) for disjoint pairs + treasury).
    #[arg(long)]
    accounts: Option<usize>,

    /// Fraction of hot-target transactions in [0.0, 1.0] (defaults to 0.0 for transfers, 0.25 for mixed-defi).
    #[arg(long)]
    conflict_ratio: Option<f64>,

    /// Number of Rayon execution worker threads.
    #[arg(long)]
    threads: Option<usize>,

    /// Amsterdam only. Also run a forced-sequential baseline and verify bit-identical state roots + report speedup.
    #[arg(long, default_value_t = false)]
    compare_sequential: bool,

    /// Deterministic seed for account keys and transaction generation.
    #[arg(long, default_value_t = 2026)]
    seed: u64,

    /// EthrexDB page cache size in MiB.
    #[arg(long, default_value_t = 512)]
    cache_mib: usize,

    /// FlatStateCache budget in MiB.
    #[arg(long, default_value_t = 256)]
    flat_cache_mib: usize,

    /// Optional base directory for isolated temporary EthrexDB datadirs (defaults to system tempdir).
    #[arg(long)]
    datadir: Option<PathBuf>,

    /// Emit machine-readable JSON output instead of human-readable tables.
    #[arg(long, default_value_t = false)]
    json: bool,
}

#[derive(Serialize)]
struct JsonOutput {
    reports: Vec<WorkloadReport>,
}

fn fmt_speedup(speedup: Option<f64>) -> String {
    match speedup {
        Some(s) => format!("{s:.2}x speedup"),
        None => "n/a (sequential)".to_string(),
    }
}

fn print_report(report: &WorkloadReport) {
    let hw = &report.hardware;
    let mode_prefix = if hw.parallel_bal_enabled {
        "BAL Parallel"
    } else {
        "Sequential"
    };
    println!();
    println!(
        "=== ethrex-gigagas-bench :: {} ===",
        report.workload.as_str()
    );
    println!(
        "Hardware  : {} | {} logical CPUs | {} Rayon threads (req={}) | storage={} | bal_parallel={} | sender_cache={}",
        hw.cpu_model,
        hw.logical_cpus,
        hw.rayon_threads,
        hw.threads_requested,
        hw.storage_engine,
        hw.parallel_bal_enabled,
        hw.sender_cache_mode,
    );
    println!(
        "Workload  : {} measured blocks (+{} warmup) | {} txs/blk ({} total, {:.0} uniq senders, {:.0} reused, {:.0} hot-target) | {:.2} Mgas/blk | gen={:.1} ms",
        report.total_measured_blocks,
        report.config.warmup_blocks,
        report.config.txs_per_block,
        report.total_txs,
        report.mean_unique_senders_per_block,
        report.mean_sender_reuse_txs_per_block,
        report.mean_hot_target_txs_per_block,
        (report.total_gas as f64) / (report.total_measured_blocks.max(1) as f64) / 1_000_000.0,
        report.generation_ms,
    );
    println!();
    println!(
        "{:<26} {:>10} {:>10} {:>10} {:>10} {:>20}",
        "Metric", "Gigagas/s", "TPS", "Mean (ms)", "Med (ms)", "Notes"
    );
    println!("{}", "-".repeat(92));
    println!(
        "{:<26} {:>10.4} {:>10.0} {:>10.2} {:>10.2} {:>5.2}..{:<6.2}ms",
        format!("{mode_prefix} Exec-Only"),
        report.exec_gigagas_per_sec,
        report.exec_tps,
        report.mean_exec_ms,
        report.median_exec_ms,
        report.min_exec_ms,
        report.max_exec_ms,
    );
    println!(
        "{:<26} {:>10.4} {:>10.0} {:>10.2} {:>10.2} {:>5.2}..{:<6.2}ms",
        format!("{mode_prefix} Import"),
        report.e2e_pipeline_gigagas_per_sec,
        report.e2e_pipeline_tps,
        report.mean_e2e_pipeline_ms,
        report.median_e2e_pipeline_ms,
        report.min_e2e_pipeline_ms,
        report.max_e2e_pipeline_ms,
    );
    println!(
        "{:<26} {:>10.4} {:>10.0} {:>10.2} {:>10} fcu={:.1} drn={:.1} ck={:.1}",
        format!("{mode_prefix} Durable"),
        report.e2e_durable_gigagas_per_sec,
        report.e2e_durable_tps,
        report.total_e2e_durable_ms / report.total_measured_blocks.max(1) as f64,
        "-",
        report.total_e2e_fcu_ms,
        report.e2e_persistence_drain_ms,
        report.e2e_durable_checkpoint_ms,
    );
    if let Some(seq) = &report.sequential {
        println!(
            "{:<26} {:>10.4} {:>10.0} {:>10.2} {:>10} {:>20}",
            "Sequential Exec-Only",
            seq.seq_exec_gigagas_per_sec,
            seq.seq_exec_tps,
            seq.mean_seq_exec_ms,
            "-",
            fmt_speedup(seq.exec_speedup),
        );
        println!(
            "{:<26} {:>10.4} {:>10.0} {:>10.2} {:>10} {:>20}",
            "Sequential Import",
            seq.seq_e2e_pipeline_gigagas_per_sec,
            seq.seq_e2e_pipeline_tps,
            seq.mean_seq_e2e_pipeline_ms,
            "-",
            fmt_speedup(seq.e2e_pipeline_speedup),
        );
        println!(
            "{:<26} {:>10.4} {:>10.0} {:>10.2} {:>10} {:>20}",
            "Sequential Durable",
            seq.seq_e2e_durable_gigagas_per_sec,
            seq.seq_e2e_durable_tps,
            seq.total_seq_e2e_durable_ms / report.total_measured_blocks.max(1) as f64,
            "-",
            fmt_speedup(seq.e2e_durable_speedup),
        );
        println!(
            "Verify    : state_roots={} | receipts={} | drained={} | durable_ckpt={} | seq_parity={}",
            report.verification.e2e_state_roots_verified,
            report.verification.e2e_receipts_recomputed_verified,
            report.verification.e2e_persistence_drained,
            report.verification.e2e_durable_checkpoint_verified,
            seq.state_roots_matched,
        );
    }
    if let Some(rss) = report.process_peak_rss_mib {
        println!("Proc RSS  : {:.1} MiB (process cumulative VmHWM)", rss);
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    ensure!(cli.blocks >= 1, "--blocks must be >= 1");
    let total_blocks = cli
        .warmup_blocks
        .checked_add(cli.blocks)
        .context("--warmup-blocks + --blocks overflowed usize")?;
    ensure!(
        total_blocks <= MAX_TOTAL_BLOCKS,
        "--warmup-blocks + --blocks ({total_blocks}) exceeds maximum {MAX_TOTAL_BLOCKS}"
    );
    let workloads = cli.workload.expand();
    let txs_of = |workload: WorkloadKind| {
        let default = workload.max_txs_per_block().min(4_000);
        cli.txs_per_block.unwrap_or(default)
    };
    let most_txs = workloads.iter().map(|w| txs_of(*w)).max().unwrap_or(1);
    let total_corpus_txs = total_blocks
        .checked_mul(most_txs)
        .context("total_blocks * --txs-per-block overflowed usize")?;
    ensure!(
        total_corpus_txs <= MAX_TOTAL_TXS,
        "total corpus transactions ({total_corpus_txs}) exceeds maximum {MAX_TOTAL_TXS}"
    );

    let threads = cli.threads.unwrap_or_else(|| {
        std::thread::available_parallelism()
            .map(usize::from)
            .unwrap_or(1)
    });
    ensure!(threads >= 1, "--threads must be >= 1");

    rayon::ThreadPoolBuilder::new()
        .num_threads(threads)
        .build_global()
        .context("initialize global Rayon thread pool")?;

    let default_accounts = most_txs
        .checked_mul(2)
        .and_then(|v| v.checked_add(1))
        .unwrap_or(MAX_ACCOUNTS)
        .clamp(1_024, MAX_ACCOUNTS);
    let accounts = cli.accounts.unwrap_or(default_accounts);
    ensure!(
        (2..=MAX_ACCOUNTS).contains(&accounts),
        "--accounts must be in 2..={MAX_ACCOUNTS}"
    );

    let mut reports = Vec::new();
    for workload in workloads {
        let txs_per_block = txs_of(workload);
        let max_txs = workload.max_txs_per_block();
        ensure!(
            (1..=max_txs).contains(&txs_per_block),
            "--txs-per-block for {} must be in 1..={max_txs}",
            workload.as_str()
        );
        let conflict_ratio = cli
            .conflict_ratio
            .unwrap_or_else(|| workload.default_conflict_ratio());
        let cfg = BenchConfig {
            workload,
            blocks: cli.blocks,
            warmup_blocks: cli.warmup_blocks,
            txs_per_block,
            accounts,
            conflict_ratio,
            threads,
            compare_sequential: cli.compare_sequential,
            seed: cli.seed,
            cache_mib: cli.cache_mib,
            flat_cache_mib: cli.flat_cache_mib,
            datadir: cli.datadir.clone(),
        };
        let report = run_workload(cfg).await?;
        if !cli.json {
            print_report(&report);
        }
        reports.push(report);
    }

    if cli.json {
        let rendered = serde_json::to_string_pretty(&JsonOutput { reports })
            .context("serialize JSON output")?;
        println!("{rendered}");
    }

    Ok(())
}
