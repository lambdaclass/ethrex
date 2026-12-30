#[cfg(not(feature = "l2"))]
use crate::helpers::get_block_numbers_in_cache_dir;
use crate::helpers::{collect_accounts_from_trie, get_trie_nodes_with_dummies};
use bytes::Bytes;
use ethrex_guest_program::input::ProgramInput;
use ethrex_l2_common::prover::ProofFormat;
#[cfg(feature = "l2")]
use ethrex_l2_rpc::signer::{LocalSigner, Signer};
use ethrex_rlp::decode::RLPDecode;
use ethrex_trie::{EMPTY_TRIE_HASH, InMemoryTrieDB, Nibbles, Node};
use eyre::Context;
#[cfg(feature = "l2")]
use eyre::OptionExt;
use std::{
    cmp::max,
    collections::BTreeMap,
    fmt::Display,
    path::PathBuf,
    sync::Arc,
    time::{Duration, Instant},
};

use clap::{ArgGroup, Parser, Subcommand, ValueEnum};
use ethrex_blockchain::{
    Blockchain, BlockchainOptions,
    fork_choice::apply_fork_choice,
    payload::{BuildPayloadArgs, PayloadBuildResult, create_payload},
};
use ethrex_common::{
    Address, H256, NativeCrypto, U256,
    types::{
        AccountUpdate, Block, Code, DEFAULT_BUILDER_GAS_CEIL, ELASTICITY_MULTIPLIER, Genesis,
        GenesisAccount, Receipt, Transaction,
        block_execution_witness::{GuestProgramState, RpcExecutionWitness, decode_witness_headers},
    },
    utils::keccak,
};
use ethrex_prover::BackendType;
use ethrex_rpc::EthClient;
#[cfg(not(feature = "l2"))]
use ethrex_rpc::types::block_identifier::BlockIdentifier;
use ethrex_storage::{EngineType, Store};
#[cfg(feature = "l2")]
use ethrex_storage_rollup::EngineTypeRollup;
use reqwest::Url;
#[cfg(feature = "l2")]
use std::collections::HashMap;
#[cfg(feature = "l2")]
use std::path::Path;
#[cfg(not(feature = "l2"))]
use tracing::debug;
use tracing::{info, warn};

#[cfg(feature = "l2")]
use crate::fetcher::get_batchdata;
#[cfg(not(feature = "l2"))]
use crate::plot_composition::analyze_and_display;
use crate::{
    cache::Cache,
    fetcher::get_blockdata,
    report::Report,
    workloads::{GenCtx, Workload, WorkloadParams},
};
use crate::{
    run::{exec, prove, run_tx},
    slack::try_send_report_to_slack,
};
use ethrex_config::networks::{
    HOODI_CHAIN_ID, MAINNET_CHAIN_ID, Network, PublicNetwork, SEPOLIA_CHAIN_ID,
};

pub const VERSION_STRING: &str = env!("CARGO_PKG_VERSION");
// 0x941e103320615d394a55708be13e45994c7d93b932b064dbcb2b511fe3254e2e is the
// private key for address 0x4417092b70a3e5f10dc504d0947dd256b965fc62, a
// pre-funded account in the local devnet genesis.
#[cfg(feature = "l2")]
const LOCAL_DEVNET_PREFUNDED_PRIVATE_KEY: &str =
    "941e103320615d394a55708be13e45994c7d93b932b064dbcb2b511fe3254e2e";

#[derive(Parser)]
#[command(name="ethrex-replay", author, version=VERSION_STRING, about, long_about = None)]
pub struct EthrexReplayCLI {
    #[command(subcommand)]
    pub command: EthrexReplayCommand,
}

#[derive(Subcommand)]
pub enum EthrexReplayCommand {
    #[cfg(not(feature = "l2"))]
    #[command(about = "Replay a single block")]
    Block(BlockOptions),
    #[cfg(not(feature = "l2"))]
    #[command(about = "Replay multiple blocks")]
    Blocks(BlocksOptions),
    #[cfg(not(feature = "l2"))]
    #[command(about = "Analyze and display the composition of one or more blocks.")]
    BlockComposition(BlockCompositionOptions),
    #[cfg(not(feature = "l2"))]
    #[command(subcommand, about = "Replay a custom block or batch")]
    Custom(CustomSubcommand),
    #[cfg(not(feature = "l2"))]
    #[command(about = "Generate binary input for ethrex guest")]
    GenerateInput(GenerateInputOptions),
    #[cfg(not(feature = "l2"))]
    #[command(about = "Replay a single transaction")]
    Transaction(TransactionOpts),
    #[cfg(feature = "l2")]
    #[command(subcommand, about = "L2 specific commands")]
    L2(L2Subcommand),
}

#[cfg(feature = "l2")]
#[derive(Subcommand)]
pub enum L2Subcommand {
    #[command(about = "Replay an L2 batch")]
    Batch(BatchOptions),
    #[command(about = "Replay an L2 block")]
    Block(BlockOptions),
    #[command(subcommand, about = "Replay a custom L2 block or batch")]
    Custom(CustomSubcommand),
    #[command(about = "Replay an L2 transaction")]
    Transaction(TransactionOpts),
}

#[cfg(not(feature = "l2"))]
#[derive(Parser)]
pub enum CacheSubcommand {
    #[command(about = "Cache a single block.")]
    Block(BlockOptions),
    #[command(about = "Cache multiple blocks.")]
    Blocks(BlocksOptions),
}

#[derive(Parser)]
pub enum CustomSubcommand {
    #[command(about = "Replay a single custom block")]
    Block(CustomBlockOptions),
    #[command(about = "Replay a single custom batch")]
    Batch(CustomBatchOptions),
}

#[derive(Parser, Clone, Default)]
pub struct CommonOptions {
    #[arg(long, value_enum, help_heading = "Replay Options")]
    pub zkvm: Option<ZKVM>,
    #[arg(long, value_enum, default_value_t = Resource::default(), help_heading = "Replay Options")]
    pub resource: Resource,
    #[arg(long, value_enum, default_value_t = Action::default(), help_heading = "Replay Options")]
    pub action: Action,
    #[arg(long = "proof", value_enum, default_value_t = ProofType::default(), help_heading = "Replay Options")]
    pub proof_type: ProofType,
    #[arg(
        long,
        short,
        help = "Enable verbose logging",
        help_heading = "Replay Options",
        required = false
    )]
    pub verbose: bool,
}

#[derive(Parser, Clone)]
#[clap(group = ArgGroup::new("data_source").required(true))]
pub struct EthrexReplayOptions {
    #[command(flatten)]
    pub common: CommonOptions,
    #[arg(long, group = "data_source", help_heading = "Replay Options")]
    pub rpc_url: Option<Url>,
    #[arg(
        long,
        group = "data_source",
        help = "use cache as input instead of fetching from RPC",
        help_heading = "Replay Options",
        requires = "network",
        conflicts_with = "cache_level"
    )]
    pub cached: bool,
    #[arg(
        long,
        help = "Network to use for replay (i.e. mainnet, sepolia, hoodi). If not specified will fetch from RPC",
        value_enum,
        help_heading = "Replay Options"
    )]
    pub network: Option<Network>,
    #[arg(
        long,
        help = "Directory to store and load cache files",
        value_parser,
        default_value = "./replay_cache",
        help_heading = "Replay Options"
    )]
    pub cache_dir: PathBuf,
    #[arg(
        long,
        default_value = "on",
        help_heading = "Replay Options",
        help = "Criteria to save a cache when fetching from RPC",
        requires = "rpc_url"
    )]
    pub cache_level: CacheLevel,
    #[arg(long, env = "SLACK_WEBHOOK_URL", help_heading = "Replay Options")]
    pub slack_webhook_url: Option<Url>,
    #[arg(
        long,
        help = "Execute with `Blockchain::add_block`, without using zkvm as backend",
        help_heading = "Replay Options",
        conflicts_with_all = ["zkvm", "proof_type"]
    )]
    pub no_zkvm: bool,
    #[arg(
        long,
        default_value_t = 1,
        help = "Number of times to repeat execution for profiling",
        help_heading = "Replay Options",
        requires = "no_zkvm"
    )]
    pub repeat: u32,
    // CAUTION
    // This flag is used to create a benchmark file that is used by our CI for
    // updating benchmarks from https://docs.ethrex.xyz/benchmarks/.
    // Do no remove it under any circumstances, unless you are refactoring how
    // we do benchmarks in CI.
    #[arg(
        long,
        help = "Generate a benchmark file named `bench_latest.json` with the latest execution rate in Mgas/s",
        help_heading = "CI Options",
        requires = "zkvm",
        default_value_t = false
    )]
    pub bench: bool,
    #[arg(
        long,
        default_value = "on",
        help_heading = "Replay Options",
        help = "Criteria to send notifications to Slack",
        requires = "slack_webhook_url"
    )]
    pub notification_level: NotificationLevel,
}

#[derive(Clone, Debug, ValueEnum)]
pub enum ZKVM {
    Jolt,
    Nexus,
    OpenVM,
    Pico,
    Risc0,
    SP1,
    Ziren,
    Zisk,
}

impl Display for ZKVM {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let s = match self {
            ZKVM::Jolt => "Jolt",
            ZKVM::Nexus => "Nexus",
            ZKVM::OpenVM => "OpenVM",
            ZKVM::Pico => "Pico",
            ZKVM::Risc0 => "RISC0",
            ZKVM::SP1 => "SP1",
            ZKVM::Ziren => "Ziren",
            ZKVM::Zisk => "ZisK",
        };
        write!(f, "{s}")
    }
}

#[derive(Clone, Debug, ValueEnum, Default)]
pub enum Resource {
    #[default]
    CPU,
    GPU,
}

impl Display for Resource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let s = match self {
            Resource::CPU => "CPU",
            Resource::GPU => "GPU",
        };
        write!(f, "{s}")
    }
}

#[derive(Clone, Debug, ValueEnum, PartialEq, Eq, Default)]
pub enum Action {
    #[default]
    Execute,
    Prove,
}

impl Display for Action {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let s = match self {
            Action::Execute => "Execute",
            Action::Prove => "Prove",
        };
        write!(f, "{s}")
    }
}

#[derive(Clone, Debug, ValueEnum, PartialEq, Eq, Default)]
pub enum ProofType {
    #[default]
    Compressed,
    Groth16,
}

impl Display for ProofType {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let s = match self {
            ProofType::Compressed => "Compressed",
            ProofType::Groth16 => "Groth16",
        };
        write!(f, "{s}")
    }
}

impl From<ProofType> for ProofFormat {
    fn from(value: ProofType) -> Self {
        match value {
            ProofType::Compressed => ProofFormat::Compressed,
            ProofType::Groth16 => ProofFormat::Groth16,
        }
    }
}

#[derive(ValueEnum, Clone, Debug, PartialEq, Eq, Default)]
pub enum CacheLevel {
    Failed,
    Off,
    #[default]
    On,
}

#[derive(ValueEnum, Clone, Debug, PartialEq, Eq, Default)]
pub enum NotificationLevel {
    #[default]
    Failed,
    Off,
    On,
}

#[derive(Parser, Clone)]
pub struct BlockOptions {
    #[arg(
        help = "Block to use. Uses the latest if not specified.",
        help_heading = "Command Options"
    )]
    pub block: Option<u64>,
    #[command(flatten)]
    pub opts: EthrexReplayOptions,
}

#[cfg(not(feature = "l2"))]
#[derive(Parser)]
#[command(group(ArgGroup::new("block_list").required(true).multiple(true).args(["blocks", "from", "endless", "cached"])))]
pub struct BlocksOptions {
    #[arg(help = "List of blocks to execute.", num_args = 1.., value_delimiter = ',', conflicts_with_all = ["from", "to"], help_heading = "Command Options")]
    blocks: Vec<u64>,
    #[arg(
        long,
        help = "Starting block. (Inclusive)",
        help_heading = "Command Options"
    )]
    from: Option<u64>,
    #[arg(
        long,
        help = "Ending block. (Inclusive)",
        requires = "from",
        help_heading = "Command Options"
    )]
    to: Option<u64>,
    #[arg(
        long,
        help = "Run blocks endlessly, starting from the specified block or the latest if not specified.",
        help_heading = "Replay Options",
        conflicts_with_all = ["blocks", "to", "cached"]
    )]
    pub endless: bool,
    #[arg(
        long,
        help = "Only fetch Ethereum proofs blocks (i.e., no L2 blocks).",
        help_heading = "Replay Options",
        conflicts_with = "blocks"
    )]
    pub only_eth_proofs_blocks: bool,
    #[command(flatten)]
    opts: EthrexReplayOptions,
}

#[derive(Parser)]
pub struct TransactionOpts {
    #[arg(help = "Transaction hash.", help_heading = "Command Options")]
    tx_hash: H256,
    #[arg(
        long,
        help = "Block number containing the transaction. Necessary in cached mode.",
        help_heading = "Command Options"
    )]
    pub block_number: Option<u64>,
    #[command(flatten)]
    opts: EthrexReplayOptions,
}

#[cfg(feature = "l2")]
#[derive(Parser)]
pub struct BatchOptions {
    #[arg(long, help = "Batch number to use.", help_heading = "Command Options")]
    batch: u64,
    #[command(flatten)]
    opts: EthrexReplayOptions,
}

#[derive(Parser)]
#[command(group(ArgGroup::new("block_size").args(["n_txs", "gas_target"]).multiple(false)))]
pub struct CustomBlockOptions {
    #[command(flatten)]
    pub common: CommonOptions,
    #[arg(
        long,
        help = "Number of transactions to include in each block.",
        help_heading = "Command Options",
        requires = "tx"
    )]
    pub n_txs: Option<u64>,
    #[arg(
        long,
        help = "Fill each block to this gas target instead of a fixed transaction count.",
        help_heading = "Command Options",
        requires = "tx"
    )]
    pub gas_target: Option<u64>,
    #[arg(
        long,
        help = "Kind of transactions to include in the block.",
        help_heading = "Command Options"
    )]
    pub tx: Option<Workload>,
    #[arg(
        long,
        default_value_t = 0,
        help = "Seed for deterministic generation: identical invocations produce identical blocks.",
        help_heading = "Command Options"
    )]
    pub seed: u64,
    #[arg(
        long,
        default_value_t = 8,
        help = "Number of seed-derived sender accounts, funded in genesis.",
        help_heading = "Command Options"
    )]
    pub n_senders: u64,
    #[arg(
        long,
        default_value_t = 1_000_000,
        help = "Per-transaction gas budget for loop workloads (keccak, mulmod, ecrecover, sstore-fresh, sload-cold).",
        help_heading = "Command Options"
    )]
    pub tx_gas: u64,
    #[arg(
        long,
        default_value_t = 1_024,
        help = "Deployed runtime size in bytes for the contract-deploy workload.",
        help_heading = "Command Options"
    )]
    pub deploy_code_size: usize,
    #[arg(
        long,
        default_value_t = 100_000,
        help = "Pre-seeded storage slots for the sload-cold workload.",
        help_heading = "Command Options"
    )]
    pub prestate_slots: u64,
    #[arg(
        long,
        help = "Save the serialized ProgramInput to this file.",
        help_heading = "Command Options"
    )]
    pub save_program_input: Option<PathBuf>,
    #[arg(
        long,
        help = "Reuse a previously generated custom block from the cache instead of regenerating it.",
        help_heading = "Replay Options"
    )]
    pub cached: bool,
    #[arg(
        long,
        help = "Execute with `Blockchain::add_block`, without using zkvm as backend",
        help_heading = "Replay Options",
        conflicts_with_all = ["zkvm", "proof_type"]
    )]
    pub no_zkvm: bool,
    #[arg(
        long,
        default_value_t = 1,
        help = "Number of times to repeat execution for profiling",
        help_heading = "Replay Options",
        requires = "no_zkvm"
    )]
    pub repeat: u32,
    #[arg(
        long,
        help = "Generate a benchmark file named `bench_latest.json` with the latest execution rate in Mgas/s",
        help_heading = "CI Options",
        requires = "zkvm",
        default_value_t = false
    )]
    pub bench: bool,
    #[arg(
        long,
        help = "Directory to store and load cache files",
        value_parser,
        default_value = "./replay_cache",
        help_heading = "Replay Options"
    )]
    pub cache_dir: PathBuf,
}

#[derive(Parser)]
pub struct CustomBatchOptions {
    #[arg(
        long,
        help = "Number of blocks to include in the batch.",
        help_heading = "Command Options"
    )]
    n_blocks: u64,
    #[command(flatten)]
    block_opts: CustomBlockOptions,
}

#[derive(Parser)]
#[command(group(ArgGroup::new("block_list").required(true).multiple(true).args(["block", "blocks", "from"])))]
pub struct GenerateInputOptions {
    #[arg(
        long,
        conflicts_with_all = ["blocks", "from", "to"],
        help = "Block to generate input for",
        help_heading = "Command Options"
    )]
    block: Option<u64>,
    #[arg(long, help = "List of blocks to execute.", num_args = 1.., value_delimiter = ',', conflicts_with_all = ["block", "from", "to"], help_heading = "Command Options")]
    blocks: Vec<u64>,
    #[arg(
        long,
        conflicts_with_all = ["blocks", "block"],
        help = "Starting block. (Inclusive)",
        help_heading = "Command Options"
    )]
    from: Option<u64>,
    #[arg(
        long,
        conflicts_with_all = ["blocks", "block"],
        help = "Ending block. (Inclusive)",
        requires = "from",
        help_heading = "Command Options"
    )]
    to: Option<u64>,
    #[arg(
        long,
        help = "Directory to store the generated input",
        value_parser,
        default_value = "./generated_inputs",
        help_heading = "Replay Options"
    )]
    output_dir: PathBuf,
    #[arg(
        long,
        help = "RPC provider to fetch data from",
        help_heading = "Replay Options"
    )]
    rpc_url: Url,
}

#[cfg(not(feature = "l2"))]
#[derive(Parser)]
#[command(
    group(ArgGroup::new("block_mode").args(["block", "from"])),
    group(ArgGroup::new("data_source").required(true).args(["rpc_url", "cached"])),
)]
pub struct BlockCompositionOptions {
    #[arg(
        help = "Single block number to analyze.",
        conflicts_with_all = ["from", "to"],
        help_heading = "Command Options"
    )]
    pub block: Option<u64>,
    #[arg(
        long,
        help = "Starting block for range analysis. (Inclusive)",
        conflicts_with = "block",
        help_heading = "Command Options"
    )]
    pub from: Option<u64>,
    #[arg(
        long,
        help = "Ending block for range analysis. (Inclusive)",
        requires = "from",
        conflicts_with = "block",
        help_heading = "Command Options"
    )]
    pub to: Option<u64>,
    #[arg(long, group = "data_source", help_heading = "Data Source")]
    pub rpc_url: Option<Url>,
    #[arg(
        long,
        group = "data_source",
        help = "Use cache as input instead of fetching from RPC.",
        requires = "network",
        help_heading = "Data Source"
    )]
    pub cached: bool,
    #[arg(
        long,
        help = "Network to use (required with --cached).",
        value_enum,
        help_heading = "Data Source"
    )]
    pub network: Option<Network>,
    #[arg(
        long,
        help = "Directory to load cache files from.",
        default_value = "./replay_cache",
        help_heading = "Data Source"
    )]
    pub cache_dir: PathBuf,
    #[arg(
        long,
        help = "Directory where SVG charts are saved.",
        default_value = ".",
        help_heading = "Output Options"
    )]
    pub output_dir: PathBuf,
}

impl EthrexReplayCommand {
    pub async fn run(self) -> eyre::Result<()> {
        match self {
            #[cfg(not(feature = "l2"))]
            Self::Block(block_opts) => replay_block(block_opts.clone()).await?,
            #[cfg(not(feature = "l2"))]
            Self::Blocks(BlocksOptions {
                mut blocks,
                from,
                to,
                endless,
                only_eth_proofs_blocks,
                opts,
            }) => {
                // Necessary checks for running cached blocks only.
                if opts.cached && blocks.is_empty() {
                    if from.is_none() && to.is_none() {
                        let network = opts.network.clone().unwrap(); // enforced by clap
                        let dir = opts.cache_dir.clone();

                        info!("Running all {} blocks inside `{}`", network, dir.display());
                        // In order not to repeat code, this just fills the blocks variable so that they are run afterwards.
                        blocks = get_block_numbers_in_cache_dir(&dir, &network)?;
                        info!("Found {} cached blocks: {:?}", blocks.len(), blocks);
                    } else if from.is_none() ^ to.is_none() {
                        return Err(eyre::Error::msg(
                            "Either both `from` and `to` must be specified, or neither.",
                        ));
                    }
                }

                // Case ethrex-replay blocks n,...,m
                if !blocks.is_empty() {
                    blocks.sort();

                    for block in blocks.clone() {
                        info!(
                            "{} block: {block}",
                            if opts.common.action == Action::Execute {
                                "Executing"
                            } else {
                                "Proving"
                            }
                        );

                        Box::pin(async {
                            Self::Block(BlockOptions {
                                block: Some(block),
                                opts: opts.clone(),
                            })
                            .run()
                            .await
                        })
                        .await?;
                    }

                    return Ok(());
                }

                // It will only be used in case from or to weren't specified or in endless mode. We can unwrap as cached mode won't reach those places.
                let maybe_rpc = opts.rpc_url.as_ref();

                let from = match from {
                    // Case --from is set
                    // * --endless and --to cannot be set together (constraint by clap).
                    // * If --endless is set, we start from --from and keep checking for new blocks
                    // * If --to is set, we run from --from to --to and stop
                    Some(from) => from,
                    // Case --from is not set
                    // * If we reach this point, --endless must be set (constraint by clap)
                    None => {
                        fetch_latest_block_number(
                            maybe_rpc.unwrap().clone(),
                            only_eth_proofs_blocks,
                        )
                        .await?
                    }
                };

                let to = match to {
                    // Case --to is set
                    // * If we reach this point, --from must be set and --endless is not set (constraint by clap)
                    Some(to) => to,
                    // Case --to is not set
                    // * If we reach this point, --from or --endless must be set (constraint by clap)
                    None => {
                        fetch_latest_block_number(
                            maybe_rpc.unwrap().clone(),
                            only_eth_proofs_blocks,
                        )
                        .await?
                    }
                };

                if from > to {
                    return Err(eyre::Error::msg(
                        "starting point can't be greater than ending point",
                    ));
                }

                let mut block_to_replay = from;
                let mut last_block_to_replay = to;

                while block_to_replay <= last_block_to_replay {
                    if only_eth_proofs_blocks && block_to_replay % 100 != 0 {
                        block_to_replay += 1;

                        // Case --endless is set, we want to update the `to` so
                        // we can keep checking for new blocks
                        if endless && block_to_replay > last_block_to_replay {
                            last_block_to_replay = fetch_latest_block_number(
                                maybe_rpc.unwrap().clone(),
                                only_eth_proofs_blocks,
                            )
                            .await?;

                            tokio::time::sleep(Duration::from_secs(1)).await;
                        }

                        continue;
                    }

                    Box::pin(async {
                        Self::Block(BlockOptions {
                            block: Some(block_to_replay),
                            opts: opts.clone(),
                        })
                        .run()
                        .await
                    })
                    .await?;

                    block_to_replay += 1;

                    // Case --endless is set, we want to update the `to` so
                    // we can keep checking for new blocks
                    while endless && block_to_replay > last_block_to_replay {
                        last_block_to_replay = fetch_latest_block_number(
                            maybe_rpc.unwrap().clone(),
                            only_eth_proofs_blocks,
                        )
                        .await?;

                        tokio::time::sleep(Duration::from_secs(1)).await;
                    }
                }
            }
            #[cfg(not(feature = "l2"))]
            Self::Custom(CustomSubcommand::Block(block_opts)) => {
                Box::pin(async move {
                    Self::Custom(CustomSubcommand::Batch(CustomBatchOptions {
                        n_blocks: 1,
                        block_opts,
                    }))
                    .run()
                    .await
                })
                .await?;
            }
            #[cfg(not(feature = "l2"))]
            Self::Custom(CustomSubcommand::Batch(CustomBatchOptions {
                n_blocks,
                block_opts,
            })) => {
                // Custom blocks are built in-process: there is no data source,
                // so the data-source-related options stay disabled.
                let opts = EthrexReplayOptions {
                    rpc_url: None,
                    cached: false,
                    no_zkvm: block_opts.no_zkvm,
                    repeat: block_opts.repeat,
                    cache_level: CacheLevel::default(),
                    common: block_opts.common.clone(),
                    slack_webhook_url: None,
                    bench: block_opts.bench,
                    cache_dir: block_opts.cache_dir.clone(),
                    network: None,
                    notification_level: NotificationLevel::default(),
                };

                replay_custom_l1_blocks(max(1, n_blocks), block_opts, opts).await?;
            }
            #[cfg(not(feature = "l2"))]
            Self::Transaction(opts) => replay_transaction(opts).await?,
            #[cfg(not(feature = "l2"))]
            Self::BlockComposition(opts) => {
                let (start, end) = match (opts.block, opts.from) {
                    (Some(block), _) => (block, block),
                    (_, Some(from)) => (from, opts.to.unwrap_or(from)),
                    _ => {
                        return Err(eyre::Error::msg(
                            "Either a block number or --from must be specified.",
                        ));
                    }
                };

                if start > end {
                    return Err(eyre::Error::msg(
                        "starting block can't be greater than ending block",
                    ));
                }

                let blocks = if opts.cached {
                    let network = opts.network.as_ref().unwrap(); // enforced by clap
                    let mut blocks = vec![];
                    for block_number in start..=end {
                        let file_name =
                            crate::cache::get_block_cache_file_name(network, block_number, None);
                        let cache = Cache::load(&opts.cache_dir, &file_name)?;
                        blocks.extend(cache.blocks);
                    }
                    blocks
                } else {
                    let rpc_url = opts.rpc_url.as_ref().unwrap(); // enforced by clap
                    let eth_client = EthClient::new(rpc_url.clone())?;
                    info!(
                        "Fetching blocks from RPC: {start} to {end} ({} blocks)",
                        end - start + 1
                    );
                    let mut blocks = vec![];
                    for block_number in start..=end {
                        debug!("Fetching block {block_number}");
                        let rpc_block = eth_client
                            .get_block_by_number(BlockIdentifier::Number(block_number), true)
                            .await?;

                        let block = rpc_block.try_into().map_err(|e| {
                            eyre::eyre!("Failed to convert rpc block to block: {}", e)
                        })?;

                        blocks.push(block);
                    }
                    blocks
                };

                analyze_and_display(&blocks, &opts.output_dir)?;
            }
            #[cfg(not(feature = "l2"))]
            Self::GenerateInput(GenerateInputOptions {
                block,
                blocks,
                from,
                to,
                output_dir,
                rpc_url,
            }) => {
                let opts = EthrexReplayOptions {
                    common: CommonOptions::default(),
                    rpc_url: Some(rpc_url.clone()),
                    cached: false,
                    network: None,
                    cache_dir: PathBuf::from("./replay_cache"),
                    cache_level: CacheLevel::Off,
                    slack_webhook_url: None,
                    no_zkvm: false,
                    repeat: 1,
                    bench: false,
                    notification_level: NotificationLevel::Off,
                };

                if !output_dir.exists() {
                    std::fs::create_dir_all(&output_dir)?;
                }

                let blocks_to_process: Vec<u64> = if !blocks.is_empty() {
                    blocks
                } else if let Some(block) = block {
                    vec![block]
                } else {
                    let from = from.ok_or_else(|| {
                        eyre::eyre!("Either block, blocks, or from must be specified")
                    })?;
                    let to = match to {
                        Some(to) => to,
                        None => fetch_latest_block_number(rpc_url.clone(), false).await?,
                    };
                    (from..=to).collect()
                };

                for block in &blocks_to_process {
                    let (cache, network) = get_blockdata(opts.clone(), Some(*block)).await?;

                    let program_input = crate::run::get_l1_input(cache)?;

                    let input_output_path =
                        output_dir.join(format!("ethrex_{network}_{block}_input.bin"));

                    write_program_input(&input_output_path, &program_input).wrap_err_with(
                        || format!("failed to write ProgramInput for block {block} on {network}"),
                    )?;
                }

                if blocks_to_process.len() == 1 {
                    info!(
                        "Generated input for block {} in directory {}",
                        blocks_to_process[0],
                        output_dir.display()
                    );
                } else {
                    info!(
                        "Generated inputs for {} blocks in directory {}",
                        blocks_to_process.len(),
                        output_dir.display()
                    );
                }
            }
            #[cfg(feature = "l2")]
            Self::L2(L2Subcommand::Transaction(TransactionOpts {
                tx_hash,
                opts,
                block_number,
            })) => {
                replay_transaction(TransactionOpts {
                    tx_hash,
                    opts,
                    block_number,
                })
                .await?
            }
            #[cfg(feature = "l2")]
            Self::L2(L2Subcommand::Batch(BatchOptions { batch, opts })) => {
                if opts.cached {
                    unimplemented!("cached mode is not implemented yet");
                }

                let (eth_client, network) = setup_rpc(&opts).await?;

                let cache = get_batchdata(eth_client, network, batch, opts.cache_dir).await?;

                let backend = backend(&opts.common.zkvm)?;

                match opts.common.action {
                    Action::Execute => {
                        let execution_result = exec(backend, cache.clone()).await;

                        println!("Batch {batch} execution result: {execution_result:?}");
                    }
                    Action::Prove => {
                        // Always execute before proving, unless it's ZisK.
                        // This is because of ZisK's client initializing MPI, which can't be done
                        // more than once in the same process.
                        // https://docs.open-mpi.org/en/v5.0.1/man-openmpi/man3/MPI_Init_thread.3.html#description
                        #[cfg(not(feature = "zisk"))]
                        {
                            let execution_result = exec(backend, cache.clone()).await;

                            println!("Batch {batch} execution result: {execution_result:?}");
                        }

                        let proving_result =
                            prove(backend, opts.common.proof_type, cache.clone()).await;

                        println!("Batch {batch} proving result: {proving_result:?}");
                    }
                }
            }
            #[cfg(feature = "l2")]
            Self::L2(L2Subcommand::Block(block_opts)) => replay_block(block_opts).await?,
            #[cfg(feature = "l2")]
            Self::L2(L2Subcommand::Custom(CustomSubcommand::Block(block_opts))) => {
                Box::pin(async move {
                    Self::L2(L2Subcommand::Custom(CustomSubcommand::Batch(
                        CustomBatchOptions {
                            n_blocks: 1,
                            block_opts,
                        },
                    )))
                    .run()
                    .await
                })
                .await?
            }
            #[cfg(feature = "l2")]
            Self::L2(L2Subcommand::Custom(CustomSubcommand::Batch(CustomBatchOptions {
                n_blocks,
                block_opts,
            }))) => {
                let opts = EthrexReplayOptions {
                    common: block_opts.common.clone(),
                    rpc_url: Some(Url::parse("http://localhost:8545")?),
                    cached: false,
                    no_zkvm: false,
                    repeat: 1,
                    cache_level: CacheLevel::default(),
                    slack_webhook_url: None,
                    bench: false,
                    cache_dir: PathBuf::from("./replay_cache"),
                    network: None,
                    notification_level: NotificationLevel::default(),
                };

                replay_custom_l2_blocks(max(1, n_blocks), block_opts, opts).await?;
            }
        }

        Ok(())
    }
}

pub async fn setup_rpc(opts: &EthrexReplayOptions) -> eyre::Result<(EthClient, Network)> {
    let eth_client = EthClient::new(opts.rpc_url.as_ref().unwrap().clone())?;
    let chain_id = u64::try_from(eth_client.get_chain_id().await?)
        .map_err(|e| eyre::eyre!("chain id: {e}"))?;
    let network = network_from_chain_id(chain_id);
    Ok((eth_client, network))
}

fn write_program_input(output_path: &PathBuf, program_input: &ProgramInput) -> eyre::Result<()> {
    if output_path.exists() && output_path.is_dir() {
        return Err(eyre::eyre!(
            "program input path is a directory: {}",
            output_path.display()
        ));
    }

    if let Some(parent) = output_path.parent() {
        std::fs::create_dir_all(parent)?;
    }

    #[cfg(feature = "l2")]
    let serialized_program_input = rkyv::to_bytes::<rkyv::rancor::Error>(program_input)
        .wrap_err("failed to serialize ProgramInput")?;
    // The spec's `statelessInputBytes`, as they are.
    #[cfg(not(feature = "l2"))]
    let serialized_program_input = program_input;
    std::fs::write(output_path, serialized_program_input.as_slice())
        .wrap_err_with(|| format!("failed to write ProgramInput to {}", output_path.display()))?;
    Ok(())
}

async fn prepare_no_zkvm_state(cache: &Cache) -> eyre::Result<(Store, Block, String)> {
    if cache.blocks.len() > 1 {
        eyre::bail!("Cache for L1 witness should contain only one block.");
    }

    info!("Preparing Storage for execution without zkVM");

    let chain_config = cache.get_chain_config()?;
    let block = cache.blocks[0].clone();

    let decoded_headers = decode_witness_headers(&cache.witness.headers)?;
    let witness = cache.witness.clone().into_execution_witness(
        chain_config,
        cache.get_first_block_number()?,
        &decoded_headers,
        &NativeCrypto,
    )?;

    let guest_program = GuestProgramState::from_witness(witness, &NativeCrypto)?;

    // This will contain all code hashes with the corresponding bytecode
    // For the code hashes that we don't have we'll fill it with <CodeHash, Bytes::new()>
    let mut all_codes_hashed = guest_program.codes_hashed.clone();

    let mut store = Store::new("nothing", EngineType::InMemory)?;

    // - Set up state trie nodes
    let state_root = guest_program.parent_block_header.state_root;

    let all_nodes: BTreeMap<H256, Node> = cache
        .witness
        .state
        .iter()
        .filter_map(|b| {
            if b.as_ref() == [0x80] {
                return None;
            } // skip nulls
            let h = keccak(b);
            Some(Node::decode(b).map(|node| (h, node)))
        })
        .collect::<Result<_, _>>()?;

    let state_trie = InMemoryTrieDB::from_nodes(state_root, &all_nodes)?;

    let state_trie_nodes = get_trie_nodes_with_dummies(state_trie);

    let trie = store.open_direct_state_trie(EMPTY_TRIE_HASH)?;

    trie.db().put_batch(state_trie_nodes)?;

    // - Set up all storage tries for all accounts in the execution witness.
    // Witnesses no longer populate `keys` (removed from the RPC spec), so
    // discover accounts by walking the state trie over the witness nodes.
    let mut accounts = Vec::new();
    if let Some(root) = all_nodes.get(&state_root) {
        collect_accounts_from_trie(root, Nibbles::default(), &mut accounts, &all_nodes);
    }

    for (hashed_address, account_state) in accounts {
        // If code hash of account isn't present insert empty code so that if not found the execution doesn't break.
        all_codes_hashed
            .entry(account_state.code_hash)
            .or_insert(Code::default());

        let storage_root = account_state.storage_root;
        let Ok(storage_trie) = InMemoryTrieDB::from_nodes(storage_root, &all_nodes) else {
            continue;
        };

        let storage_trie_nodes = get_trie_nodes_with_dummies(storage_trie);

        // If there isn't any storage trie node we don't need to write anything
        if storage_trie_nodes.is_empty() {
            continue;
        }

        let storage_trie_nodes = vec![(hashed_address, storage_trie_nodes)];

        store
            .write_storage_trie_nodes_batch(storage_trie_nodes)
            .await?;
    }

    store.set_chain_config(&chain_config).await?;

    // Add codes to DB
    for (code_hash, mut code) in all_codes_hashed {
        code.hash = code_hash;
        store.add_account_code(code).await?;
    }

    // Add block headers to DB
    for (_n, header) in guest_program.block_headers.clone() {
        store.add_block_header(header.hash(), header).await?;
    }

    Ok((store, block, cache.network.to_string()))
}

async fn replay_no_zkvm(cache: Cache, opts: &EthrexReplayOptions) -> eyre::Result<Duration> {
    let b = backend(&opts.common.zkvm)?;
    if !matches!(b, BackendType::Exec) {
        eyre::bail!("Tried to execute without zkVM but backend was set to {b:?}");
    }
    if opts.common.action == Action::Prove {
        eyre::bail!("Proving not enabled without backend");
    }

    let repeat = opts.repeat;
    let mut prep_durations = Vec::with_capacity(repeat as usize);
    let mut exec_durations = Vec::with_capacity(repeat as usize);

    for i in 0..repeat {
        if repeat > 1 {
            info!("--- Run {}/{} ---", i + 1, repeat);
        }

        let prep_start = Instant::now();
        let (store, block, network) = prepare_no_zkvm_state(&cache).await?;
        let blockchain = Blockchain::new(
            store,
            BlockchainOptions {
                perf_logs_enabled: true,
                ..BlockchainOptions::default()
            },
        );
        let prep_duration = prep_start.elapsed();
        prep_durations.push(prep_duration);

        info!("Storage preparation finished in {:.2?}", prep_duration);
        info!("Executing block {} on {}", block.header.number, network);

        let exec_start = Instant::now();
        blockchain.add_block_pipeline(block, None)?;
        let exec_duration = exec_start.elapsed();
        exec_durations.push(exec_duration);

        if repeat == 1 {
            info!("add_block_pipeline execution time: {:.2?}", exec_duration);
        }
    }

    if repeat > 1 {
        use crate::profiling::{RunStats, print_individual_runs};
        let prep_stats = RunStats::new(prep_durations.clone());
        let exec_stats = RunStats::new(exec_durations.clone());
        info!("=== Profiling Results ({repeat} runs) ===");
        info!("Preparation:\n{prep_stats}");
        info!("Execution (add_block_pipeline):\n{exec_stats}");
        info!("Individual runs:");
        print_individual_runs(&prep_durations, &exec_durations);
        Ok(exec_stats.median())
    } else {
        Ok(exec_durations[0])
    }
}

async fn replay_transaction(tx_opts: TransactionOpts) -> eyre::Result<()> {
    let tx_hash = tx_opts.tx_hash;

    if tx_opts.opts.cached && tx_opts.block_number.is_none() {
        return Err(eyre::Error::msg(
            "In cached mode, --block-number must be specified for transaction replay",
        ));
    }

    let cache = get_blockdata(tx_opts.opts, tx_opts.block_number).await?.0;

    let (receipt, transitions) = run_tx(cache, tx_hash).await?;

    print_receipt(receipt);

    for transition in transitions {
        print_transition(transition);
    }

    Ok(())
}

async fn replay_block(block_opts: BlockOptions) -> eyre::Result<()> {
    let opts = block_opts.opts;

    let block = block_opts.block;

    let (cache, network) = get_blockdata(opts.clone(), block).await?;

    let block =
        cache.blocks.first().cloned().ok_or_else(|| {
            eyre::Error::msg("no block found in the cache, this should never happen")
        })?;

    let backend = backend(&opts.common.zkvm)?;

    let (execution_result, proving_result) = if opts.no_zkvm {
        (Some(replay_no_zkvm(cache.clone(), &opts).await), None)
    } else {
        match opts.common.action {
            Action::Execute => {
                let execution_result = exec(backend, cache.clone()).await;

                (Some(execution_result), None)
            }
            Action::Prove => {
                // Always execute before proving, unless it's ZisK.
                // This is because of ZisK's client initializing MPI, which can't be done
                // more than once in the same process.
                // https://docs.open-mpi.org/en/v5.0.1/man-openmpi/man3/MPI_Init_thread.3.html#description
                #[cfg(not(feature = "zisk"))]
                let execution_result = Some(exec(backend, cache.clone()).await);
                #[cfg(feature = "zisk")]
                let execution_result = None;

                let proving_result = prove(backend, opts.common.proof_type, cache.clone()).await;

                (execution_result, Some(proving_result))
            }
        }
    };

    let report = Report::new_for(
        opts.common.zkvm,
        opts.common.resource,
        opts.common.action,
        block,
        network,
        execution_result,
        proving_result,
    );

    if opts.common.verbose {
        println!("{report}");
    } else {
        report.log();
    }

    match opts.notification_level {
        NotificationLevel::Failed => {
            if report.has_error() {
                try_send_report_to_slack(&report, opts.slack_webhook_url).await?;
            }
        }
        NotificationLevel::Off => {}
        NotificationLevel::On => {
            try_send_report_to_slack(&report, opts.slack_webhook_url).await?;
        }
    };

    // Decide whether or not to keep the cache when fetching data from RPC.
    if !opts.cached {
        match opts.cache_level {
            // Cache is already saved
            CacheLevel::On => {}
            // Only save the cache if the block run or proving failed
            CacheLevel::Failed => {
                if !report.has_error() {
                    cache.delete()?;
                }
            }
            // Don't keep the cache
            CacheLevel::Off => cache.delete()?,
        }
    }

    // CAUTION
    // This piece of code is used to create a benchmark file that is used by our
    // CI for updating benchmarks from https://docs.ethrex.xyz/benchmarks/.
    // Do no remove it under any circumstances, unless you are refactoring how
    // we do benchmarks in CI.
    if opts.bench {
        let benchmark_json = report.to_bench_file()?;
        let file =
            std::fs::File::create("bench_latest.json").expect("failed to create bench_latest.json");
        serde_json::to_writer(file, &benchmark_json)
            .map_err(|e| eyre::Error::msg(format!("failed to write to bench_latest.json: {e}")))?;
    }

    Ok(())
}

pub fn backend(zkvm: &Option<ZKVM>) -> eyre::Result<BackendType> {
    match zkvm {
        Some(ZKVM::SP1) => {
            #[cfg(feature = "sp1")]
            return Ok(BackendType::SP1);
            #[cfg(not(feature = "sp1"))]
            return Err(eyre::Error::msg("sp1 feature not enabled"));
        }
        Some(ZKVM::Risc0) => {
            #[cfg(feature = "risc0")]
            return Ok(BackendType::RISC0);
            #[cfg(not(feature = "risc0"))]
            return Err(eyre::Error::msg("risc0 feature not enabled"));
        }
        Some(ZKVM::Zisk) => {
            #[cfg(feature = "zisk")]
            return Ok(BackendType::ZisK);
            #[cfg(not(feature = "zisk"))]
            return Err(eyre::Error::msg("zisk feature not enabled"));
        }
        Some(_other) => Err(eyre::Error::msg(
            "Only the SP1, Risc0 and ZisK backends are supported currently",
        )),
        None => Ok(BackendType::Exec),
    }
}

pub(crate) fn network_from_chain_id(chain_id: u64) -> Network {
    match chain_id {
        MAINNET_CHAIN_ID => Network::PublicNetwork(PublicNetwork::Mainnet),
        HOODI_CHAIN_ID => Network::PublicNetwork(PublicNetwork::Hoodi),
        SEPOLIA_CHAIN_ID => Network::PublicNetwork(PublicNetwork::Sepolia),
        _ => {
            if cfg!(feature = "l2") {
                Network::L2Chain(chain_id)
            } else {
                Network::LocalDevnet
            }
        }
    }
}

fn print_transition(update: AccountUpdate) {
    println!("Account {:x}", update.address);
    if update.removed {
        println!("  Account deleted.");
    }
    if let Some(info) = update.info {
        println!("  Updated AccountInfo:");
        println!("    New balance: {}", info.balance);
        println!("    New nonce: {}", info.nonce);
        println!("    New codehash: {:#x}", info.code_hash);
        if let Some(code) = update.code {
            println!("    New code: {}", hex::encode(code.code()));
        }
    }
    if !update.added_storage.is_empty() {
        println!("  Updated Storage:");
    }
    for (key, value) in update.added_storage {
        println!("    {key:#x} = {value:#x}");
    }
}

fn print_receipt(receipt: Receipt) {
    if receipt.succeeded {
        println!("Transaction succeeded.")
    } else {
        println!("Transaction failed.")
    }
    println!("  Transaction type: {:?}", receipt.tx_type);
    println!("  Gas used: {}", receipt.cumulative_gas_used);
    if !receipt.logs.is_empty() {
        println!("  Logs: ");
    }
    for log in receipt.logs {
        let formatted_topics = log.topics.iter().map(|v| format!("{v:#x}"));
        println!(
            "    - {:#x} ({}) => {:#x}",
            log.address,
            formatted_topics.collect::<Vec<String>>().join(", "),
            log.data
        );
    }
}

pub async fn replay_custom_l1_blocks(
    n_blocks: u64,
    block_opts: CustomBlockOptions,
    opts: EthrexReplayOptions,
) -> eyre::Result<()> {
    let network = Network::LocalDevnet;

    #[cfg(not(feature = "l2"))]
    let save_program_input = block_opts.save_program_input.clone();

    let cache =
        load_or_build_custom_l1_cache(n_blocks, &block_opts, opts.cache_dir.clone()).await?;

    #[cfg(not(feature = "l2"))]
    if let Some(output_path) = save_program_input {
        let program_input = crate::run::get_l1_input(cache.clone())?;
        write_program_input(&output_path, &program_input)?;
        info!("Saved program input to {}", output_path.display());
    }

    let (execution_result, proving_result) = if opts.no_zkvm {
        (Some(replay_no_zkvm(cache.clone(), &opts).await), None)
    } else {
        let backend = backend(&opts.common.zkvm)?;

        match opts.common.action {
            Action::Execute => {
                let execution_result = exec(backend, cache.clone()).await;

                (Some(execution_result), None)
            }
            Action::Prove => {
                // Always execute before proving, unless it's ZisK.
                // This is because of ZisK's client initializing MPI, which can't be done
                // more than once in the same process.
                // https://docs.open-mpi.org/en/v5.0.1/man-openmpi/man3/MPI_Init_thread.3.html#description
                #[cfg(not(feature = "zisk"))]
                let execution_result = Some(exec(backend, cache.clone()).await);
                #[cfg(feature = "zisk")]
                let execution_result = None;

                let proving_result = prove(backend, opts.common.proof_type, cache.clone()).await;

                (execution_result, Some(proving_result))
            }
        }
    };

    let report = Report::new_for(
        opts.common.zkvm,
        opts.common.resource,
        opts.common.action,
        cache.blocks.first().cloned().ok_or_else(|| {
            eyre::Error::msg("no block found in the cache, this should never happen")
        })?,
        network,
        execution_result,
        proving_result,
    );

    if opts.common.verbose {
        println!("{report}");
    } else {
        report.log();
    }

    // Aggregate summary across the whole batch (the per-block report above
    // covers only the first block), tagged with the workload and seed.
    let total_gas: u64 = cache.blocks.iter().map(|b| b.header.gas_used).sum();
    let total_txs: usize = cache.blocks.iter().map(|b| b.body.transactions.len()).sum();
    info!(
        "Custom workload '{}' (seed {}): {} block(s), {} transaction(s), {} total gas",
        block_opts.tx.clone().unwrap_or_default().name(),
        block_opts.seed,
        cache.blocks.len(),
        total_txs,
        total_gas,
    );

    // CAUTION
    // This piece of code is used to create a benchmark file that is used by our
    // CI for updating benchmarks from https://docs.ethrex.xyz/benchmarks/.
    // Do no remove it under any circumstances, unless you are refactoring how
    // we do benchmarks in CI.
    if opts.bench {
        let benchmark_json = report.to_bench_file()?;
        let file =
            std::fs::File::create("bench_latest.json").expect("failed to create bench_latest.json");
        serde_json::to_writer(file, &benchmark_json)
            .map_err(|e| eyre::Error::msg(format!("failed to write to bench_latest.json: {e}")))?;
    }

    Ok(())
}

/// Deterministic cache file name for a custom run. Includes the workload and
/// seed so different configurations don't overwrite each other and `--cached`
/// re-runs find the exact block they generated.
pub fn custom_cache_file_name(block_opts: &CustomBlockOptions, n_blocks: u64) -> String {
    let workload = block_opts.tx.clone().unwrap_or_default();
    format!(
        "cache_custom_{}_seed{}_blocks{}.json",
        workload.name(),
        block_opts.seed,
        n_blocks
    )
}

/// Load the custom cache from disk if `--cached` is set, otherwise build it
/// (and persist it so it can be re-run with `--cached`).
pub async fn load_or_build_custom_l1_cache(
    n_blocks: u64,
    block_opts: &CustomBlockOptions,
    cache_dir: PathBuf,
) -> eyre::Result<Cache> {
    let file_name = custom_cache_file_name(block_opts, n_blocks);
    if block_opts.cached {
        info!("Loading custom block from cache {file_name}");
        return Cache::load(&cache_dir, &file_name);
    }

    let cache = build_custom_l1_cache(n_blocks, block_opts, cache_dir).await?;
    cache.write_named(&file_name)?;
    Ok(cache)
}

/// Builds the custom chain and returns the cache (blocks + witness) for it.
///
/// Genesis is enriched before the chain starts (sender funding, workload
/// injection, folded setup transactions), so every produced block contains
/// only workload transactions.
pub async fn build_custom_l1_cache(
    n_blocks: u64,
    block_opts: &CustomBlockOptions,
    cache_dir: PathBuf,
) -> eyre::Result<Cache> {
    let network = Network::LocalDevnet;
    let mut genesis = network.get_genesis()?;

    let workload = block_opts.tx.clone().unwrap_or_default();
    let params = WorkloadParams {
        tx_gas: block_opts.tx_gas,
        deploy_code_size: block_opts.deploy_code_size,
        prestate_slots: block_opts.prestate_slots,
    };

    // Block size comes from either a fixed transaction count or a gas target.
    // For a gas target we over-provision slightly and let the builder fill to
    // the (raised) gas ceiling.
    let (txs_per_block, gas_ceil) = match block_opts.gas_target {
        Some(gas_target) => {
            let estimate = workload.estimated_tx_gas(&params).max(1);
            let txs = (gas_target / estimate).max(1) + 1;
            // The block gas limit climbs at most 1/1024 per block from the
            // parent, so the genesis (block 1's parent) must already allow the
            // target. Add headroom so the target is reachable.
            let gas_ceil = gas_target + gas_target / 10;
            genesis.gas_limit = genesis.gas_limit.max(gas_ceil);
            (txs, gas_ceil)
        }
        None => {
            let txs = block_opts.n_txs.unwrap_or_default();
            // Raise the block gas limit so all requested transactions fit
            // instead of silently truncating at the default devnet limit when
            // the count is large.
            let estimated_total = txs.saturating_mul(workload.estimated_tx_gas(&params));
            let gas_ceil = DEFAULT_BUILDER_GAS_CEIL.max(estimated_total + estimated_total / 10);
            genesis.gas_limit = genesis.gas_limit.max(gas_ceil);
            (txs, gas_ceil)
        }
    };

    let mut ctx = GenCtx::new(
        genesis.config.chain_id,
        block_opts.seed,
        block_opts.n_senders,
        params,
    )?;

    if txs_per_block > 0 {
        ctx.fund_senders(&mut genesis);
        workload.prepare_genesis(&mut genesis, &ctx);

        let setup_txs = workload.setup_txs(&mut ctx).await?;
        if !setup_txs.is_empty() {
            fold_setup_into_genesis(&mut genesis, setup_txs).await?;
        }
    }

    let mut store = {
        let mut store_inner = Store::new("./", EngineType::InMemory)?;
        store_inner.add_initial_state(genesis.clone()).await?;
        store_inner
    };

    let blockchain = Arc::new(Blockchain::new(
        store.clone(),
        ethrex_blockchain::BlockchainOptions::default(),
    ));

    // Senders that signed folded setup transactions start above nonce zero.
    ctx.init_nonces(&store).await?;

    let blocks = produce_l1_blocks(
        &workload,
        &mut ctx,
        txs_per_block,
        gas_ceil,
        block_opts.gas_target.is_none(),
        blockchain.clone(),
        &mut store,
        genesis.get_block().hash(),
        genesis.timestamp + 12,
        n_blocks,
    )
    .await?;

    let execution_witness = blockchain.generate_witness_for_blocks(&blocks).await?;
    let chain_config = execution_witness.chain_config;

    Ok(Cache::new(
        blocks,
        RpcExecutionWitness::try_from(execution_witness)?,
        chain_config,
        cache_dir,
    ))
}

/// Executes setup transactions on a scratch chain and folds the resulting
/// state into the genesis allocation. This keeps provisioning (deploys,
/// mints) out of produced blocks: genesis is the world, blocks are workload.
async fn fold_setup_into_genesis(
    genesis: &mut Genesis,
    setup_txs: Vec<Transaction>,
) -> eyre::Result<()> {
    let setup_tx_count = setup_txs.len();

    let mut store = Store::new("./", EngineType::InMemory)?;
    store.add_initial_state(genesis.clone()).await?;
    let blockchain = Arc::new(Blockchain::new(
        store.clone(),
        ethrex_blockchain::BlockchainOptions::default(),
    ));

    for tx in setup_txs {
        blockchain.add_transaction_to_pool(tx).await?;
    }

    let mut head_block_hash = genesis.get_block().hash();
    let mut timestamp = genesis.timestamp + 1;
    let mut included = 0;

    // Setup may not fit in a single block: keep building until drained. Use a
    // high gas ceiling so large setups (e.g. token deploys) fit in few blocks.
    let setup_gas_ceil = genesis.gas_limit.max(DEFAULT_BUILDER_GAS_CEIL);
    while included < setup_tx_count {
        let (block, _, account_updates) = build_block_from_mempool(
            blockchain.clone(),
            &mut store,
            head_block_hash,
            timestamp,
            setup_gas_ceil,
        )
        .await?;

        if block.body.transactions.is_empty() {
            eyre::bail!("setup transactions stalled: {included}/{setup_tx_count} were included");
        }
        included += block.body.transactions.len();
        head_block_hash = block.hash();
        timestamp += 1;

        for update in &account_updates {
            apply_account_update_to_genesis(genesis, update);
        }
    }

    Ok(())
}

fn apply_account_update_to_genesis(genesis: &mut Genesis, update: &AccountUpdate) {
    if update.removed {
        genesis.alloc.remove(&update.address);
        return;
    }

    let account = genesis
        .alloc
        .entry(update.address)
        .or_insert_with(|| GenesisAccount {
            code: Bytes::new(),
            storage: BTreeMap::new(),
            balance: U256::zero(),
            nonce: 0,
        });

    if update.removed_storage {
        account.storage.clear();
    }
    if let Some(info) = &update.info {
        account.balance = info.balance;
        account.nonce = info.nonce;
    }
    if let Some(code) = &update.code {
        account.code = code.code_bytes();
    }
    for (key, value) in &update.added_storage {
        let key = U256::from_big_endian(key.as_bytes());
        // A zero value means the slot was cleared: genesis allocations
        // represent empty slots by absence.
        if value.is_zero() {
            account.storage.remove(&key);
        } else {
            account.storage.insert(key, *value);
        }
    }
}

#[expect(clippy::too_many_arguments)]
pub async fn produce_l1_blocks(
    workload: &Workload,
    ctx: &mut GenCtx,
    txs_per_block: u64,
    gas_ceil: u64,
    warn_truncation: bool,
    blockchain: Arc<Blockchain>,
    store: &mut Store,
    head_block_hash: H256,
    initial_timestamp: u64,
    n_blocks: u64,
) -> eyre::Result<Vec<Block>> {
    let mut blocks = Vec::new();
    let mut current_parent_hash = head_block_hash;
    let mut current_timestamp = initial_timestamp;

    for _ in 0..n_blocks {
        let (block, block_hash) = produce_l1_block(
            workload,
            ctx,
            txs_per_block,
            gas_ceil,
            warn_truncation,
            blockchain.clone(),
            store,
            current_parent_hash,
            current_timestamp,
        )
        .await?;
        current_parent_hash = block_hash;
        current_timestamp += 12; // Assuming an average block time of 12 seconds
        blocks.push(block);
    }

    Ok(blocks)
}

#[expect(clippy::too_many_arguments)]
pub async fn produce_l1_block(
    workload: &Workload,
    ctx: &mut GenCtx,
    txs_per_block: u64,
    gas_ceil: u64,
    warn_truncation: bool,
    blockchain: Arc<Blockchain>,
    store: &mut Store,
    head_block_hash: H256,
    timestamp: u64,
) -> eyre::Result<(Block, H256)> {
    for _ in 0..txs_per_block {
        let tx = workload.next_tx(ctx).await?;
        blockchain.add_transaction_to_pool(tx).await?;
    }

    let (block, block_hash, _) =
        build_block_from_mempool(blockchain, store, head_block_hash, timestamp, gas_ceil).await?;

    // In fixed-count mode, including fewer than requested means the block gas
    // limit truncated the batch. In gas-target mode partial inclusion is the
    // expected outcome, so the warning is suppressed.
    let included = block.body.transactions.len() as u64;
    if warn_truncation && included < txs_per_block {
        warn!(
            "block {} includes {included} of {txs_per_block} requested transactions \
             (block gas limit reached; {} left out)",
            block.header.number,
            txs_per_block - included
        );
    }

    Ok((block, block_hash))
}

/// Builds one block from the current mempool contents, adds it to the chain
/// and applies fork choice. Returns the block with its hash uninitialized
/// (the guest program needs it that way) along with the account updates.
async fn build_block_from_mempool(
    blockchain: Arc<Blockchain>,
    store: &mut Store,
    head_block_hash: H256,
    timestamp: u64,
    gas_ceil: u64,
) -> eyre::Result<(Block, H256, Vec<AccountUpdate>)> {
    let build_payload_args = BuildPayloadArgs {
        parent: head_block_hash,
        timestamp,
        fee_recipient: Address::zero(),
        random: H256::zero(),
        withdrawals: Some(Vec::new()),
        beacon_root: Some(H256::zero()),
        slot_number: None,
        version: 3,
        elasticity_multiplier: ELASTICITY_MULTIPLIER,
        gas_ceil,
    };

    let payload = create_payload(&build_payload_args, store, Bytes::new())?;

    // Not `initiate_payload_build`: that one answers with an empty block, and fills it later.
    let PayloadBuildResult {
        payload: block,
        receipts,
        account_updates,
        ..
    } = blockchain.build_payload(payload)?;

    // A reverted transaction silently measures the wrong thing (e.g. an ERC20
    // transfer without balance), so reject blocks containing failures.
    if let Some(failed) = receipts.iter().position(|receipt| !receipt.succeeded) {
        eyre::bail!(
            "transaction {failed} in produced block {} reverted",
            block.header.number
        );
    }

    blockchain.add_block(block.clone())?;

    // In a full node the engine fork-choice handler does this; without it the
    // included transactions linger in the mempool and poison the next block's
    // payload build (stale nonces make the builder skip their senders).
    blockchain.remove_block_transactions_from_pool(&block)?;

    // We clone here to avoid initializing the block hash, it is needed
    // uninitialized by the guest program.
    let new_block_hash = block.clone().hash();

    apply_fork_choice(store, new_block_hash, new_block_hash, new_block_hash, None).await?;

    Ok((block, new_block_hash, account_updates))
}

#[cfg(feature = "l2")]
use ethrex_common::validation::validate_block_pre_execution;
#[cfg(feature = "l2")]
use ethrex_l2::sequencer::block_producer::build_payload;
#[cfg(feature = "l2")]
use ethrex_storage_rollup::StoreRollup;
#[cfg(feature = "l2")]
use ethrex_vm::BlockExecutionResult;

#[cfg(feature = "l2")]
pub async fn replay_custom_l2_blocks(
    n_blocks: u64,
    block_opts: CustomBlockOptions,
    opts: EthrexReplayOptions,
) -> eyre::Result<()> {
    use ethrex_blockchain::{BlockchainOptions, BlockchainType, L2Config};
    use ethrex_common::types::fee_config::FeeConfig;

    let network = Network::LocalDevnetL2;

    let mut genesis = network.get_genesis()?;
    let save_program_input = block_opts.save_program_input.clone();

    let signer = Signer::Local(LocalSigner::new(
        LOCAL_DEVNET_PREFUNDED_PRIVATE_KEY
            .parse()
            .expect("invalid private key"),
    ));

    let txs_per_block = block_opts.n_txs.unwrap_or_default();
    if txs_per_block > 0 {
        let signer_address = signer.address();
        // Ensure the signer is funded in the in-memory L2 genesis.
        genesis
            .alloc
            .entry(signer_address)
            .or_insert_with(|| GenesisAccount {
                code: Bytes::new(),
                storage: BTreeMap::new(),
                balance: U256::from(10u128.pow(30)),
                nonce: 0,
            });
    }

    let mut store = {
        let mut store_inner = Store::new("./", EngineType::InMemory)?;
        store_inner.add_initial_state(genesis.clone()).await?;
        store_inner
    };

    let rollup_store = {
        let rollup_store = StoreRollup::new(Path::new("./"), EngineTypeRollup::InMemory)
            .expect("Failed to create StoreRollup");
        rollup_store
            .init()
            .await
            .expect("Failed to init rollup store");
        rollup_store
    };

    let blockchain_options = BlockchainOptions {
        r#type: BlockchainType::L2(L2Config::default()),
        ..Default::default()
    };
    let blockchain = Arc::new(Blockchain::new(store.clone(), blockchain_options));

    let genesis_hash = genesis.get_block().hash();

    let blocks = produce_custom_l2_blocks(
        blockchain.clone(),
        &mut store,
        &rollup_store,
        genesis_hash,
        genesis.timestamp + 1,
        n_blocks,
        &block_opts,
        &signer,
    )
    .await?;
    if let (Some(first), Some(last)) = (blocks.first(), blocks.last())
        && blocks.len() > 1
    {
        info!(
            "Built {} L2 blocks ({}..={})",
            blocks.len(),
            first.header.number,
            last.header.number
        );
    }

    let execution_witness = blockchain
        .generate_witness_for_blocks_with_fee_configs(
            &blocks,
            Some(&vec![FeeConfig::default(); blocks.len()]),
        )
        .await?;

    let cache = Cache::new(
        blocks,
        RpcExecutionWitness::try_from(execution_witness)?,
        genesis.config,
        opts.cache_dir.clone(),
    );

    if let Some(output_path) = save_program_input {
        let program_input = crate::run::get_l2_input(cache.clone())?;
        write_program_input(&output_path, &program_input)?;
        info!("Saved program input to {}", output_path.display());
    }

    let backend = backend(&opts.common.zkvm)?;

    let (execution_result, proving_result) = match opts.common.action {
        Action::Execute => {
            let execution_result = exec(backend, cache.clone()).await;

            (Some(execution_result), None)
        }
        Action::Prove => {
            // Always execute before proving, unless it's ZisK.
            // This is because of ZisK's client initializing MPI, which can't be done
            // more than once in the same process.
            // https://docs.open-mpi.org/en/v5.0.1/man-openmpi/man3/MPI_Init_thread.3.html#description
            #[cfg(not(feature = "zisk"))]
            let execution_result = Some(exec(backend, cache.clone()).await);
            #[cfg(feature = "zisk")]
            let execution_result = None;

            let proving_result = prove(backend, opts.common.proof_type, cache.clone()).await;

            (execution_result, Some(proving_result))
        }
    };

    let report_block =
        cache.blocks.last().cloned().ok_or_else(|| {
            eyre::Error::msg("no block found in the cache, this should never happen")
        })?;

    let report = Report::new_for(
        opts.common.zkvm,
        opts.common.resource,
        opts.common.action,
        report_block,
        network,
        execution_result,
        proving_result,
    );

    if opts.common.verbose {
        println!("{report}");
    } else {
        report.log();
    }

    Ok(())
}

#[cfg(feature = "l2")]
#[expect(clippy::too_many_arguments)]
pub async fn produce_custom_l2_blocks(
    blockchain: Arc<Blockchain>,
    store: &mut Store,
    rollup_store: &StoreRollup,
    head_block_hash: H256,
    initial_timestamp: u64,
    n_blocks: u64,
    block_opts: &CustomBlockOptions,
    signer: &Signer,
) -> eyre::Result<Vec<Block>> {
    let mut blocks = Vec::new();
    let mut current_parent_hash = head_block_hash;
    let mut current_timestamp = initial_timestamp;
    let mut last_privilege_nonce = HashMap::new();
    let mut next_nonce = 0u64;

    if block_opts.n_txs.unwrap_or_default() > 0 {
        let latest_block_number = store.get_latest_block_number()?;
        next_nonce = store
            .get_nonce_by_account_address(latest_block_number, signer.address())
            .await?
            .unwrap_or(0);
    }

    for _ in 0..n_blocks {
        let block = produce_custom_l2_block(
            blockchain.clone(),
            store,
            rollup_store,
            current_parent_hash,
            current_timestamp,
            block_opts,
            signer,
            &mut next_nonce,
            &mut last_privilege_nonce,
        )
        .await?;
        current_parent_hash = block.hash();
        current_timestamp += 12; // Assuming an average block time of 12 seconds
        blocks.push(block);
    }

    Ok(blocks)
}

#[cfg(feature = "l2")]
#[expect(clippy::too_many_arguments)]
pub async fn produce_custom_l2_block(
    blockchain: Arc<Blockchain>,
    store: &mut Store,
    rollup_store: &StoreRollup,
    head_block_hash: H256,
    timestamp: u64,
    block_opts: &CustomBlockOptions,
    signer: &Signer,
    next_nonce: &mut u64,
    last_privilege_nonce: &mut HashMap<u64, Option<u64>>,
) -> eyre::Result<Block> {
    let build_payload_args = BuildPayloadArgs {
        parent: head_block_hash,
        timestamp,
        fee_recipient: Address::zero(),
        random: H256::zero(),
        withdrawals: Some(Vec::new()),
        beacon_root: Some(H256::zero()),
        slot_number: None,
        version: 3,
        elasticity_multiplier: ELASTICITY_MULTIPLIER,
        gas_ceil: DEFAULT_BUILDER_GAS_CEIL,
    };

    let payload = create_payload(&build_payload_args, store, Bytes::new())?;

    let tx_count = block_opts.n_txs.unwrap_or_default();
    if tx_count > 0 {
        let workload = block_opts
            .tx
            .as_ref()
            .ok_or_eyre("--tx needs to be passed")?;

        let chain_id = store.get_chain_config().chain_id;

        for _ in 0..tx_count {
            let tx = workload.build_l2_tx(*next_nonce, signer, chain_id).await?;
            blockchain.add_transaction_to_pool(tx).await?;
            *next_nonce += 1;
        }
    }

    let (payload_build_result, _fee_config) = build_payload(
        blockchain.clone(),
        payload,
        store,
        last_privilege_nonce,
        DEFAULT_BUILDER_GAS_CEIL,
        Vec::new(),
    )
    .await?;

    let new_block = payload_build_result.payload;

    let chain_config = store.get_chain_config();

    validate_block_pre_execution(
        &new_block,
        &store
            .get_block_header_by_hash(new_block.header.parent_hash)?
            .ok_or(eyre::Error::msg("Parent block header not found"))?,
        &chain_config,
        build_payload_args.elasticity_multiplier,
    )?;

    let account_updates = payload_build_result.account_updates;

    let execution_result = BlockExecutionResult {
        receipts: payload_build_result.receipts,
        requests: Vec::new(),
        tx_gas_breakdowns: Vec::new(),
        block_gas_used: new_block.header.gas_used,
        burned_fees: None,
        precomputed_receipts_root_and_bloom: None,
    };

    let account_updates_list = store
        .apply_account_updates_batch(new_block.header.parent_hash, &account_updates)?
        .ok_or(eyre::Error::msg(
            "Failed to apply account updates: parent block not found",
        ))?;

    blockchain.store_block(new_block.clone(), account_updates_list, execution_result)?;

    rollup_store
        .store_account_updates_by_block_number(new_block.header.number, account_updates)
        .await?;

    let new_block_hash = new_block.hash();

    apply_fork_choice(store, new_block_hash, new_block_hash, new_block_hash, None).await?;

    Ok(new_block)
}

#[cfg(not(feature = "l2"))]
async fn fetch_latest_block_number(
    rpc_url: Url,
    only_eth_proofs_blocks: bool,
) -> eyre::Result<u64> {
    let eth_client = EthClient::new(rpc_url)?;

    let mut latest_block_number = eth_client.get_block_number().await?;

    while only_eth_proofs_blocks && latest_block_number % 100 != 0 {
        let blocks_left_for_next_eth_proofs_block = 100 - (latest_block_number % 100);

        let time_for_next_eth_proofs_block = Duration::from_secs(
            blocks_left_for_next_eth_proofs_block * 12, // assuming 12s block time
        );

        info!(
            "Latest block is {latest_block_number}, waiting for next eth proofs block ({}) in ~{}",
            latest_block_number + blocks_left_for_next_eth_proofs_block,
            format_duration(&time_for_next_eth_proofs_block)
        );

        tokio::time::sleep(time_for_next_eth_proofs_block).await;

        latest_block_number = eth_client.get_block_number().await?;
    }

    Ok(latest_block_number)
}

#[cfg(not(feature = "l2"))]
fn format_duration(duration: &Duration) -> String {
    let total_seconds = duration.as_secs();
    let hours = total_seconds / 3600;
    let minutes = (total_seconds % 3600) / 60;
    let seconds = total_seconds % 60;
    let milliseconds = duration.subsec_millis();

    if hours > 0 {
        return format!("{hours:02}h {minutes:02}m {seconds:02}s {milliseconds:03}ms");
    }

    if minutes == 0 {
        return format!("{seconds:02}s {milliseconds:03}ms");
    }

    format!("{minutes:02}m {seconds:02}s")
}

#[cfg(all(test, not(feature = "l2")))]
mod tests {
    use super::*;
    use crate::workloads::bytecode;
    use eyre::OptionExt;

    /// The embedded ecrecover vector must be a valid signature, otherwise the
    /// on-chain precompile early-returns empty output and measures nothing.
    #[test]
    fn ecrecover_vector_recovers_the_expected_address() -> eyre::Result<()> {
        use ethrex_crypto::Crypto;

        // Signature layout is r ‖ s ‖ recovery_id; the vector's v is 27 + id.
        let mut sig = [0u8; 65];
        sig[..32].copy_from_slice(&bytecode::ECRECOVER_R);
        sig[32..64].copy_from_slice(&bytecode::ECRECOVER_S);
        sig[64] = bytecode::ECRECOVER_V - 27;

        let recovered = NativeCrypto
            .recover_signer(&sig, &bytecode::ECRECOVER_HASH)
            .map_err(|err| eyre::eyre!("recover failed: {err:?}"))?;
        assert_eq!(
            recovered.as_bytes(),
            bytecode::ECRECOVER_EXPECTED,
            "embedded ecrecover signature does not recover the expected address"
        );
        Ok(())
    }

    /// `contract-deploy` must deploy runtime code of exactly the requested size.
    #[tokio::test]
    async fn contract_deploy_produces_requested_code_size() -> eyre::Result<()> {
        let code_size = 4_096usize;
        let mut genesis = Network::LocalDevnet.get_genesis()?;
        let mut ctx = GenCtx::new(
            genesis.config.chain_id,
            21,
            1,
            WorkloadParams {
                deploy_code_size: code_size,
                ..WorkloadParams::default()
            },
        )?;
        ctx.fund_senders(&mut genesis);

        let mut store = Store::new("./", EngineType::InMemory)?;
        store.add_initial_state(genesis.clone()).await?;
        let blockchain = Arc::new(Blockchain::new(
            store.clone(),
            ethrex_blockchain::BlockchainOptions::default(),
        ));
        ctx.init_nonces(&store).await?;

        let deployer = ctx.senders()[0].address();
        let tx = Workload::ContractDeploy.next_tx(&mut ctx).await?;
        blockchain.add_transaction_to_pool(tx).await?;
        let (_block, _hash, _updates) = build_block_from_mempool(
            blockchain.clone(),
            &mut store,
            genesis.get_block().hash(),
            genesis.timestamp + 1,
            DEFAULT_BUILDER_GAS_CEIL,
        )
        .await?;

        let created = ethrex_common::evm::calculate_create_address(deployer, 0);
        let latest = store.get_latest_block_number()?;
        let info = store
            .get_account_info(latest, created)
            .await?
            .ok_or_eyre("deployed contract not found")?;
        let code = store
            .get_account_code(info.code_hash)?
            .ok_or_eyre("deployed code not found")?;
        assert_eq!(code.len(), code_size, "deployed code size mismatch");
        Ok(())
    }

    /// The genesis fold must be indistinguishable from actually executing the
    /// setup transactions on a chain: every account it touches has to match
    /// the directly executed state (balance, nonce, code and storage).
    #[tokio::test]
    async fn fold_matches_directly_executed_setup() -> eyre::Result<()> {
        let mut base_genesis = Network::LocalDevnet.get_genesis()?;
        let mut ctx = GenCtx::new(
            base_genesis.config.chain_id,
            7,
            4,
            WorkloadParams::default(),
        )?;
        ctx.fund_senders(&mut base_genesis);

        let setup_txs = Workload::Erc20Transfer.setup_txs(&mut ctx).await?;
        let token = ctx
            .token_address
            .ok_or_eyre("erc20 setup did not record the token address")?;

        // Fold path.
        let mut folded = base_genesis.clone();
        fold_setup_into_genesis(&mut folded, setup_txs.clone()).await?;

        // Direct path: execute the same transactions on a chain.
        let mut store = Store::new("./", EngineType::InMemory)?;
        store.add_initial_state(base_genesis.clone()).await?;
        let blockchain = Arc::new(Blockchain::new(
            store.clone(),
            ethrex_blockchain::BlockchainOptions::default(),
        ));
        for tx in setup_txs.clone() {
            blockchain.add_transaction_to_pool(tx).await?;
        }
        let mut head_block_hash = base_genesis.get_block().hash();
        let mut timestamp = base_genesis.timestamp + 1;
        let mut included = 0;
        while included < setup_txs.len() {
            let (block, block_hash, _) = build_block_from_mempool(
                blockchain.clone(),
                &mut store,
                head_block_hash,
                timestamp,
                DEFAULT_BUILDER_GAS_CEIL,
            )
            .await?;
            eyre::ensure!(
                !block.body.transactions.is_empty(),
                "setup transactions stalled"
            );
            included += block.body.transactions.len();
            head_block_hash = block_hash;
            timestamp += 1;
        }
        let latest = store.get_latest_block_number()?;

        // Token account: code and every folded storage slot must match.
        let folded_token = folded
            .alloc
            .get(&token)
            .ok_or_eyre("fold did not create the token account")?;
        assert!(
            !folded_token.code.is_empty(),
            "fold did not record the token code"
        );
        assert!(
            !folded_token.storage.is_empty(),
            "fold did not record the token storage"
        );
        let token_info = store
            .get_account_info(latest, token)
            .await?
            .ok_or_eyre("token account missing in directly executed chain")?;
        let stored_code = store
            .get_account_code(token_info.code_hash)?
            .map(|code| code.code_bytes())
            .unwrap_or_default();
        assert_eq!(stored_code, folded_token.code, "token code mismatch");
        for (key, value) in &folded_token.storage {
            let stored = store
                .get_storage_at(latest, token, H256::from(key.to_big_endian()))?
                .unwrap_or_default();
            assert_eq!(stored, *value, "token storage mismatch at slot {key}");
        }

        // Senders: balances and nonces must match.
        for sender in ctx.senders() {
            let address = sender.address();
            let folded_account = folded
                .alloc
                .get(&address)
                .ok_or_eyre("sender missing from folded genesis")?;
            let info = store
                .get_account_info(latest, address)
                .await?
                .ok_or_eyre("sender missing in directly executed chain")?;
            assert_eq!(
                info.balance, folded_account.balance,
                "balance mismatch for sender {address:#x}"
            );
            assert_eq!(
                info.nonce, folded_account.nonce,
                "nonce mismatch for sender {address:#x}"
            );
        }

        Ok(())
    }
}
