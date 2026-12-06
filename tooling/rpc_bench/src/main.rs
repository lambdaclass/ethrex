use anyhow::Result;
use clap::{Parser, Subcommand};

use ethrex_rpc_bench::{bench, compare, harvest, ws};

/// Open-loop JSON-RPC and WebSocket benchmark for ethrex.
#[derive(Parser)]
#[command(name = "ethrex-rpc-bench", version)]
struct Cli {
    /// Runtime worker threads for the load generator. Keep it small when the node runs
    /// on the same machine, so the generator does not steal the node's cores.
    #[arg(long, global = true, default_value_t = 4)]
    threads: usize,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Build a validated workload from a synced node.
    Harvest(harvest::HarvestArgs),
    /// Replay a workload open-loop: a per-target rate sweep or a weighted mix.
    Bench(Box<bench::BenchArgs>),
    /// Measure WebSocket subscription fan-out and head-of-line blocking.
    WsBench(ws::WsArgs),
    /// Compare two reports side by side.
    Compare(compare::CompareArgs),
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(cli.threads.max(1))
        .enable_all()
        .build()?;
    runtime.block_on(async move {
        match cli.command {
            Command::Harvest(args) => harvest::run(args).await,
            Command::Bench(args) => bench::run(*args).await,
            Command::WsBench(args) => ws::run(args).await,
            Command::Compare(args) => compare::run(args),
        }
    })
}
