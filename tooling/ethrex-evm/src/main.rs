//! `ethrex-evm`: EVM tooling binary for ethrex, mirroring geth's `evm` tool.
//!
//! Subcommands:
//! - `t8n`, a geth-compatible state transition tool used by test fillers
//!   (execution-spec-tests) to produce test fixtures through LEVM;
//! - `statetest`, a geth-compatible state-test runner with EIP-3155 tracing,
//!   used by differential fuzzers such as goevmlab.

mod statetest;
mod t8n;

use clap::{Parser, Subcommand};

#[derive(Parser)]
#[command(name = "ethrex-evm", version, about = "ethrex EVM tool")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Run a state transition and output the post-state, geth `evm t8n`
    /// compatible.
    #[command(after_help = t8n::fork::supported_forks_help())]
    T8n(t8n::T8nArgs),
    /// Run state tests and report the post-state roots, geth `evm statetest`
    /// compatible. Reads fixture paths from stdin when none is given.
    Statetest(statetest::StatetestArgs),
}

fn main() {
    let cli = Cli::parse();
    let result = match cli.command {
        Command::T8n(args) => t8n::run(args).map_err(|e| e.to_string()),
        Command::Statetest(args) => statetest::run(args),
    };
    if let Err(error) = result {
        eprintln!("error: {error}");
        std::process::exit(1);
    }
}
