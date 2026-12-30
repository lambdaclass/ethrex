#![allow(unknown_lints, clippy::large_unopt_stack_frames)]

use std::{
    fmt::Display,
    fs::{File, metadata, read_dir},
    io::{self, Write},
    mem,
    path::{Path, PathBuf},
    str::FromStr,
    time::{Duration, Instant},
};

use clap::{
    ArgAction, CommandFactory, FromArgMatches, Parser as ClapParser, Subcommand as ClapSubcommand,
};
use ethrex_blockchain::{
    Blockchain, BlockchainOptions, BlockchainType, DEFAULT_BLOB_PRICE_BUMP_PERCENT,
    DEFAULT_GAP_ADMIT_OCCUPANCY_THRESHOLD, DEFAULT_MAX_QUEUED_TXS_PER_ACCOUNT, DEFAULT_MIN_TIP_WEI,
    DEFAULT_PRICE_BUMP_PERCENT, L2Config,
    error::{ChainError, InvalidBlockError},
};
use ethrex_common::types::{
    Block, BlockHeader, DEFAULT_BUILDER_GAS_CEIL, Genesis, validate_block_body,
};
use ethrex_p2p::{
    discovery::INITIAL_LOOKUP_INTERVAL_MS,
    peer_table::TARGET_PEERS,
    sync::{HistoryChain, SnapVersion, SyncMode},
    tx_broadcaster::BROADCAST_INTERVAL_MS,
    types::Node,
};
use ethrex_rlp::encode::RLPEncode;
use ethrex_storage::{DB_COMMIT_THRESHOLD, Store, error::StoreError, has_valid_db};
use tokio_util::sync::CancellationToken;
use tracing::{Level, error, info, warn};

use crate::{
    config::{EthrexConfig, RuntimeConfig, is_explicitly_set, validate_effective_options},
    initializers::{
        get_network, init_blockchain, init_store_with_config_and_backend, init_tracing,
        load_store_with_config_and_backend, regenerate_head_state,
    },
    utils::{
        self, default_datadir, get_client_version, get_client_version_string,
        get_minimal_client_version, init_datadir, is_memory_datadir,
    },
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, clap::ValueEnum)]
pub enum StorageBackendArg {
    Ethrexdb,
    #[default]
    #[value(name = "ethrexdb-pure")]
    EthrexdbPure,
}

impl StorageBackendArg {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Ethrexdb => "ethrexdb",
            Self::EthrexdbPure => "ethrexdb-pure",
        }
    }

    pub const fn is_ethrexdb(self) -> bool {
        matches!(self, Self::Ethrexdb | Self::EthrexdbPure)
    }
}

pub const DB_ETHREX_DEV_L1: &str = "dev_ethrex_l1";

#[cfg(feature = "l2")]
pub const DB_ETHREX_DEV_L2: &str = "dev_ethrex_l2";
use ethrex_config::networks::Network;

/// Computes the effective datadir by appending a network-specific suffix.
/// In-memory datadirs are returned as-is. Dev mode uses a "dev" suffix.
/// Public networks use their name as suffix (e.g. "mainnet", "sepolia").
pub fn compute_effective_datadir(base: &Path, network: &Network, dev: bool) -> PathBuf {
    if is_memory_datadir(base) {
        return base.to_path_buf();
    }
    if dev && cfg!(feature = "dev") {
        base.join("dev")
    } else if let Some(suffix) = network.datadir_suffix() {
        base.join(suffix)
    } else {
        base.to_path_buf()
    }
}

/// Computes the effective datadir using an already-parsed, validated [`Genesis`] so custom
/// `Network::GenesisPath` subcommands never re-read the genesis file or silently fall back to the
/// unsuffixed base directory on transient I/O or decode errors.
pub fn compute_effective_datadir_with_genesis(
    base: &Path,
    network: &Network,
    genesis: &Genesis,
    dev: bool,
) -> PathBuf {
    if is_memory_datadir(base) {
        return base.to_path_buf();
    }
    if dev && cfg!(feature = "dev") {
        return base.join("dev");
    }
    let suffix = match network {
        Network::GenesisPath(_) => Some(format!("chain-{}", genesis.config.chain_id)),
        _ => network.datadir_suffix(),
    };
    match suffix {
        Some(suffix) => base.join(suffix),
        None => base.to_path_buf(),
    }
}

#[allow(clippy::upper_case_acronyms)]
#[derive(ClapParser)]
#[command(name="ethrex", author = "Lambdaclass", version=get_client_version_string(), about = "ethrex Execution client", args_override_self = true)]
pub struct CLI {
    #[arg(
        long = "config",
        value_name = "CONFIG_FILE_PATH",
        help = "Path to a TOML configuration file (ethrex.toml). Explicit CLI flags and ETHREX_* environment variables take precedence over values in this file.",
        help_heading = "Node options"
    )]
    pub config: Option<PathBuf>,
    #[command(flatten)]
    pub opts: Options,
    #[command(subcommand)]
    pub command: Option<Subcommand>,
}

impl CLI {
    /// Parses CLI arguments from `std::env::args_os()`, loads `--config <PATH>` if provided,
    /// applies strict `CLI > env > ethrex.toml > defaults` precedence, and validates cross-field
    /// option invariants.
    ///
    /// For `ethrex doctor`, non-help/version Clap parse errors (such as invalid CLI-backed env
    /// vars like `ETHREX_STORAGE_BACKEND=bogus`) are captured into `DoctorConfigStatus::Error` so
    /// `ethrex doctor --json` still emits a structured JSON error report before exiting non-zero.
    pub fn parse_with_config() -> eyre::Result<(Self, Option<RuntimeConfig>)> {
        let raw_args: Vec<std::ffi::OsString> = std::env::args_os().collect();
        match Self::command().try_get_matches_from(&raw_args) {
            Ok(matches) => Self::from_matches_with_config(&matches),
            Err(err) => {
                if matches!(
                    err.kind(),
                    clap::error::ErrorKind::DisplayHelp | clap::error::ErrorKind::DisplayVersion
                ) {
                    err.exit();
                }
                if let Some(fallback_cli) = Self::doctor_fallback_on_clap_error(&raw_args, &err) {
                    return Ok((fallback_cli, None));
                }
                err.exit();
            }
        }
    }

    /// Fallible variant of [`Self::parse_with_config`] over an explicit argument iterator.
    pub fn try_parse_from_with_config<I, T>(itr: I) -> eyre::Result<(Self, Option<RuntimeConfig>)>
    where
        I: IntoIterator<Item = T>,
        T: Into<std::ffi::OsString> + Clone,
    {
        let raw_args: Vec<std::ffi::OsString> = itr.into_iter().map(Into::into).collect();
        match Self::command().try_get_matches_from(&raw_args) {
            Ok(matches) => Self::from_matches_with_config(&matches),
            Err(err) => {
                if !matches!(
                    err.kind(),
                    clap::error::ErrorKind::DisplayHelp | clap::error::ErrorKind::DisplayVersion
                ) && let Some(fallback_cli) =
                    Self::doctor_fallback_on_clap_error(&raw_args, &err)
                {
                    return Ok((fallback_cli, None));
                }
                Err(err.into())
            }
        }
    }

    /// Detects a `doctor` subcommand invocation in raw argv when Clap fails (e.g. due to a
    /// malformed `ETHREX_*` env var) and constructs a `Subcommand::Doctor` carrying the parse
    /// error so `ethrex doctor --json` still emits valid machine-readable JSON.
    fn doctor_fallback_on_clap_error(
        raw_args: &[std::ffi::OsString],
        err: &clap::Error,
    ) -> Option<Self> {
        let end = raw_args
            .iter()
            .position(|a| a.to_string_lossy() == "--")
            .unwrap_or(raw_args.len());
        let args = &raw_args[..end];

        // Use Clap's own root command metadata to know which options take a value so an option
        // argument like `--network doctor` is never misidentified as the `doctor` subcommand.
        let cmd = Self::command();
        let flag_takes_value = |token: &str| -> bool {
            if let Some(long_name) = token.strip_prefix("--") {
                if long_name.contains('=') {
                    return false;
                }
                cmd.get_arguments()
                    .find(|a| a.get_long() == Some(long_name))
                    .is_some_and(|a| a.get_action().takes_values())
            } else if let Some(short_str) = token.strip_prefix('-')
                && short_str.chars().count() == 1
            {
                let ch = short_str.chars().next();
                cmd.get_arguments()
                    .find(|a| a.get_short() == ch)
                    .is_some_and(|a| a.get_action().takes_values())
            } else {
                false
            }
        };

        let mut doctor_idx: Option<usize> = None;
        let mut datadir: Option<PathBuf> = None;
        let mut idx = 1usize;
        while idx < args.len() {
            let arg = args[idx].to_string_lossy();
            if doctor_idx.is_none() && arg == "doctor" {
                doctor_idx = Some(idx);
            } else if arg == "--datadir"
                && idx + 1 < args.len()
                && !args[idx + 1].to_string_lossy().starts_with('-')
            {
                datadir = Some(PathBuf::from(&args[idx + 1]));
                idx += 1;
            } else if let Some(val) = arg.strip_prefix("--datadir=") {
                datadir = Some(PathBuf::from(val));
            } else if doctor_idx.is_none()
                && flag_takes_value(&arg)
                && idx + 1 < args.len()
                && !args[idx + 1].to_string_lossy().starts_with('-')
            {
                // Skip the value of a preceding root option (e.g. `--network doctor`).
                idx += 1;
            } else if doctor_idx.is_none()
                && !arg.starts_with('-')
                && cmd.get_subcommands().any(|sc| {
                    sc.get_name() != "doctor"
                        && (sc.get_name() == arg.as_ref()
                            || sc.get_all_aliases().any(|alias| alias == arg.as_ref()))
                })
            {
                // Another subcommand (e.g. `ethrex import doctor --bogus`) owns the remaining args.
                return None;
            }
            idx += 1;
        }
        let doctor_pos = doctor_idx?;
        // Detect `--json` independently of `--datadir` value scanning so malformed invocations
        // like `ethrex doctor --datadir --json` still honor `--json`.
        let json = args[doctor_pos + 1..]
            .iter()
            .any(|a| a.to_string_lossy() == "--json");
        Some(Self {
            config: None,
            opts: Options::default(),
            command: Some(Subcommand::Doctor {
                datadir,
                config: None,
                json,
                resolved_config: crate::doctor::DoctorConfigStatus::Error {
                    summary: "CLI / environment argument validation failed".to_string(),
                    details: vec![err.to_string().trim().to_string()],
                },
            }),
        })
    }

    fn from_matches_with_config(
        matches: &clap::ArgMatches,
    ) -> eyre::Result<(Self, Option<RuntimeConfig>)> {
        let mut cli = Self::from_arg_matches(matches)?;

        // For `ethrex doctor`, capture any `--config` validation errors into `DoctorConfigStatus`
        // rather than failing before `doctor` runs, so `ethrex doctor --json` always emits a
        // complete structured report before exiting non-zero on hard errors.
        if let Some(Subcommand::Doctor {
            config: doctor_config,
            resolved_config,
            ..
        }) = &mut cli.command
        {
            let mut runtime_cfg = None;
            match (cli.config.as_deref(), doctor_config.as_deref()) {
                (Some(root), Some(sub)) if root != sub => {
                    *resolved_config = crate::doctor::DoctorConfigStatus::Error {
                        summary: format!(
                            "conflicting --config paths specified: {} vs {}",
                            root.display(),
                            sub.display()
                        ),
                        details: vec![
                            "Pass --config either before `doctor` or after `doctor`, or pass the same path."
                                .to_string(),
                        ],
                    };
                }
                (Some(path), _) | (_, Some(path)) => {
                    let path_buf = path.to_path_buf();
                    match EthrexConfig::from_file_and_apply(&path_buf, &mut cli.opts, matches) {
                        Ok(cfg) => {
                            runtime_cfg = Some(cfg.runtime);
                            if let Err(err) = validate_effective_options(&cli.opts) {
                                *resolved_config = crate::doctor::DoctorConfigStatus::Error {
                                    summary: format!(
                                        "invalid effective options in {}",
                                        path_buf.display()
                                    ),
                                    details: vec![format!("{err:#}")],
                                };
                            } else {
                                *resolved_config =
                                    crate::doctor::DoctorConfigStatus::Valid { path: path_buf };
                            }
                        }
                        Err(err) => {
                            *resolved_config = crate::doctor::DoctorConfigStatus::Error {
                                summary: format!(
                                    "failed to validate config {}",
                                    path_buf.display()
                                ),
                                details: vec![format!("{err:#}")],
                            };
                        }
                    }
                }
                (None, None) => {
                    if let Err(err) = validate_effective_options(&cli.opts) {
                        *resolved_config = crate::doctor::DoctorConfigStatus::Error {
                            summary: "invalid effective CLI/env options".to_string(),
                            details: vec![format!("{err:#}")],
                        };
                    }
                }
            }
            return Ok((cli, runtime_cfg));
        }

        let runtime_config = if let Some(config_path) = cli.config.as_deref() {
            #[cfg(feature = "l2")]
            if matches!(cli.command, Some(Subcommand::L2(_))) {
                eyre::bail!("--config is not yet supported with the `l2` subcommand");
            }
            #[cfg(feature = "partial")]
            if matches!(cli.command, Some(Subcommand::PartialStatefulNode(_))) {
                eyre::bail!(
                    "--config is not yet supported with the `partial-stateful-node` subcommand"
                );
            }

            let config = EthrexConfig::from_file_and_apply(config_path, &mut cli.opts, matches)?;

            Some(config.runtime)
        } else {
            None
        };

        // Keep `ethrex [--config ethrex.toml] [--datadir PATH] removedb` AND
        // `ethrex [--datadir PATH] l2 removedb` targeting the resolved global datadir (CLI >
        // `ETHREX_DATADIR` > TOML > default) unless `removedb --datadir` was explicitly passed on
        // the subcommand itself.
        if let Some(Subcommand::RemoveDB { datadir, .. }) = &mut cli.command
            && let Some((_, sub_matches)) = matches.subcommand()
            && !is_explicitly_set(sub_matches, "datadir")
        {
            *datadir = cli.opts.datadir.clone();
        }
        #[cfg(feature = "l2")]
        if let Some(Subcommand::L2(l2_cmd)) = &mut cli.command
            && let Some((_, l2_matches)) = matches.subcommand()
        {
            if l2_cmd.command.is_none() {
                // Reconstruct `l2::Options` directly from `l2_matches` because Clap 4.6's
                // `#[clap(flatten)] pub opts: Option<Options>` with nested flattened structs
                // emits an empty `ArgGroup` and can yield `None` even when nested L2 CLI options
                // (`--dev`, `--datadir`, `--storage-backend`) were explicitly passed!
                let mut parsed_opts =
                    <crate::l2::L2Options as clap::FromArgMatches>::from_arg_matches(l2_matches)?;
                let root_is_cli = matches.value_source("storage_backend")
                    == Some(clap::parser::ValueSource::CommandLine);
                let nested_is_cli = l2_matches.value_source("storage_backend")
                    == Some(clap::parser::ValueSource::CommandLine);
                if !nested_is_cli && root_is_cli {
                    parsed_opts.node_opts.storage_backend = cli.opts.storage_backend;
                }
                // Match `l2 removedb` datadir precedence strictly:
                // nested CLI > root CLI > nested env > root env/TOML > default.
                let root_datadir_is_cli =
                    matches.value_source("datadir") == Some(clap::parser::ValueSource::CommandLine);
                let nested_datadir_is_cli = l2_matches.value_source("datadir")
                    == Some(clap::parser::ValueSource::CommandLine);
                if !nested_datadir_is_cli
                    && (root_datadir_is_cli
                        || (!is_explicitly_set(l2_matches, "datadir")
                            && is_explicitly_set(matches, "datadir")))
                {
                    parsed_opts.node_opts.datadir = cli.opts.datadir.clone();
                }
                l2_cmd.opts = Some(parsed_opts);
            }
            if let Some(crate::l2::command::Command::RemoveDB { datadir, .. }) = &mut l2_cmd.command
                && let Some((_, rm_matches)) = l2_matches.subcommand()
            {
                let root_datadir_is_cli =
                    matches.value_source("datadir") == Some(clap::parser::ValueSource::CommandLine);
                let rm_datadir_is_cli = rm_matches.value_source("datadir")
                    == Some(clap::parser::ValueSource::CommandLine);
                if !rm_datadir_is_cli
                    && (root_datadir_is_cli || !is_explicitly_set(rm_matches, "datadir"))
                {
                    *datadir = cli.opts.datadir.clone();
                }
            }
        }

        match &cli.command {
            #[cfg(feature = "fork")]
            Some(Subcommand::Fork(_)) => {}
            #[cfg(feature = "ethrexdb")]
            Some(Subcommand::Clone(_)) => {}
            #[cfg(feature = "partial")]
            Some(Subcommand::PartialStatefulNode(psn_cmd)) => {
                validate_effective_options(&psn_cmd.opts)?;
            }
            #[cfg(feature = "l2")]
            Some(Subcommand::L2(l2_cmd)) => {
                if let Some(l2_opts) = &l2_cmd.opts {
                    validate_effective_options(&l2_opts.node_opts)?;
                }
            }
            _ => {
                validate_effective_options(&cli.opts)?;
            }
        }

        Ok((cli, runtime_config))
    }
}

#[derive(ClapParser, Debug, Clone)]
#[cfg_attr(
    feature = "quote",
    command(group(clap::ArgGroup::new("quotes").multiple(true).args(["quote_pairs", "quote_any"])))
)]
pub struct Options {
    /// Follow from a signed snapshot without enabling payload production (Linux).
    #[cfg(all(feature = "ethrexdb", target_os = "linux"))]
    #[arg(long, value_name = "SETTINGS_JSON")]
    pub instant_boot: Option<PathBuf>,
    #[arg(
        long = "network",
        value_name = "GENESIS_FILE_PATH",
        help = "Receives a `Genesis` struct in json format. You can look at some example genesis files at `fixtures/genesis/*`.",
        long_help = "Alternatively, the name of a known network can be provided instead to use its preset genesis file and include its preset bootnodes. The networks currently supported include sepolia, hoodi, plataberget and mainnet. If not specified, defaults to mainnet.",
        help_heading = "Node options",
        env = "ETHREX_NETWORK",
        value_parser = clap::value_parser!(Network),
    )]
    pub network: Option<Network>,
    #[arg(long = "bootnodes", value_parser = clap::value_parser!(Node), value_name = "BOOTNODE_LIST", value_delimiter = ',', num_args = 1.., help = "Comma separated enode URLs for P2P discovery bootstrap.", help_heading = "P2P options", env = "ETHREX_BOOTNODES")]
    pub bootnodes: Vec<Node>,
    #[arg(
        long = "datadir",
        value_name = "DATABASE_DIRECTORY",
        default_value = default_datadir().into_os_string(),
        help = "Base directory for the database. A network-specific subdirectory (e.g. mainnet, sepolia) is appended automatically for public networks.",
        long_help = "Base directory for the database. For public networks a subdirectory named after the network is appended (e.g. ~/.local/share/ethrex/mainnet). If the value is `memory`, the InMemory Engine is used instead.",
        help_heading = "Node options",
        env = "ETHREX_DATADIR"
    )]
    pub datadir: PathBuf,
    #[arg(
        long = "force",
        help = "Force remove the database",
        long_help = "Delete the database without confirmation.",
        action = clap::ArgAction::SetTrue,
        help_heading = "Node options"
    )]
    pub force: bool,
    #[arg(
        long = "storage-backend",
        value_name = "BACKEND",
        value_enum,
        help = "Use ethrexdb-pure (default) for EthrexDB v6 and pure-Rust chain history. The ethrexdb alias selects the same format. Legacy datadirs require a fresh sync.",
        help_heading = "Storage options",
        env = "ETHREX_STORAGE_BACKEND"
    )]
    pub storage_backend: Option<StorageBackendArg>,
    #[arg(
        long = "history.cache-size",
        value_name = "BYTES",
        help = "Chain history cache budget in bytes (default 32 MiB, SST blocks capped at 16 MiB).",
        help_heading = "Storage options",
        env = "ETHREX_HISTORY_CACHE_SIZE"
    )]
    pub history_cache_size: Option<usize>,
    #[arg(
        long = "code-cache-size",
        value_name = "BYTES",
        help = "Byte budget of the in-memory bytecode cache. Defaults to 2 GiB, which holds \
                ~29k max-size contracts, or 1.25 GiB when the memory available to the process \
                is 8 to 32 GiB; the cache only grows with code that blocks actually load. Lower it on memory-constrained hosts, or raise it for workloads that \
                keep reusing more distinct contracts than that.",
        help_heading = "Storage options",
        env = "ETHREX_CODE_CACHE_SIZE"
    )]
    pub code_cache_size: Option<u64>,
    #[arg(long = "syncmode", default_value = "auto", value_name = "SYNC_MODE", value_parser = utils::parse_sync_mode, help = "The way in which the node will sync its state.", long_help = "Can be \"auto\", \"full\", \"snap\", or \"witness\" (Instant Sync: stateless witness validation + background snap sync), with \"auto\" as default value. \"auto\" starts a fresh node from a signed snapshot if --snapshot.url and --snapshot.key are set and that is clearly faster, and is \"snap\" otherwise.", help_heading = "P2P options", env = "ETHREX_SYNCMODE")]
    pub syncmode: SyncMode,
    #[command(flatten)]
    pub snapshot: crate::auto_sync::SnapshotOptions,
    #[arg(
        long = "snap-version",
        default_value = "auto",
        value_name = "SNAP_VERSION",
        value_parser = utils::parse_snap_version,
        help = "The snap protocol version a snap sync uses for state.",
        long_help = "One of \"auto\" (default), \"1\" or \"2\". \"auto\" uses snap/2 once Amsterdam is \
                     active and a snap/2 peer connects, and snap/1 otherwise (on `ethrexdb-pure`, \
                     \"auto\" constrains to snap/1 and explicit \"2\" is rejected). \"1\" always \
                     uses snap/1 with trie healing, even after Amsterdam. \"2\" always uses snap/2 \
                     and fails the sync cycle, to be retried, instead of falling back to snap/1. \
                     Applies to sync negotiation with --syncmode snap and --syncmode witness \
                     (except explicit \"2\" rejection on `ethrexdb-pure`).",
        help_heading = "P2P options",
        env = "ETHREX_SNAP_VERSION"
    )]
    pub snap_version: SnapVersion,
    #[arg(
        long = "history.chain",
        default_value = "off",
        value_name = "HISTORY_CHAIN",
        value_parser = utils::parse_history_chain,
        help = "Backfill historical chain data (bodies + receipts) below the snap pivot.",
        long_help = "Optionally backfill historical block bodies and receipts after snap sync so \
                     the node can serve historical block, transaction, receipt and log queries. \
                     One of \"off\" (default: headers-only below the pivot), \"postmerge\" \
                     (backfill down to the merge block), \"all\" (as far back as receipts are \
                     decodable — down to the Byzantium block, not genesis — best-effort as many \
                     peers no longer serve pre-merge history), or an explicit BLOCK NUMBER \
                     to backfill down to only that block — use this to keep a recent slice of \
                     history instead of everything back to the merge. A block number below the \
                     merge block is honoured but is best-effort like \"all\", and anything below \
                     Byzantium is clamped up to it. Enabling this adds substantial disk usage. \
                     It does not enable historical state queries (this is not an archive node).",
        help_heading = "P2P options",
        env = "ETHREX_HISTORY_CHAIN",
    )]
    pub history_chain: HistoryChain,
    #[arg(
        long = "history.transactions",
        default_value = "0",
        value_name = "BLOCKS",
        help = "Blocks of backfilled history to keep the transaction index for (0 = the entire backfilled range).",
        help_heading = "P2P options",
        env = "ETHREX_HISTORY_TRANSACTIONS"
    )]
    pub history_transactions: u64,
    #[arg(
        long = "metrics.addr",
        value_name = "ADDRESS",
        default_value = "0.0.0.0",
        help_heading = "Node options",
        env = "ETHREX_METRICS_ADDR"
    )]
    pub metrics_addr: String,
    #[arg(
        long = "metrics.port",
        value_name = "PROMETHEUS_METRICS_PORT",
        default_value = "9090", // Default Prometheus port (https://prometheus.io/docs/tutorials/getting_started/#show-me-how-it-is-done).
        help_heading = "Node options",
        env = "ETHREX_METRICS_PORT"
    )]
    pub metrics_port: String,
    #[arg(
        long = "metrics",
        action = ArgAction::SetTrue,
        help = "Enable metrics collection and exposition",
        help_heading = "Node options",
        env = "ETHREX_METRICS"
    )]
    pub metrics_enabled: bool,
    #[arg(
        long = "metrics.profiling",
        action = ArgAction::SetTrue,
        help = "Also time every state read during block execution (`function_duration_seconds` for Account read, Storage read, ...). Adds work to each read, so it is off by default; block-level timings come with --metrics alone.",
        help_heading = "Node options",
        env = "ETHREX_METRICS_PROFILING"
    )]
    pub metrics_profiling: bool,
    #[arg(
        long = "stream.enabled",
        action = ArgAction::SetTrue,
        help = "Enable the out-of-process Ethrex Streams NDJSON Unix domain socket server (no stream allocations or locks when disabled).",
        help_heading = "Stream options"
    )]
    pub stream_enabled: bool,
    #[arg(
        long = "stream.socket",
        value_name = "SOCKET_PATH",
        help = "Unix domain socket path for Ethrex Streams (defaults to <datadir>/ethrex-stream.sock; required when --datadir memory).",
        help_heading = "Stream options"
    )]
    pub stream_socket: Option<PathBuf>,
    #[arg(
        long = "stream.buffer-blocks",
        default_value_t = ethrex_blockchain::streams::DEFAULT_STREAM_BUFFER_BLOCKS,
        value_name = "BLOCKS",
        help = "Number of recent canonical blocks retained in the in-memory replay ring buffer (1..=4096).",
        help_heading = "Stream options"
    )]
    pub stream_buffer_blocks: usize,
    #[arg(
        long = "stream.max-subscribers",
        default_value_t = ethrex_blockchain::streams::DEFAULT_STREAM_MAX_SUBSCRIBERS,
        value_name = "SUBSCRIBERS",
        help = "Maximum concurrent Ethrex Streams subscribers (1..=1024).",
        help_heading = "Stream options"
    )]
    pub stream_max_subscribers: usize,
    #[arg(
        long = "dev",
        action = ArgAction::SetTrue,
        help = "Used to create blocks without requiring a Consensus Client",
        long_help = "If set it will be considered as `true`. If `--network` is not specified, it will default to a custom local devnet. The Binary has to be built with the `dev` feature enabled.",
        help_heading = "Node options",
        env = "ETHREX_DEV"
    )]
    pub dev: bool,
    #[arg(
        long = "log.level",
        default_value_t = Level::INFO,
        value_name = "LOG_LEVEL",
        env = "ETHREX_LOG_LEVEL",
        help = "The verbosity level used for logs.",
        long_help = "Possible values: info, debug, trace, warn, error",
        help_heading = "Node options")]
    pub log_level: Level,
    #[arg(
        long = "log.color",
        default_value_t = LogColor::Auto,
        help = "Output logs with ANSI color codes.",
        long_help = "Possible values: auto, always, never",
        help_heading = "Node options",
        env = "ETHREX_LOG_COLOR"
    )]
    pub log_color: LogColor,
    #[arg(
        long = "no-migrate",
        action = ArgAction::SetTrue,
        help = "Do not migrate an existing database to the network-specific subdirectory.",
        help_heading = "Node options",
        env = "ETHREX_NO_MIGRATE"
    )]
    pub no_migrate: bool,
    #[arg(
        long = "skip-genesis-validation",
        action = ArgAction::SetTrue,
        help = "Trust a pre-existing datadir's genesis instead of recomputing the genesis state root from the genesis alloc. Use only when booting against a database produced out-of-band (e.g. by a state generator) whose state root you vouch for; has no effect on a fresh datadir.",
        help_heading = "Node options",
        env = "ETHREX_SKIP_GENESIS_VALIDATION"
    )]
    pub skip_genesis_validation: bool,
    #[arg(
        long = "verify-database",
        action = ArgAction::SetTrue,
        help = "Verify a database that was synced before ethrex did this by itself.",
        long_help = "Verify a database that was synced before ethrex did this by itself: the state root from accounts and slots alone, all stored hashes, history and bytecode, 64 more blocks, and finality. Until that is done, once, the node answers SYNCING, so a validator on it does not attest. Nothing is deleted: if a check fails, the node stops and does not use the database again. Downloaded databases are always verified.",
        help_heading = "Node options",
        env = "ETHREX_VERIFY_DATABASE"
    )]
    pub verify_database: bool,
    #[arg(
        long = "no-precompile-cache",
        action = ArgAction::SetTrue,
        help = "Disable the per-block precompile result cache (benchmarking only).",
        help_heading = "Node options",
        env = "ETHREX_NO_PRECOMPILE_CACHE"
    )]
    pub no_precompile_cache: bool,
    #[arg(
        long = "no-bal-parallel-exec",
        action = ArgAction::SetTrue,
        help = "Disable BAL-driven parallel transaction execution on Amsterdam+ blocks (falls back to sequential).",
        help_heading = "Node options",
        env = "ETHREX_NO_BAL_PARALLEL_EXEC"
    )]
    pub no_bal_parallel_exec: bool,
    #[arg(
        long = "no-bal-prefetch",
        action = ArgAction::SetTrue,
        help = "Disable the BAL-driven state prefetch warmer thread on Amsterdam+ blocks.",
        help_heading = "Node options",
        env = "ETHREX_NO_BAL_PREFETCH"
    )]
    pub no_bal_prefetch: bool,
    #[arg(
        long = "no-bal-parallel-trie",
        action = ArgAction::SetTrue,
        help = "Disable BAL-driven optimistic trie merkleization on Amsterdam+ blocks (falls back to streaming AccountUpdates from the executor).",
        help_heading = "Node options",
        env = "ETHREX_NO_BAL_PARALLEL_TRIE"
    )]
    pub no_bal_parallel_trie: bool,
    #[arg(
        long = "log.dir",
        value_name = "LOG_DIR",
        help = "Directory to store log files.",
        help_heading = "Node options",
        env = "ETHREX_LOG_DIR"
    )]
    pub log_dir: Option<PathBuf>,
    #[arg(
        help = "Maximum size of the mempool in number of transactions",
        long = "mempool.maxsize",
        default_value_t = 10_000,
        value_name = "MEMPOOL_MAX_SIZE",
        help_heading = "Node options",
        env = "ETHREX_MEMPOOL_MAX_SIZE"
    )]
    pub mempool_max_size: usize,
    #[arg(
        help = "Minimum priority-fee cap (in wei) required for a transaction to be admitted into the mempool. Compared against the raw tip cap: `max_priority_fee_per_gas` for typed transactions, `gas_price` for legacy transactions (independent of current base fee, so admission stays stable as base fee oscillates). Set to 0 to disable the floor.",
        long = "mempool.min-tip",
        default_value_t = DEFAULT_MIN_TIP_WEI,
        value_name = "MIN_TIP_WEI",
        help_heading = "Node options",
        env = "ETHREX_MEMPOOL_MIN_TIP"
    )]
    pub mempool_min_tip: u64,
    #[arg(
        long = "mempool.private",
        default_value_t = false,
        action = ArgAction::SetTrue,
        help = "Node-level config (not a protocol/EIP behavior): keep RPC-submitted transactions private. They enter the mempool and may be included in blocks built locally, but are not propagated to peers. P2P-received transactions are unaffected.",
        help_heading = "Node options",
        env = "ETHREX_MEMPOOL_PRIVATE"
    )]
    pub mempool_private: bool,
    #[arg(
        help = "Minimum fee bump (in percent) required to replace a non-blob pooled transaction at the same (sender, nonce).",
        long = "mempool.price-bump",
        default_value_t = DEFAULT_PRICE_BUMP_PERCENT,
        value_name = "PERCENT",
        help_heading = "Node options",
        env = "ETHREX_MEMPOOL_PRICE_BUMP"
    )]
    pub mempool_price_bump: u64,
    #[arg(
        help = "Minimum fee bump (in percent) required to replace an EIP-4844 blob pooled transaction.",
        long = "mempool.blob-price-bump",
        default_value_t = DEFAULT_BLOB_PRICE_BUMP_PERCENT,
        value_name = "PERCENT",
        help_heading = "Node options",
        env = "ETHREX_MEMPOOL_BLOB_PRICE_BUMP"
    )]
    pub mempool_blob_price_bump: u64,
    #[arg(
        help = "Mempool occupancy percentage (0-100) at or above which incoming transactions with a nonce gap relative to the sender's on-chain nonce are rejected. Setting to 100 disables the check.",
        long = "mempool.gap-admit-occupancy-threshold",
        default_value_t = DEFAULT_GAP_ADMIT_OCCUPANCY_THRESHOLD,
        value_name = "PERCENTAGE",
        value_parser = clap::value_parser!(u8).range(0..=100),
        help_heading = "Node options",
        env = "ETHREX_MEMPOOL_GAP_ADMIT_OCCUPANCY_THRESHOLD"
    )]
    pub mempool_gap_admit_occupancy_threshold: u8,
    #[arg(
        help = "Maximum number of queued (future/nonce-gapped) transactions a single sender may hold in the mempool. Executable (contiguous-nonce) txs are not capped (geth AccountQueue-style).",
        long = "mempool.max-queued-txs-per-account",
        default_value_t = DEFAULT_MAX_QUEUED_TXS_PER_ACCOUNT,
        value_name = "MAX_QUEUED_TXS_PER_ACCOUNT",
        help_heading = "Node options",
        env = "ETHREX_MEMPOOL_MAX_QUEUED_TXS_PER_ACCOUNT"
    )]
    pub mempool_max_queued_txs_per_account: usize,
    #[arg(
        long = "http.addr",
        default_value = "127.0.0.1",
        value_name = "ADDRESS",
        help = "Listening address for the http rpc server.",
        long_help = "Listening address for the HTTP JSON-RPC server. Defaults to 127.0.0.1 so the endpoint is only reachable from localhost; pass 0.0.0.0 to bind on all interfaces (only recommended when the node sits behind a trusted firewall or reverse proxy).",
        help_heading = "RPC options",
        env = "ETHREX_HTTP_ADDR"
    )]
    pub http_addr: String,
    #[arg(
        long = "http.port",
        default_value = "8545",
        value_name = "PORT",
        help = "Listening port for the http rpc server.",
        help_heading = "RPC options",
        env = "ETHREX_HTTP_PORT"
    )]
    pub http_port: String,
    #[arg(
        long = "http.api",
        default_value = "eth,net,web3",
        value_name = "NAMESPACES",
        value_delimiter = ',',
        value_parser = utils::parse_http_namespace,
        help = "Comma-separated JSON-RPC namespaces enabled over HTTP/WS.",
        long_help = "Comma-separated list of JSON-RPC namespaces exposed on the public HTTP and WebSocket endpoints. Defaults to `eth,net,web3`. Enable `admin`, `debug`, `txpool` or `testing` only when needed; the `engine` namespace is served on the authenticated RPC port and cannot be toggled here.",
        help_heading = "RPC options",
        env = "ETHREX_HTTP_API"
    )]
    pub http_api: Vec<ethrex_rpc::RpcNamespace>,
    #[cfg(feature = "quote")]
    #[arg(
        long = "quote.pairs",
        value_name = "PAIRS",
        value_delimiter = ',',
        value_parser = utils::parse_token_pair,
        help = "Token pairs to quote swaps for, as TOKEN/TOKEN addresses separated by commas. Off unless set.",
        long_help = "Token pairs to keep exact swap quotes for, as TOKEN/TOKEN addresses separated by commas. The node follows the mainnet pools of each pair on Uniswap V2, V3 and V4 (without swap hooks), SushiSwap V2 and V3, PancakeSwap V2 and V3, Lista, Ring Swap, Slipstream (Aerodrome's design), Fluid, Curve, Balancer V2, Maverick V2, staking (Lido, ether.fi, Rocket Pool), and Sky, and answers `quote_exactInput`, `quote_route`, `quote_swap` and `quote_pools`; routes go through every token of the pairs; add `quote` to `--http.api` to serve them. Off unless set.",
        help_heading = "RPC options",
        env = "ETHREX_QUOTE_PAIRS"
    )]
    pub quote_pairs: Vec<(ethrex_common::Address, ethrex_common::Address)>,
    #[cfg(feature = "quote")]
    #[arg(
        long = "quote.any",
        default_value = "false",
        help = "Quote swaps for any token. Off unless set.",
        long_help = "Keep exact swap quotes for WETH, USDC, USDT, WBTC and DAI, and for any other token from the first request that names it. The node then finds that token's pools with those five, and those between the two tokens of the request, on the same exchanges as for `--quote.pairs`, and follows them. It follows the 1,000 tokens asked for last. The tokens of `--quote.pairs`, if given too, count as one more of the five. Off unless set.",
        help_heading = "RPC options",
        env = "ETHREX_QUOTE_ANY"
    )]
    pub quote_any: bool,
    #[cfg(feature = "quote")]
    #[arg(
        long = "quote.makers",
        value_name = "URL",
        requires = "quotes",
        help = "Where to read the live prices of market makers, for quotes that ask for them. Off unless set.",
        long_help = "Endpoint that serves the prices market makers have given a block builder, such as Titan's https://eu.data.titanbuilder.xyz/data. The node asks it every second, and counts the makers in for `quote_route` and `quote_swap` requests with `makers: true`. In a block without those prices, `quote_swap` transactions take a second route through other pools. Off unless set.",
        help_heading = "RPC options",
        env = "ETHREX_QUOTE_MAKERS"
    )]
    pub quote_makers: Option<String>,
    #[cfg(feature = "quote")]
    #[arg(
        long = "quote.euclid",
        value_name = "URL",
        requires = "quotes",
        help = "Where to ask the market maker Euclid for signed orders, for swaps that ask for it. Off unless set.",
        long_help = "Address of Euclid's service, https://rfq.liquideuclid.com/tycho. For `quote_swap` requests with `requests: true` and a sender, the node looks at the prices there. If they beat the best route, it asks for a signed order, which tells Euclid of the trade, the sender and the recipient, and answers with that if it gives more when tried. Off unless set.",
        help_heading = "RPC options",
        env = "ETHREX_QUOTE_EUCLID"
    )]
    pub quote_euclid: Option<String>,
    #[arg(
        long = "rpc.gascap",
        default_value_t = ethrex_rpc::DEFAULT_RPC_GAS_CAP,
        value_name = "GAS",
        help = "Gas cap for eth_call, eth_estimateGas, eth_createAccessList and debug_traceCall. 0 disables the cap.",
        long_help = "Upper bound on the gas a simulation RPC (eth_call, eth_estimateGas, eth_createAccessList, debug_traceCall) runs with, whatever the request asks for. The memory a call can use grows with its gas, so the cap bounds what one request can make the node allocate. 0 disables the cap.",
        help_heading = "RPC options",
        env = "ETHREX_RPC_GAS_CAP"
    )]
    pub rpc_gas_cap: u64,
    #[arg(
        long = "ws.enabled",
        default_value = "false",
        help = "Enable websocket rpc server. Disabled by default.",
        help_heading = "RPC options",
        env = "ETHREX_ENABLE_WS"
    )]
    pub ws_enabled: bool,
    #[arg(
        long = "ws.addr",
        value_name = "ADDRESS",
        help = "Listening address for the websocket rpc server. Defaults to the http.addr value.",
        long_help = "Listening address for the WebSocket JSON-RPC server. When unset it inherits `--http.addr` (loopback by default). Set it equal to the HTTP address to serve HTTP and WebSocket on a single listener.",
        help_heading = "RPC options",
        env = "ETHREX_WS_ADDR"
    )]
    pub ws_addr: Option<String>,
    #[arg(
        long = "ws.port",
        value_name = "PORT",
        help = "Listening port for the websocket rpc server. Defaults to the http.port value.",
        long_help = "Listening port for the WebSocket JSON-RPC server. When unset it inherits `--http.port`, so an enabled WebSocket shares the HTTP listener unless a different port is given.",
        help_heading = "RPC options",
        env = "ETHREX_WS_PORT"
    )]
    pub ws_port: Option<String>,
    #[arg(
        long = "ipcpath",
        value_name = "PATH",
        help = "Also serve the JSON-RPC API on a Unix domain socket at this path. Off unless set.",
        long_help = "Also serve the JSON-RPC API, `eth_subscribe` included, on a Unix domain socket at this path, readable and writable only by the node's user. It serves the namespaces `--http.api` enables. A stale socket file left at the path is replaced; the file is removed on shutdown. Off unless set.",
        help_heading = "RPC options",
        env = "ETHREX_IPCPATH"
    )]
    pub ipc_path: Option<PathBuf>,
    #[arg(
        long = "rpc.max-blocks-per-filter",
        default_value_t = ethrex_rpc::DEFAULT_MAX_BLOCKS_PER_FILTER,
        value_name = "BLOCKS",
        help = "Maximum block range of a log query. 0 means no limit.",
        long_help = "Maximum block range (toBlock - fromBlock) of an eth_getLogs query or log filter poll. A wider query fails with error -32602 before any block is read; a wider poll reports the first part of its range and leaves the rest to the next poll. 0 means no limit.",
        help_heading = "RPC options",
        env = "ETHREX_RPC_MAX_BLOCKS_PER_FILTER"
    )]
    pub rpc_max_blocks_per_filter: u64,
    #[arg(
        long = "rpc.max-logs-per-response",
        default_value_t = ethrex_rpc::DEFAULT_MAX_LOGS_PER_RESPONSE,
        value_name = "LOGS",
        help = "Maximum logs returned by a log query. 0 means no limit.",
        long_help = "Maximum logs returned by an eth_getLogs query or log filter poll. A query that matches more fails with error -32602 naming the range to retry with; a poll that matches more reports the blocks before the one that goes over and leaves the rest to the next poll. Queries for a single block, and the first block of a poll, are exempt. 0 means no limit.",
        help_heading = "RPC options",
        env = "ETHREX_RPC_MAX_LOGS_PER_RESPONSE"
    )]
    pub rpc_max_logs_per_response: u64,
    #[arg(
        long = "rpc.max-log-query-work",
        default_value_t = ethrex_rpc::DEFAULT_MAX_LOG_QUERY_WORK,
        value_name = "UNITS",
        help = "Maximum scan work of a log query. 0 means no limit.",
        long_help = "Maximum scan work of an eth_getLogs query or log filter poll, estimated as the blocks in its range x the addresses in its filter x the alternatives in its largest topic OR-set, each at least 1. A query with no address and no topic filter reads every block in full and counts 100 per block. A query over it fails with error -32005 before any block is read; a poll over it reports the first part of its range that fits and leaves the rest to the next poll. 0 means no limit.",
        help_heading = "RPC options",
        env = "ETHREX_RPC_MAX_LOG_QUERY_WORK"
    )]
    pub rpc_max_log_query_work: u64,
    #[arg(
        long = "rpc.log-query-work-budget",
        default_value_t = ethrex_rpc::DEFAULT_LOG_QUERY_WORK_BUDGET,
        value_name = "UNITS",
        value_parser = clap::value_parser!(u64).range(1..),
        help = "Total scan work of the log queries running at once.",
        long_help = "Total scan work (see --rpc.max-log-query-work) of the eth_getLogs queries and log filter polls running at once. A query that does not fit fails at once with error -32005. Queries of at most 10000 units do not count against it.",
        help_heading = "RPC options",
        env = "ETHREX_RPC_LOG_QUERY_WORK_BUDGET"
    )]
    pub rpc_log_query_work_budget: u64,
    #[arg(
        long = "authrpc.addr",
        default_value = "127.0.0.1",
        value_name = "ADDRESS",
        help = "Listening address for the authenticated rpc server.",
        help_heading = "RPC options",
        env = "ETHREX_AUTHRPC_ADDR"
    )]
    pub authrpc_addr: String,
    #[arg(
        long = "authrpc.port",
        default_value = "8551",
        value_name = "PORT",
        help = "Listening port for the authenticated rpc server.",
        help_heading = "RPC options",
        env = "ETHREX_AUTHRPC_PORT"
    )]
    pub authrpc_port: String,
    #[arg(
        long = "authrpc.jwtsecret",
        default_value = "jwt.hex",
        value_name = "JWTSECRET_PATH",
        help = "Receives the jwt secret used for authenticated rpc requests.",
        help_heading = "RPC options",
        env = "ETHREX_AUTHRPC_JWTSECRET_PATH"
    )]
    pub authrpc_jwtsecret: String,
    #[arg(
        long = "authrpc.max-inflight-body-size",
        default_value_t = ethrex_rpc::DEFAULT_AUTHRPC_MAX_INFLIGHT_BODY_SIZE as u64,
        value_name = "BYTES",
        // Below one maximum-size body, the budget would lower the per-request cap and
        // reject large payloads, silently stalling block import.
        value_parser = clap::value_parser!(u64).range(ethrex_rpc::AUTHRPC_MAX_BODY_SIZE as u64..),
        help = "Maximum request body bytes the authenticated rpc server holds at once.",
        long_help = "Maximum request body bytes the authenticated rpc server holds at once, across all connections. It counts body bytes, not all the memory a request takes: parsing one uses about as much again. A request whose Content-Length does not fit waits up to 8 seconds for other requests to finish, and is then rejected with HTTP 503 before its body is read. A chunked body is counted as its chunks arrive, and gets the same 503 if a chunk finds no room within 8 seconds. Each request body is also capped at 128 MiB, and a larger one is rejected with HTTP 413. Must be at least that cap, 134217728.",
        help_heading = "RPC options",
        env = "ETHREX_AUTHRPC_MAX_INFLIGHT_BODY_SIZE"
    )]
    pub authrpc_max_inflight_body_size: u64,
    #[arg(long = "p2p.disabled", default_value = "false", value_name = "P2P_DISABLED", action = ArgAction::SetTrue, help_heading = "P2P options", env = "ETHREX_P2P_DISABLED")]
    pub p2p_disabled: bool,
    #[arg(
        long = "p2p.addr",
        value_name = "ADDRESS",
        help = "Bind address for the P2P protocol (UDP discovery and TCP RLPx).",
        long_help = "The address to bind P2P sockets to. Defaults to the local IP. Use 0.0.0.0 (IPv4) or :: (IPv6) to listen on all interfaces. See also --nat.extip to announce a different external address.",
        help_heading = "P2P options",
        env = "ETHREX_P2P_ADDR"
    )]
    pub p2p_addr: Option<String>,
    #[arg(
        long = "nat.extip",
        value_name = "IP",
        help = "External IP address to announce to peers.",
        long_help = "The IP address advertised to other nodes via discovery and ENR. Use this when the node is behind NAT and --p2p.addr is a private/unspecified address. Defaults to the value of --p2p.addr (or the auto-detected local IP if neither is set).",
        help_heading = "P2P options",
        env = "ETHREX_P2P_NAT_EXTIP"
    )]
    pub nat_extip: Option<String>,
    #[arg(
        long = "p2p.port",
        default_value = "30303",
        value_name = "PORT",
        help = "TCP port for the P2P protocol.",
        help_heading = "P2P options",
        env = "ETHREX_P2P_PORT"
    )]
    pub p2p_port: String,
    #[arg(
        long = "discovery.port",
        default_value = "30303",
        value_name = "PORT",
        help = "UDP port for P2P discovery.",
        help_heading = "P2P options",
        env = "ETHREX_P2P_DISCOVERY_PORT"
    )]
    pub discovery_port: String,
    #[arg(
        long = "p2p.discv4",
        default_value_t = true,
        action = ArgAction::Set,
        help = "Enable discv4 discovery.",
        help_heading = "P2P options"
    )]
    pub discv4_enabled: bool,
    #[arg(
        long = "p2p.discv5",
        default_value_t = true,
        action = ArgAction::Set,
        help = "Enable discv5 discovery.",
        help_heading = "P2P options"
    )]
    pub discv5_enabled: bool,
    #[arg(
        long = "p2p.tx-broadcasting-interval",
        default_value_t = BROADCAST_INTERVAL_MS,
        value_name = "INTERVAL_MS",
        help = "Transaction Broadcasting Time Interval (ms) for batching transactions before broadcasting them.",
        help_heading = "P2P options",
        env = "ETHREX_P2P_TX_BROADCASTING_INTERVAL"
    )]
    pub tx_broadcasting_time_interval: u64,
    #[arg(
        long = "p2p.target-peers",
        default_value_t = TARGET_PEERS,
        value_name = "MAX_PEERS",
        help = "Max amount of connected peers.",
        help_heading = "P2P options",
        env = "ETHREX_P2P_TARGET_PEERS"
    )]
    pub target_peers: usize,
    #[arg(
        long = "p2p.lookup-interval",
        default_value_t = INITIAL_LOOKUP_INTERVAL_MS,
        value_name = "INITIAL_LOOKUP_INTERVAL",
        help = "Initial time interval (ms) between RLPx connection attempts. Widens towards 600ms as the target peer count is approached.",
        help_heading = "P2P options",
        env = "ETHREX_P2P_LOOKUP_INTERVAL"
    )]
    pub lookup_interval: f64,
    #[arg(
        long = "builder.extra-data",
        default_value = get_minimal_client_version(),
        value_name = "EXTRA_DATA",
        help = "Block extra data message.",
        help_heading = "Block building options",
        env = "ETHREX_BUILDER_EXTRA_DATA"
    )]
    pub extra_data: String,
    #[arg(
        long = "builder.gas-limit",
        default_value_t = DEFAULT_BUILDER_GAS_CEIL,
        value_name = "GAS_LIMIT",
        help = "Target block gas limit.",
        help_heading = "Block building options",
        env = "ETHREX_BUILDER_GAS_LIMIT"
    )]
    pub gas_limit: u64,
    #[arg(
        long = "builder.max-blobs",
        value_name = "MAX_BLOBS",
        help = "EIP-7872: Maximum blobs per block for local building. Minimum of 1. Defaults to protocol max.",
        help_heading = "Block building options",
        env = "ETHREX_BUILDER_MAX_BLOBS",
        value_parser = clap::value_parser!(u32).range(1..)
    )]
    pub max_blobs_per_block: Option<u32>,
    #[arg(
        long = "precompute-witnesses",
        action = ArgAction::SetTrue,
        default_value = "false",
        help = "Once synced, computes execution witnesses upon receiving newPayload messages and stores them in local storage",
        help_heading = "Node options",
        env = "ETHREX_PRECOMPUTE_WITNESSES"
    )]
    pub precompute_witnesses: bool,
    #[arg(
        long = "blob-sampling",
        action = ArgAction::SetTrue,
        default_value = "false",
        help = "Enable EIP-8070 PeerDAS blob sampling (sampler/provider state machine). Disabled by default; when off the node always acts as provider (p=1.0).",
        help_heading = "P2P options",
        env = "ETHREX_BLOB_SAMPLING"
    )]
    pub blob_sampling: bool,
    #[arg(
        long = "blob-eager-provider",
        action = ArgAction::SetTrue,
        default_value = "false",
        help = "EIP-8070: always act as provider (p=1.0) for every blob tx, bypassing the pseudo-random role decision. Implies --blob-sampling. Not needed for validators: eager mode latches on permanently the first time the CL requests a payload build.",
        help_heading = "P2P options",
        env = "ETHREX_BLOB_EAGER_PROVIDER"
    )]
    pub blob_eager_provider: bool,
    #[arg(
        long = "max-reorg-depth",
        value_name = "MAX_REORG_DEPTH",
        help = "Optional operator override for the maximum reorg depth. Omit for finality-bounded cap. Set to 0 to disable deep reorgs entirely. Set to d to reject reorgs of depth > d.",
        help_heading = "Node options",
        env = "ETHREX_MAX_REORG_DEPTH"
    )]
    pub max_reorg_depth: Option<u64>,
    /// Typed `[storage.ethrexdb]` overrides loaded from `ethrex.toml` (not a CLI flag).
    #[arg(skip)]
    pub ethrexdb_config: ethrex_storage::EthrexDbConfig,
    /// Typed `[storage.self_heal]` overrides loaded from `ethrex.toml` (not a CLI flag).
    #[arg(skip)]
    pub self_heal_config: crate::config::SelfHealConfig,
}

impl Options {
    pub fn default_l1() -> Self {
        Self {
            network: Some(Network::LocalDevnet),
            datadir: DB_ETHREX_DEV_L1.into(),
            dev: true,
            http_addr: "127.0.0.1".to_string(),
            http_port: "8545".to_string(),
            authrpc_port: "8551".to_string(),
            metrics_port: "9090".to_string(),
            authrpc_addr: "localhost".to_string(),
            authrpc_jwtsecret: "jwt.hex".to_string(),
            p2p_port: "30303".into(),
            discovery_port: "30303".into(),
            discv4_enabled: true,
            discv5_enabled: true,
            mempool_max_size: 10_000,
            ..Default::default()
        }
    }

    #[cfg(feature = "l2")]
    pub fn default_l2() -> Self {
        Self {
            network: Some(Network::LocalDevnetL2),
            datadir: DB_ETHREX_DEV_L2.into(),
            metrics_port: "3702".into(),
            metrics_enabled: true,
            dev: true,
            http_addr: "127.0.0.1".into(),
            http_port: "1729".into(),
            authrpc_addr: "localhost".into(),
            authrpc_port: "8551".into(),
            authrpc_jwtsecret: "jwt.hex".into(),
            p2p_port: "30303".into(),
            discovery_port: "30303".into(),
            discv4_enabled: true,
            discv5_enabled: true,
            mempool_max_size: 10_000,
            ..Default::default()
        }
    }
}

impl Default for Options {
    fn default() -> Self {
        Self {
            http_addr: Default::default(),
            http_port: Default::default(),
            http_api: ethrex_rpc::DEFAULT_HTTP_API.to_vec(),
            #[cfg(feature = "quote")]
            quote_pairs: vec![],
            #[cfg(feature = "quote")]
            quote_any: false,
            #[cfg(feature = "quote")]
            quote_makers: None,
            #[cfg(feature = "quote")]
            quote_euclid: None,
            rpc_gas_cap: ethrex_rpc::DEFAULT_RPC_GAS_CAP,
            ws_enabled: false,
            ws_addr: Default::default(),
            ws_port: Default::default(),
            ipc_path: None,
            rpc_max_blocks_per_filter: ethrex_rpc::DEFAULT_MAX_BLOCKS_PER_FILTER,
            rpc_max_logs_per_response: ethrex_rpc::DEFAULT_MAX_LOGS_PER_RESPONSE,
            rpc_max_log_query_work: ethrex_rpc::DEFAULT_MAX_LOG_QUERY_WORK,
            rpc_log_query_work_budget: ethrex_rpc::DEFAULT_LOG_QUERY_WORK_BUDGET,
            log_level: Level::INFO,
            log_color: Default::default(),
            log_dir: None,
            authrpc_addr: Default::default(),
            authrpc_port: Default::default(),
            authrpc_jwtsecret: Default::default(),
            authrpc_max_inflight_body_size: ethrex_rpc::DEFAULT_AUTHRPC_MAX_INFLIGHT_BODY_SIZE
                as u64,
            p2p_disabled: Default::default(),
            p2p_addr: None,
            nat_extip: None,
            p2p_port: Default::default(),
            discovery_port: Default::default(),
            discv4_enabled: true,
            discv5_enabled: true,
            network: Default::default(),
            bootnodes: Default::default(),
            datadir: Default::default(),
            #[cfg(all(feature = "ethrexdb", target_os = "linux"))]
            instant_boot: None,
            storage_backend: None,
            history_cache_size: None,
            code_cache_size: None,
            syncmode: Default::default(),
            snapshot: Default::default(),
            snap_version: Default::default(),
            history_chain: Default::default(),
            history_transactions: Default::default(),
            metrics_addr: "0.0.0.0".to_owned(),
            metrics_port: Default::default(),
            metrics_enabled: Default::default(),
            metrics_profiling: false,
            stream_enabled: false,
            stream_socket: None,
            stream_buffer_blocks: ethrex_blockchain::streams::DEFAULT_STREAM_BUFFER_BLOCKS,
            stream_max_subscribers: ethrex_blockchain::streams::DEFAULT_STREAM_MAX_SUBSCRIBERS,
            dev: Default::default(),
            force: false,
            mempool_max_size: Default::default(),
            mempool_min_tip: DEFAULT_MIN_TIP_WEI,
            mempool_private: false,
            mempool_price_bump: DEFAULT_PRICE_BUMP_PERCENT,
            mempool_blob_price_bump: DEFAULT_BLOB_PRICE_BUMP_PERCENT,
            mempool_gap_admit_occupancy_threshold: DEFAULT_GAP_ADMIT_OCCUPANCY_THRESHOLD,
            mempool_max_queued_txs_per_account: DEFAULT_MAX_QUEUED_TXS_PER_ACCOUNT,
            tx_broadcasting_time_interval: BROADCAST_INTERVAL_MS,
            target_peers: Default::default(),
            lookup_interval: INITIAL_LOOKUP_INTERVAL_MS,
            extra_data: get_minimal_client_version(),
            gas_limit: DEFAULT_BUILDER_GAS_CEIL,
            max_blobs_per_block: None,
            precompute_witnesses: false,
            no_migrate: false,
            skip_genesis_validation: false,
            verify_database: false,
            no_precompile_cache: false,
            no_bal_parallel_exec: false,
            no_bal_prefetch: false,
            no_bal_parallel_trie: false,
            blob_sampling: false,
            blob_eager_provider: false,
            max_reorg_depth: None,
            ethrexdb_config: Default::default(),
            self_heal_config: Default::default(),
        }
    }
}

#[allow(clippy::large_enum_variant)]
#[derive(ClapSubcommand)]
pub enum Subcommand {
    #[command(name = "removedb", about = "Remove the database")]
    RemoveDB {
        #[arg(long = "datadir", value_name = "DATABASE_DIRECTORY", default_value = default_datadir().into_os_string(), required = false)]
        datadir: PathBuf,
        #[arg(long = "force", help = "Force remove the database without confirmation", action = clap::ArgAction::SetTrue)]
        force: bool,
    },
    #[command(
        name = "import",
        about = "Import blocks to the database",
        long_about = "Import blocks to the database.

If a block of a file fails, the head usually stays where it was. A file that extends the chain of an L1, but has too many blocks or needs too much memory to be taken back as a whole, is imported in chunks instead. If a block of it fails, the head is the last block of the chunk before, and the corrected file goes on from there. Set ETHREX_IMPORT_ALLOW_PARTIAL=0 to refuse such files and keep the head."
    )]
    Import {
        #[arg(
            required = true,
            value_name = "FILE_PATH/FOLDER",
            help = "Path to a RLP chain file or a folder containing files with individual Blocks"
        )]
        path: String,
        #[arg(long = "removedb", action = ArgAction::SetTrue)]
        removedb: bool,
        #[arg(long, action = ArgAction::SetTrue)]
        l2: bool,
    },
    #[command(
        name = "import-bench",
        about = "Import blocks to the database for benchmarking"
    )]
    ImportBench {
        #[arg(
            required = true,
            value_name = "FILE_PATH/FOLDER",
            help = "Path to a RLP chain file or a folder containing files with individual Blocks"
        )]
        path: String,
        #[arg(long = "removedb", action = ArgAction::SetTrue)]
        removedb: bool,
        #[arg(long, action = ArgAction::SetTrue)]
        l2: bool,
        #[arg(
            long = "export-bal",
            value_name = "FILE",
            help = "Export BALs produced during sequential execution to a single RLP file (concatenated, one per block). All BALs are buffered in memory before writing; suitable for benchmark-sized runs, not 100k+ block exports."
        )]
        export_bal: Option<String>,
        #[arg(
            long = "with-bal",
            value_name = "FILE",
            help = "Load BALs from a single RLP file and use the parallel execution path. The entire file is decoded into memory upfront; suitable for benchmark-sized runs, not 100k+ blocks.",
            conflicts_with = "export_bal"
        )]
        with_bal: Option<String>,
    },
    #[cfg(feature = "ethrexdb")]
    #[command(
        name = "pgo-train",
        hide = true,
        about = "Run deterministic self-contained SST + Engine API PGO training workload"
    )]
    PgoTrain {
        #[arg(
            long = "dir",
            required = true,
            value_name = "TRAINING_DIRECTORY",
            help = "Dedicated directory for PGO training database and corpus (must be empty or non-existent for --phase seed/all)"
        )]
        dir: PathBuf,
        #[arg(
            long = "chain",
            required = true,
            value_name = "CHAIN_RLP_PATH",
            help = "Path to the mainnet-mix RLP chain fixture (e.g. fixtures/pgo/chain.rlp)"
        )]
        chain: PathBuf,
        #[arg(long = "phase", required = true, value_enum)]
        phase: crate::pgo_train::PgoTrainPhase,
    },
    #[command(
        name = "export",
        about = "Export blocks in the current chain into a file in rlp encoding"
    )]
    Export {
        #[arg(
            required = true,
            value_name = "FILE_PATH",
            help = "Path to the file where the rlp blocks will be written to"
        )]
        path: String,
        #[arg(
            long = "first",
            value_name = "NUMBER",
            help = "First block number to export"
        )]
        first: Option<u64>,
        #[arg(
            long = "last",
            value_name = "NUMBER",
            help = "Last block number to export"
        )]
        last: Option<u64>,
    },
    #[command(
        name = "compute-state-root",
        about = "Compute the state root from a genesis file"
    )]
    ComputeStateRoot {
        #[arg(
            required = true,
            long = "path",
            value_name = "GENESIS_FILE_PATH",
            help = "Path to the genesis json file"
        )]
        genesis_path: PathBuf,
    },
    #[command(
        name = "check-db",
        about = "Check the database for consistency (run it on a stopped node)",
        long_about = "Verify the durable EthrexDB state root, contract bytecode and canonical chain. \
                      The database is opened read-only and never written to. Run it on a stopped \
                      node or on a checkpoint copy of its datadir: on a running node it sees the \
                      database as of the moment it opened it, without the state the node holds \
                      in memory, and may report problems that are not there. Exits non-zero \
                      when a problem is found."
    )]
    CheckDb {
        #[arg(
            long = "accounts-only",
            action = ArgAction::SetTrue,
            help = "Skip legacy per-account storage checks (native verification covers the full state)"
        )]
        accounts_only: bool,
        #[arg(long = "skip-trie", action = ArgAction::SetTrue, help = "Skip the trie check (native state and code are checked unless both state checks are skipped)")]
        skip_trie: bool,
        #[arg(
            long = "skip-flat",
            action = ArgAction::SetTrue,
            help = "Skip the flat key-value checks (leaf matching and root rebuild)"
        )]
        skip_flat: bool,
        #[arg(
            long = "skip-chain",
            action = ArgAction::SetTrue,
            help = "Skip the canonical chain scan (head pointers and head state are still checked)"
        )]
        skip_chain: bool,
        #[arg(
            long = "deep",
            action = ArgAction::SetTrue,
            help = "Also check every record and index block of the chain history, and the anchors of the state tree. Reads the whole database"
        )]
        deep: bool,
        #[arg(
            long = "chain-from",
            value_name = "NUMBER",
            help = "First block of the canonical chain scan (default: earliest stored block)"
        )]
        chain_from: Option<u64>,
        #[arg(
            long = "account-start",
            value_name = "HASH",
            requires = "account_end",
            help = "Walk only accounts whose hashed address is in [account-start, account-end]; \
                    disables the flat root rebuild"
        )]
        account_start: Option<ethrex_common::H256>,
        #[arg(long = "account-end", value_name = "HASH", requires = "account_start")]
        account_end: Option<ethrex_common::H256>,
        #[arg(
            long = "max-problems",
            value_name = "N",
            default_value_t = 50,
            help = "Problems to print (all are counted)"
        )]
        max_problems: usize,
        #[arg(
            long = "workers",
            value_name = "N",
            help = "Worker threads (default: available cores, at most 16)"
        )]
        workers: Option<usize>,
    },
    #[command(
        name = "repack-db",
        about = "Write a smaller copy of the database to a new directory",
        long_about = "Write a smaller copy of the database to a new directory: denser state pages, \
                      compressed bytecode and compact headers. The database is only read. Its node must have stopped \
                      cleanly. Check the copy with `check-db`, then use it as the datadir. L2 nodes \
                      are not supported."
    )]
    RepackDb {
        #[arg(
            value_name = "NEW_DATADIR",
            help = "Base directory for the copy. The network's folder in it must not exist"
        )]
        output: PathBuf,
        #[arg(
            long = "leaf-fill",
            value_name = "FRACTION",
            default_value_t = 0.95,
            help = "How full to make state pages. Fuller pages save space and split sooner"
        )]
        leaf_fill: f64,
    },
    #[command(name = "repl", about = "Interactive REPL for Ethereum JSON-RPC")]
    Repl {
        /// JSON-RPC endpoint URL
        #[arg(short = 'e', long, default_value = "http://localhost:8545")]
        endpoint: String,

        /// Authenticated RPC endpoint URL (for engine namespace)
        #[arg(long = "authrpc.endpoint", default_value = "http://localhost:8551")]
        authrpc_endpoint: String,

        /// Path to JWT secret file for authenticated RPC (hex-encoded)
        #[arg(long = "authrpc.jwtsecret")]
        authrpc_jwtsecret: Option<String>,

        /// Path to command history file
        #[arg(long, default_value = "~/.ethrex/history")]
        history_file: String,

        /// Execute a single command and exit
        #[arg(short = 'x', long)]
        execute: Option<String>,
    },
    #[command(
        name = "doctor",
        about = "Run read-only host, storage, and configuration health diagnostics"
    )]
    Doctor {
        #[arg(
            long = "datadir",
            value_name = "DATABASE_DIRECTORY",
            help = "Base data directory to inspect (defaults to configured or default datadir)"
        )]
        datadir: Option<PathBuf>,
        #[arg(
            long = "config",
            value_name = "CONFIG_FILE_PATH",
            help = "Path to an ethrex.toml configuration file to validate and inspect"
        )]
        config: Option<PathBuf>,
        #[arg(
            long = "json",
            action = ArgAction::SetTrue,
            help = "Emit machine-readable JSON diagnostics report to stdout"
        )]
        json: bool,
        /// Populated by `CLI::from_matches_with_config` (not a CLI flag).
        #[arg(skip)]
        resolved_config: crate::doctor::DoctorConfigStatus,
    },
    #[cfg(feature = "l2")]
    #[command(name = "l2")]
    L2(crate::l2::L2Command),
    #[cfg(feature = "fork")]
    #[command(
        name = "fork",
        about = "Zero-copy, cryptographically verified Ethereum fork & local simulator (drop-in Anvil replacement)"
    )]
    Fork(crate::fork::ForkCommand),
    /// Pack, verify or restore an offline EthrexDB snapshot.
    #[cfg(feature = "ethrexdb")]
    Clone(ethrex_clone::CloneCommand),
    #[cfg(feature = "partial")]
    #[command(
        name = "partial-stateful-node",
        visible_alias = "psn",
        about = "Run a partial stateful node: proven partial state kept current with block access lists"
    )]
    PartialStatefulNode(crate::partial::PartialCommand),
}

/// Run `ethrex clone` with this binary's networks and the data epoch that a new node with these
/// settings would get.
#[cfg(all(feature = "ethrexdb", target_os = "linux"))]
pub fn run_clone(
    command: ethrex_clone::CloneCommand,
    self_heal: &crate::config::SelfHealConfig,
) -> eyre::Result<()> {
    use crate::labs_self_heal::{
        requested_data_epoch_from_env_or_config, resolve_l1_storage_policy_with_config,
    };
    let (policy_config, epoch_config) = (self_heal.clone(), self_heal.clone());
    let host = ethrex_clone::Host {
        network: |name| {
            let network = Network::from(name);
            Ok((network.get_genesis()?, network.datadir_suffix()))
        },
        data_epoch: Box::new(move |datadir| {
            let mode = SyncMode::Snap;
            let policy = resolve_l1_storage_policy_with_config(
                datadir,
                false,
                None,
                &mode,
                false,
                &policy_config,
            )?;
            Ok(policy.data_epoch)
        }),
        requested_epoch: Box::new(move || {
            Ok(requested_data_epoch_from_env_or_config(&epoch_config)?)
        }),
    };
    command.run_with(host).map_err(|err| eyre::eyre!("{err:#}"))
}

/// Other systems have only the commands that need neither.
#[cfg(all(feature = "ethrexdb", not(target_os = "linux")))]
pub fn run_clone(
    command: ethrex_clone::CloneCommand,
    _self_heal: &crate::config::SelfHealConfig,
) -> eyre::Result<()> {
    command.run().map_err(|err| eyre::eyre!("{err:#}"))
}

impl Subcommand {
    pub async fn run(self, opts: &Options) -> eyre::Result<()> {
        #[cfg(feature = "ethrexdb")]
        if let Self::Clone(command) = self {
            return run_clone(command, &opts.self_heal_config);
        }
        let network = get_network(opts);
        // For subcommands that touch a network-suffixed datadir, parse and validate `genesis`
        // ONCE up front and derive `effective_datadir` strictly from that validated object BEFORE
        // tracing or directory creation so `import --l2` / `import-bench --l2` can validate BOTH
        // backend selection AND actual datadir layout with zero filesystem side effects.
        let validated_genesis = match &self {
            Subcommand::RemoveDB { .. }
            | Subcommand::Import { .. }
            | Subcommand::ImportBench { .. }
            | Subcommand::Export { .. }
            | Subcommand::CheckDb { .. }
            | Subcommand::RepackDb { .. } => Some(network.get_genesis()?),
            _ => None,
        };
        let effective_datadir = match validated_genesis.as_ref() {
            Some(genesis) => {
                compute_effective_datadir_with_genesis(&opts.datadir, &network, genesis, opts.dev)
            }
            None => compute_effective_datadir(&opts.datadir, &network, opts.dev),
        };

        // Validate `import --l2` / `import-bench --l2` backend AND existing datadir layout
        // before tracing/log-dir creation,
        // base datadir locking, or migration so rejected L2 imports create zero side effects.
        // Always inspect `effective_datadir`; inspect the unsuffixed base `opts.datadir` ONLY
        // when it is an eligible migration source (chain-aware), so an unrelated legacy EthrexDB
        // database belonging to another network does not block L2 import into its own network dir.
        if let Subcommand::Import { l2: true, .. } | Subcommand::ImportBench { l2: true, .. } =
            &self
        {
            validate_l2_selection_and_datadir(
                opts.storage_backend,
                Some(&effective_datadir),
                "L2 import",
            )?;
            let expected_cid = validated_genesis.as_ref().map(|g| g.config.chain_id);
            if effective_datadir != opts.datadir
                && !is_memory_datadir(&effective_datadir)
                && opts.datadir.exists()
                && crate::initializers::assess_legacy_datadir_migration_readonly(
                    &opts.datadir,
                    &effective_datadir,
                    expected_cid,
                    opts.no_migrate,
                )?
            {
                validate_l2_selection_and_datadir(
                    opts.storage_backend,
                    Some(&opts.datadir),
                    "L2 import",
                )?;
            }
        }

        // L2 has its own init_tracing because of the ethrex monitor; `doctor` prints clean
        // stdout (including machine-readable `--json`) and never writes log files or locks datadir.
        let _guard = match &self {
            Self::Doctor { .. } => None,
            #[cfg(feature = "l2")]
            Self::L2(_) => None,
            // The partial stateful node initializes tracing from its own flattened options.
            #[cfg(feature = "fork")]
            Self::Fork(_) => None,
            #[cfg(feature = "partial")]
            Self::PartialStatefulNode(_) => None,
            _ => {
                let (_, guard) = init_tracing(opts);
                guard
            }
        };

        if let Subcommand::Doctor {
            datadir,
            json,
            resolved_config,
            ..
        } = self
        {
            return crate::doctor::run_doctor(crate::doctor::DoctorInputs {
                effective_opts: opts.clone(),
                doctor_datadir: datadir,
                config_status: resolved_config,
                runtime_config: None,
                json,
            });
        }

        // Validate the requested backend and any legacy migration source before moving files.
        let detect_dir_ethrexdb_only = |dir: &Path| -> eyre::Result<Option<&'static str>> {
            if is_memory_datadir(dir) || !dir.exists() {
                return Ok(None);
            }
            if dir
                .join(crate::labs_self_heal::TRANSITION_MARKER_FILENAME)
                .try_exists()?
            {
                let (source, target) = crate::labs_self_heal::read_transition_marker_backends(dir)?;
                return Ok(ethrexdb_backend_static_name(target)
                    .or_else(|| source.and_then(ethrexdb_backend_static_name)));
            }
            let (existing, _, _) = crate::labs_self_heal::detect_existing_datadir_state(dir)?;
            Ok(existing.as_deref().and_then(ethrexdb_backend_static_name))
        };
        match &self {
            Subcommand::Import { .. } | Subcommand::ImportBench { .. } => {
                let expected_cid = validated_genesis.as_ref().map(|g| g.config.chain_id);
                let migration_candidate = !is_memory_datadir(&effective_datadir)
                    && opts.datadir != effective_datadir
                    && opts.datadir.exists()
                    && crate::initializers::assess_legacy_datadir_migration_readonly(
                        &opts.datadir,
                        &effective_datadir,
                        expected_cid,
                        opts.no_migrate,
                    )?;
                let source_backend = if migration_candidate {
                    detect_dir_ethrexdb_only(&opts.datadir)?
                } else {
                    None
                };
                let detected_backend =
                    offline_command_ethrexdb_backend(opts.storage_backend, &effective_datadir)?
                        .or(source_backend);
                if let Some(backend) = detected_backend
                    && !cfg!(feature = "ethrexdb")
                {
                    return Err(eyre::eyre!(
                        "storage backend '{backend}' requested or detected on disk, but this ethrex binary was compiled without the `ethrexdb` Cargo feature"
                    ));
                }
            }
            Subcommand::Export { .. } => {
                let expected_cid = validated_genesis.as_ref().map(|g| g.config.chain_id);
                let migration_candidate = !is_memory_datadir(&effective_datadir)
                    && opts.datadir != effective_datadir
                    && opts.datadir.exists()
                    && crate::initializers::assess_legacy_datadir_migration_readonly(
                        &opts.datadir,
                        &effective_datadir,
                        expected_cid,
                        opts.no_migrate,
                    )?;
                let source_backend = if migration_candidate {
                    detect_dir_ethrexdb_only(&opts.datadir)?
                } else {
                    None
                };
                let detected_backend =
                    offline_command_ethrexdb_backend(opts.storage_backend, &effective_datadir)?
                        .or(source_backend);
                if let Some(backend) = detected_backend
                    && !cfg!(feature = "ethrexdb")
                {
                    return Err(eyre::eyre!(
                        "storage backend '{backend}' requested or detected on disk, but this ethrex binary was compiled without the `ethrexdb` Cargo feature"
                    ));
                }
            }
            _ => {}
        }

        // For subcommands that use the store, serialize any migration from the old unsuffixed
        // datadir layout under an exclusive lock on `opts.datadir`.
        match &self {
            Subcommand::Import { .. }
            | Subcommand::ImportBench { .. }
            | Subcommand::Export { .. }
                if !is_memory_datadir(&effective_datadir)
                    && opts.datadir != effective_datadir
                    && opts.datadir.exists() =>
            {
                let _base_lock = crate::labs_self_heal::DatadirLock::try_acquire(&opts.datadir)?;
                let expected_chain_id = validated_genesis
                    .as_ref()
                    .expect("validated genesis for migrating subcommand")
                    .config
                    .chain_id;
                crate::initializers::migrate_datadir_if_needed_with_chain_id(
                    &opts.datadir,
                    &effective_datadir,
                    &network,
                    expected_chain_id,
                    opts.no_migrate,
                )?;
            }
            _ => {}
        }

        match self {
            Subcommand::RemoveDB { datadir, force } => {
                let genesis = validated_genesis.expect("validated genesis for RemoveDB");
                let effective =
                    compute_effective_datadir_with_genesis(&datadir, &network, &genesis, opts.dev);
                // Reject symlinked base datadir BEFORE acquiring any lock, coordinate standalone
                // removal with migration using base -> effective lock ordering, reject symlinked
                // network suffixes (e.g. `A/mainnet -> B`), and never create an empty target
                // subdir if absent (which would suppress subsequent automatic migration).
                if !is_memory_datadir(&effective) {
                    ethrex_storage::verify_dir_path_no_symlink(&datadir)?;
                }
                let _base_lock =
                    if !is_memory_datadir(&effective) && effective != datadir && datadir.exists() {
                        Some(crate::labs_self_heal::DatadirLock::try_acquire(&datadir)?)
                    } else {
                        None
                    };
                if !is_memory_datadir(&effective)
                    && effective != datadir
                    && let Some(suffix) = effective.file_name().and_then(|s| s.to_str())
                {
                    ethrex_storage::verify_datadir_child_no_symlink(&datadir, suffix)?;
                }
                if effective != datadir && has_valid_db(&datadir) && !has_valid_db(&effective) {
                    warn!(
                        "Database found at old location {datadir:?} but removedb targets {effective:?}. \
                         Run with --datadir {datadir:?} or migrate first.",
                    );
                }
                let _ =
                    remove_db_locked_if_exists(&effective, force, Some(&opts.authrpc_jwtsecret))?;
            }
            Subcommand::Import { path, removedb, l2 } => {
                let ethrexdb_backend =
                    offline_command_ethrexdb_backend(opts.storage_backend, &effective_datadir)?;
                if let Some(backend) = ethrexdb_backend
                    && !cfg!(feature = "ethrexdb")
                {
                    return Err(eyre::eyre!(
                        "storage backend '{backend}' requested, but this ethrex binary was compiled without the `ethrexdb` Cargo feature"
                    ));
                }
                let genesis = validated_genesis.expect("validated genesis for Import");
                let import_files = resolve_import_files(&path)?;
                let _ = crate::labs_self_heal::requested_data_epoch_from_env_or_config(
                    &opts.self_heal_config,
                )?;
                ethrex_storage::validate_ethrexdb_io_config(&opts.ethrexdb_config)?;
                if let Some(cache_size) = opts.history_cache_size {
                    ethrex_storage::validate_history_cache_size(cache_size)?;
                }
                if ethrexdb_backend.is_some()
                    && !crate::utils::is_memory_datadir(&effective_datadir)
                {
                    if effective_datadir.exists() {
                        ethrex_storage::probe_ethrexdb_io_capabilities_with_config_opts(
                            &effective_datadir,
                            &opts.ethrexdb_config,
                            removedb,
                        )?;
                    }
                    crate::initializers::validate_external_code_slab_collisions_with_config_opts(
                        &effective_datadir,
                        &opts.authrpc_jwtsecret,
                        opts.ipc_path.as_deref(),
                        &opts.ethrexdb_config,
                        removedb,
                    )?;
                }
                let held_lock = if removedb {
                    match remove_db_locked(
                        &effective_datadir,
                        opts.force,
                        Some(&opts.authrpc_jwtsecret),
                        l2,
                        opts.storage_backend,
                    )? {
                        RemoveDbOutcome::Removed(lock) => lock,
                        RemoveDbOutcome::Canceled => return Ok(()),
                    }
                } else {
                    None
                };

                let blockchain_type = if l2 {
                    BlockchainType::L2(L2Config::default())
                } else {
                    BlockchainType::L1
                };
                let store_config = ethrex_storage::StoreConfig {
                    code_cache_size: opts.code_cache_size,
                    ethrexdb: opts.ethrexdb_config.clone(),
                    ..opts
                        .history_cache_size
                        .map(ethrex_storage::StoreConfig::with_history_cache_size)
                        .unwrap_or_default()
                };
                // Preserve the selected backend across --removedb.
                let resolved_backend = opts
                    .storage_backend
                    .map(StorageBackendArg::as_str)
                    .or_else(|| (!l2).then_some(ethrexdb_backend).flatten());
                import_blocks_with_backend_and_lock(
                    &path,
                    import_files,
                    &effective_datadir,
                    genesis,
                    BlockchainOptions {
                        max_mempool_size: opts.mempool_max_size,
                        r#type: blockchain_type,
                        ..Default::default()
                    },
                    resolved_backend,
                    held_lock,
                    store_config,
                    &opts.self_heal_config,
                )
                .await?;
            }
            Subcommand::ImportBench {
                path,
                removedb,
                l2,
                export_bal,
                with_bal,
            } => {
                let ethrexdb_backend =
                    offline_command_ethrexdb_backend(opts.storage_backend, &effective_datadir)?;
                if let Some(backend) = ethrexdb_backend
                    && !cfg!(feature = "ethrexdb")
                {
                    return Err(eyre::eyre!(
                        "storage backend '{backend}' requested, but this ethrex binary was compiled without the `ethrexdb` Cargo feature"
                    ));
                }
                let genesis = validated_genesis.expect("validated genesis for ImportBench");
                let import_files = resolve_import_files(&path)?;
                let _ = crate::labs_self_heal::requested_data_epoch_from_env_or_config(
                    &opts.self_heal_config,
                )?;
                ethrex_storage::validate_ethrexdb_io_config(&opts.ethrexdb_config)?;
                if let Some(cache_size) = opts.history_cache_size {
                    ethrex_storage::validate_history_cache_size(cache_size)?;
                }
                if ethrexdb_backend.is_some()
                    && !crate::utils::is_memory_datadir(&effective_datadir)
                {
                    if effective_datadir.exists() {
                        ethrex_storage::probe_ethrexdb_io_capabilities_with_config_opts(
                            &effective_datadir,
                            &opts.ethrexdb_config,
                            removedb,
                        )?;
                    }
                    crate::initializers::validate_external_code_slab_collisions_with_config_opts(
                        &effective_datadir,
                        &opts.authrpc_jwtsecret,
                        opts.ipc_path.as_deref(),
                        &opts.ethrexdb_config,
                        removedb,
                    )?;
                }
                // Validate `--export-bal` up front (and when `--removedb` is requested, re-capture
                // persisted external CodeSlab exclusions + re-validate STRICTLY UNDER BOTH
                // `DatadirLock` and the native history `LOCK` immediately before wiping a single
                // file so no concurrent writer can swap bindings in the pre-wipe window!).
                if let Some(bal_out) = export_bal.as_deref() {
                    validate_export_output_path(
                        Path::new(bal_out),
                        &effective_datadir,
                        &opts.ethrexdb_config,
                        &[],
                    )?;
                }
                let mut pre_remove_external_slabs: Vec<PathBuf> = Vec::new();
                let held_lock = if removedb {
                    match remove_db_locked_with_pre_wipe_hook(
                        &effective_datadir,
                        opts.force,
                        Some(&opts.authrpc_jwtsecret),
                        l2,
                        opts.storage_backend,
                        |locked_dir| {
                            if let Some(bal_out) = export_bal.as_deref()
                                && !crate::utils::is_memory_datadir(locked_dir)
                            {
                                if !cfg!(feature = "ethrexdb")
                                    && let Some(existing_edb) =
                                        detect_dir_ethrexdb_only(locked_dir)?
                                {
                                    return Err(eyre::eyre!(
                                        "cannot safely run `import-bench --removedb --export-bal` against existing `{existing_edb}` datadir {} without the `ethrexdb` Cargo feature (persisted external CodeSlab bindings cannot be verified)",
                                        locked_dir.display()
                                    ));
                                }
                                pre_remove_external_slabs =
                                    ethrex_storage::external_code_slab_paths_for_export_guard(
                                        locked_dir,
                                        &opts.ethrexdb_config,
                                    )?;
                                validate_export_output_path(
                                    Path::new(bal_out),
                                    locked_dir,
                                    &opts.ethrexdb_config,
                                    &pre_remove_external_slabs,
                                )?;
                            }
                            Ok(())
                        },
                    )? {
                        RemoveDbOutcome::Removed(lock) => lock,
                        RemoveDbOutcome::Canceled => return Ok(()),
                    }
                } else {
                    None
                };
                info!("ethrex version: {}", get_client_version());

                let blockchain_type = if l2 {
                    BlockchainType::L2(L2Config::default())
                } else {
                    BlockchainType::L1
                };
                let store_config = ethrex_storage::StoreConfig {
                    code_cache_size: opts.code_cache_size,
                    ethrexdb: opts.ethrexdb_config.clone(),
                    ..opts
                        .history_cache_size
                        .map(ethrex_storage::StoreConfig::with_history_cache_size)
                        .unwrap_or_default()
                };
                let resolved_backend = opts
                    .storage_backend
                    .map(StorageBackendArg::as_str)
                    .or_else(|| (!l2).then_some(ethrexdb_backend).flatten());
                import_blocks_bench_with_store_config_and_backend_and_lock(
                    &path,
                    import_files,
                    &effective_datadir,
                    genesis,
                    store_config,
                    BlockchainOptions {
                        r#type: blockchain_type,
                        perf_logs_enabled: true,
                        precompile_cache_enabled: !opts.no_precompile_cache,
                        bal_parallel_exec_enabled: !opts.no_bal_parallel_exec,
                        bal_prefetch_enabled: !opts.no_bal_prefetch,
                        bal_parallel_trie_enabled: !opts.no_bal_parallel_trie,
                        ..Default::default()
                    },
                    export_bal.as_deref(),
                    with_bal.as_deref(),
                    resolved_backend,
                    held_lock,
                    &opts.self_heal_config,
                    &pre_remove_external_slabs,
                )
                .await?;
            }
            #[cfg(feature = "ethrexdb")]
            Subcommand::PgoTrain { dir, chain, phase } => {
                let genesis = network.get_genesis()?;
                crate::pgo_train::run_pgo_train(&dir, &chain, genesis, phase).await?;
            }
            Subcommand::Export { path, first, last } => {
                validate_export_output_path(
                    Path::new(&path),
                    &effective_datadir,
                    &opts.ethrexdb_config,
                    &[],
                )?;
                if offline_command_ethrexdb_backend(opts.storage_backend, &effective_datadir)?
                    .is_some()
                    && !crate::utils::is_memory_datadir(&effective_datadir)
                {
                    crate::initializers::validate_external_code_slab_collisions_with_config(
                        &effective_datadir,
                        &opts.authrpc_jwtsecret,
                        opts.ipc_path.as_deref(),
                        &opts.ethrexdb_config,
                    )?;
                }
                export_blocks_with_backend_and_config(
                    &path,
                    &effective_datadir,
                    first,
                    last,
                    opts.storage_backend.map(StorageBackendArg::as_str),
                    ethrex_storage::StoreConfig {
                        code_cache_size: opts.code_cache_size,
                        ethrexdb: opts.ethrexdb_config.clone(),
                        ..opts
                            .history_cache_size
                            .map(ethrex_storage::StoreConfig::with_history_cache_size)
                            .unwrap_or_default()
                    },
                )
                .await?;
            }
            Subcommand::CheckDb {
                accounts_only,
                skip_trie,
                skip_flat,
                skip_chain,
                deep,
                chain_from,
                account_start,
                account_end,
                max_problems,
                workers,
            } => {
                let defaults = ethrex_storage::integrity::IntegrityOptions::default();
                let check_opts = ethrex_storage::integrity::IntegrityOptions {
                    trie: !skip_trie,
                    flat: !skip_flat,
                    chain: !skip_chain,
                    deep,
                    chain_from,
                    accounts_only,
                    account_range: account_start.zip(account_end),
                    max_problems,
                    workers: workers.unwrap_or(defaults.workers),
                    ..defaults
                };
                check_db(&effective_datadir, check_opts).await?;
            }
            Subcommand::RepackDb { output, leaf_fill } => {
                // The copy keeps the network's folder, so that `output` works as `--datadir`.
                let output = match effective_datadir.strip_prefix(&opts.datadir) {
                    Ok(network_dir) => output.join(network_dir),
                    Err(_) => output,
                };
                repack_db(&effective_datadir, output, leaf_fill).await?;
            }
            Subcommand::ComputeStateRoot { genesis_path } => {
                let genesis = Network::from(genesis_path).get_genesis()?;
                let state_root = genesis.compute_state_root();
                println!("{state_root:#x}");
            }
            Subcommand::Repl {
                endpoint,
                authrpc_endpoint,
                authrpc_jwtsecret,
                history_file,
                execute,
            } => {
                ethrex_repl::run(
                    endpoint,
                    authrpc_endpoint,
                    authrpc_jwtsecret,
                    history_file,
                    execute,
                )
                .await;
            }
            Subcommand::Doctor { .. } => unreachable!("handled before tracing/datadir init"),
            #[cfg(feature = "l2")]
            Subcommand::L2(command) => {
                // Options before the subcommand are not the ones of the L2 node.
                eyre::ensure!(!opts.verify_database, "--verify-database is for L1 nodes");
                command.run(opts.storage_backend).await?
            }
            #[cfg(feature = "fork")]
            Subcommand::Fork(command) => command.run().await?,
            #[cfg(feature = "ethrexdb")]
            Subcommand::Clone(_) => unreachable!("handled before tracing/datadir init"),
            #[cfg(feature = "partial")]
            Subcommand::PartialStatefulNode(command) => command.run().await?,
        }

        Ok(())
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub enum LogColor {
    #[default]
    Auto,
    Always,
    Never,
}

impl Display for LogColor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            LogColor::Auto => write!(f, "auto"),
            LogColor::Always => write!(f, "always"),
            LogColor::Never => write!(f, "never"),
        }
    }
}

impl FromStr for LogColor {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.to_lowercase().as_str() {
            "auto" => Ok(LogColor::Auto),
            "always" => Ok(LogColor::Always),
            "never" => Ok(LogColor::Never),
            _ => Err(format!(
                "Invalid log color '{}'. Expected: auto, always, or never",
                s
            )),
        }
    }
}

/// Acquires exclusive datadir ownership unconditionally before wiping database state,
/// preserving interactive confirmation when `force == false` and returning the held
/// [`crate::labs_self_heal::DatadirLock`] so callers can continue straight into store open
/// with zero lock-release gap.
fn ethrexdb_backend_static_name(name: &str) -> Option<&'static str> {
    match name {
        "ethrexdb" => Some("ethrexdb"),
        "ethrexdb-pure" => Some("ethrexdb-pure"),
        _ => None,
    }
}

fn offline_command_ethrexdb_backend(
    opts_backend: Option<StorageBackendArg>,
    datadir: &Path,
) -> eyre::Result<Option<&'static str>> {
    if let Some(backend) = opts_backend {
        return Ok(backend.is_ethrexdb().then_some(backend.as_str()));
    }
    if let Some(env_b) = crate::labs_self_heal::read_env_utf8_strict("ETHREX_STORAGE_BACKEND")?
        && !env_b.trim().is_empty()
    {
        let normalized = crate::labs_self_heal::normalize_storage_backend_name(Some(&env_b))?;
        return Ok(ethrexdb_backend_static_name(normalized));
    }
    if !is_memory_datadir(datadir) && datadir.exists() {
        if datadir
            .join(crate::labs_self_heal::TRANSITION_MARKER_FILENAME)
            .try_exists()?
        {
            let (source, target) = crate::labs_self_heal::read_transition_marker_backends(datadir)?;
            return Ok(ethrexdb_backend_static_name(target)
                .or_else(|| source.and_then(ethrexdb_backend_static_name)));
        }
        let (existing, _, _) = crate::labs_self_heal::detect_existing_datadir_state(datadir)?;
        return Ok(existing.as_deref().and_then(ethrexdb_backend_static_name));
    }
    Ok(None)
}

enum RemoveDbOutcome {
    Removed(Option<crate::labs_self_heal::DatadirLock>),
    Canceled,
}

pub(crate) fn validate_l2_datadir_layout(datadir: &Path, role: &str) -> eyre::Result<()> {
    if !is_memory_datadir(datadir) && datadir.try_exists()? {
        let layout = ethrex_storage::inspect_datadir_layout(datadir)?;
        if layout.has_rocksdb_files
            || datadir
                .join(crate::labs_self_heal::TRANSITION_MARKER_FILENAME)
                .try_exists()?
        {
            return Err(eyre::eyre!(
                "legacy or interrupted {role} datadir {}",
                datadir.display()
            ));
        }
    }
    Ok(())
}

fn validate_l2_selection_and_datadir(
    cli_backend: Option<StorageBackendArg>,
    datadir: Option<&Path>,
    role: &str,
) -> eyre::Result<()> {
    let effective_backend = match cli_backend {
        Some(arg) => arg.as_str(),
        None => {
            let env_backend =
                crate::labs_self_heal::read_env_utf8_strict("ETHREX_STORAGE_BACKEND")?;
            crate::labs_self_heal::normalize_storage_backend_name(env_backend.as_deref())?
        }
    };
    crate::labs_self_heal::normalize_storage_backend_name(Some(effective_backend))?;
    if let Some(dir) = datadir {
        validate_l2_datadir_layout(dir, role)?;
    }
    Ok(())
}

/// Resolves an export output path by inspecting the RAW final segment BEFORE `Path::components()`
/// (rejecting empty paths, trailing separators, `.`, `..`, and `/.` / `/..` suffixes that
/// `Path::components()` would otherwise normalize away!) and canonicalizing the parent directory
/// via the OS BEFORE joining the leaf — never lexically collapsing `..` across symlinks so
/// symlinked parent traversals like `/tmp/link_to_dir/../code.slab` resolve to the exact OS
/// rename target.
fn resolve_export_output_target(output_path: &Path) -> eyre::Result<std::path::PathBuf> {
    let raw = output_path.as_os_str();
    if raw.is_empty() {
        return Err(eyre::eyre!("export output path cannot be empty"));
    }
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt as _;
        let bytes = raw.as_bytes();
        if bytes.ends_with(b"/") {
            return Err(eyre::eyre!(
                "refusing export output path {} with trailing directory separator",
                output_path.display()
            ));
        }
        let raw_leaf = match bytes.iter().rposition(|&b| b == b'/') {
            Some(pos) => &bytes[pos + 1..],
            None => bytes,
        };
        if raw_leaf.is_empty() || raw_leaf == b"." || raw_leaf == b".." {
            return Err(eyre::eyre!(
                "export output path {} must end with a regular filename (not '.', '..', or trailing separator)",
                output_path.display()
            ));
        }
    }
    #[cfg(not(unix))]
    {
        let raw_str = raw.to_string_lossy();
        if raw_str.ends_with('/') || raw_str.ends_with('\\') {
            return Err(eyre::eyre!(
                "refusing export output path {} with trailing directory separator",
                output_path.display()
            ));
        }
        let raw_leaf = raw_str.rsplit(['/', '\\']).next().unwrap_or("");
        if raw_leaf.is_empty() || raw_leaf == "." || raw_leaf == ".." {
            return Err(eyre::eyre!(
                "export output path {} must end with a regular filename (not '.', '..', or trailing separator)",
                output_path.display()
            ));
        }
    }
    let Some(std::path::Component::Normal(leaf)) = output_path.components().next_back() else {
        return Err(eyre::eyre!(
            "export output path {} must end with a regular filename (not '.', '..', or root)",
            output_path.display()
        ));
    };
    let parent = output_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let canon_parent = std::fs::canonicalize(parent).map_err(|e| {
        eyre::eyre!(
            "failed to resolve parent directory of export output path {}: {e}",
            output_path.display()
        )
    })?;
    if !std::fs::metadata(&canon_parent)
        .map_err(|e| {
            eyre::eyre!(
                "failed to stat resolved parent directory {}: {e}",
                canon_parent.display()
            )
        })?
        .is_dir()
    {
        return Err(eyre::eyre!(
            "parent {} of export output path {} is not a directory",
            canon_parent.display(),
            output_path.display()
        ));
    }
    Ok(canon_parent.join(leaf))
}

/// Resolves a configured/persisted external CodeSlab path for collision checking without ever
/// lexically collapsing `..` across an uncanonicalized symlink prefix.
fn resolve_slab_path_for_collision_check(path: &Path) -> std::path::PathBuf {
    if let Ok(canon) = std::fs::canonicalize(path) {
        return canon;
    }
    if let Some(std::path::Component::Normal(leaf)) = path.components().next_back() {
        let parent = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        if let Ok(canon_parent) = std::fs::canonicalize(parent) {
            return canon_parent.join(leaf);
        }
    }
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(path))
            .unwrap_or_else(|_| path.to_path_buf())
    };
    let mut resolved = std::path::PathBuf::new();
    for comp in abs.components() {
        match comp {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                if let Ok(canon) = std::fs::canonicalize(&resolved) {
                    resolved = canon;
                }
                resolved.pop();
            }
            other => {
                resolved.push(other.as_os_str());
                if let Ok(canon) = std::fs::canonicalize(&resolved) {
                    resolved = canon;
                }
            }
        }
    }
    resolved
}

/// Validates an offline export output file path (`ethrex export`, `--export-bal`) against
/// symlinks, directories, reserved datadir storage/identity/chain_history files, configured and
/// persisted external CodeSlab paths, and any caller-preserved `extra_excluded_paths` (such as
/// pre-`--removedb` persisted external slabs), returning the verified canonical-parent target
/// path (`canon_parent.join(leaf)`) to use for temp creation and atomic rename.
fn validate_export_output_path(
    output_path: &Path,
    datadir: &Path,
    ethrexdb_cfg: &ethrex_storage::EthrexDbConfig,
    extra_excluded_paths: &[PathBuf],
) -> eyre::Result<std::path::PathBuf> {
    let resolved_target = resolve_export_output_target(output_path)?;
    let target_existing_meta = match std::fs::symlink_metadata(&resolved_target) {
        Ok(meta) if !meta.file_type().is_file() => {
            return Err(eyre::eyre!(
                "refusing to overwrite non-regular file (symlink, directory, FIFO, socket, or device) at export output path {} (resolved {})",
                output_path.display(),
                resolved_target.display()
            ));
        }
        Ok(meta) => Some(meta),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => {
            return Err(eyre::eyre!(
                "failed to stat export output path {} (resolved {}): {e}",
                output_path.display(),
                resolved_target.display()
            ));
        }
    };
    let target_parent_meta = resolved_target
        .parent()
        .map(std::fs::metadata)
        .transpose()
        .map_err(|e| {
            eyre::eyre!(
                "failed to stat parent of export output path {}: {e}",
                resolved_target.display()
            )
        })?;
    let target_leaf_str = resolved_target.file_name().and_then(|n| n.to_str());
    #[cfg(unix)]
    let unix_id = |m: &std::fs::Metadata| -> (u64, u64) {
        use std::os::unix::fs::MetadataExt as _;
        (m.dev(), m.ino())
    };
    if !is_memory_datadir(datadir) {
        crate::initializers::reject_datadir_artifact_collision(
            "export output path",
            output_path,
            datadir,
            false,
        )?;
        crate::initializers::reject_datadir_artifact_collision(
            "export output path",
            &resolved_target,
            datadir,
            false,
        )?;
        // Also catch bind-mounted or case-folded aliases of `datadir` AND every reserved/wipeable
        // nested subdirectory inside `datadir` (e.g. `chain_history/`, transition trash, init
        // staging, snap scratch, L2 dirs) by walking every ancestor directory `(dev, ino)` of
        // `resolved_target`!
        #[cfg(unix)]
        if let Ok(dd_meta) = std::fs::metadata(datadir) {
            let dd_id = unix_id(&dd_meta);
            let mut reserved_subdir_ids: Vec<((u64, u64), String)> = Vec::new();
            if let Ok(entries) = std::fs::read_dir(datadir) {
                for entry in entries.flatten() {
                    if let Some(name) = entry.file_name().to_str()
                        && (crate::labs_self_heal::is_wipeable_or_l2_datadir_subdir(name)
                            || crate::labs_self_heal::is_reserved_datadir_artifact_name(name))
                        && let Ok(em) = std::fs::metadata(entry.path())
                        && em.is_dir()
                    {
                        reserved_subdir_ids.push((unix_id(&em), name.to_string()));
                    }
                }
            }
            let is_reserved_name_ci = |name: &str| {
                crate::labs_self_heal::is_reserved_datadir_artifact_name(name)
                    || crate::labs_self_heal::is_reserved_datadir_artifact_name(
                        &name.to_ascii_lowercase(),
                    )
                    || crate::labs_self_heal::is_reserved_datadir_artifact_name(
                        &name.to_ascii_uppercase(),
                    )
            };
            let is_reserved_subdir_ci = |name: &str| {
                crate::labs_self_heal::is_wipeable_or_l2_datadir_subdir(name)
                    || crate::labs_self_heal::is_wipeable_or_l2_datadir_subdir(
                        &name.to_ascii_lowercase(),
                    )
                    || is_reserved_name_ci(name)
            };
            let mut child_below: Option<&std::ffi::OsStr> = resolved_target.file_name();
            let mut depth_above_leaf = 0usize;
            let mut cur_dir = resolved_target.parent();
            while let Some(dir_path) = cur_dir {
                if let Ok(dm) = std::fs::metadata(dir_path) {
                    let did = unix_id(&dm);
                    if let Some((_, sub_name)) =
                        reserved_subdir_ids.iter().find(|(id, _)| *id == did)
                    {
                        return Err(eyre::eyre!(
                            "export output path {} (resolved {}) targets reserved nested datadir directory '{sub_name}' inside {}",
                            output_path.display(),
                            resolved_target.display(),
                            datadir.display()
                        ));
                    }
                    if did == dd_id
                        && let Some(first) = child_below.and_then(|n| n.to_str())
                    {
                        let forbidden = if depth_above_leaf == 0 {
                            is_reserved_name_ci(first)
                        } else {
                            is_reserved_subdir_ci(first)
                        };
                        if forbidden {
                            return Err(eyre::eyre!(
                                "export output path {} (resolved {}) targets reserved artifact/directory '{first}' inside aliased/bind-mounted datadir {}",
                                output_path.display(),
                                resolved_target.display(),
                                datadir.display()
                            ));
                        }
                    }
                }
                child_below = dir_path.file_name();
                depth_above_leaf += 1;
                cur_dir = dir_path.parent();
            }
        }
    }
    // Always protect configured external CodeSlab/index paths (even under `--datadir memory`,
    // because BAL/block export still publishes via filesystem rename); only persisted datadir
    // history lookups are skipped for in-memory datadirs.
    let current_slabs = if is_memory_datadir(datadir) {
        ethrex_storage::configured_external_code_slab_paths_without_datadir(ethrexdb_cfg)?
    } else {
        ethrex_storage::external_code_slab_paths_for_export_guard(datadir, ethrexdb_cfg)?
    };
    for slab_path in current_slabs.iter().chain(extra_excluded_paths.iter()) {
        let slab_norm = resolve_slab_path_for_collision_check(slab_path);
        let mut collides = resolved_target == slab_norm;
        // Catch bind-mounted directories, hard links, and case-insensitive filename aliases via
        // OS file/parent-directory `(dev, ino)` identity checks in addition to normalized paths.
        #[cfg(unix)]
        if !collides {
            if let (Some(tm), Ok(sm)) =
                (&target_existing_meta, std::fs::symlink_metadata(&slab_norm))
                && unix_id(tm) == unix_id(&sm)
            {
                collides = true;
            }
            if !collides
                && let (Some(tp_meta), Some(sp_parent)) = (&target_parent_meta, slab_norm.parent())
                && let Ok(sp_meta) = std::fs::metadata(sp_parent)
                && unix_id(tp_meta) == unix_id(&sp_meta)
            {
                let slab_leaf = slab_norm.file_name();
                if slab_leaf == resolved_target.file_name()
                    || matches!(
                        (target_leaf_str, slab_leaf.and_then(|n| n.to_str())),
                        (Some(a), Some(b)) if a.eq_ignore_ascii_case(b)
                    )
                {
                    collides = true;
                }
            }
        }
        #[cfg(not(unix))]
        if !collides
            && resolved_target.parent() == slab_norm.parent()
            && matches!(
                (
                    target_leaf_str,
                    slab_norm.file_name().and_then(|n| n.to_str())
                ),
                (Some(a), Some(b)) if a.eq_ignore_ascii_case(b)
            )
        {
            let _ = (&target_existing_meta, &target_parent_meta);
            collides = true;
        }
        if collides {
            return Err(eyre::eyre!(
                "export output path {} (resolved {}) collides with EthrexDB CodeSlab/index path {}",
                output_path.display(),
                resolved_target.display(),
                slab_norm.display()
            ));
        }
    }
    Ok(resolved_target)
}

fn create_atomic_output_temp(target: &Path) -> std::io::Result<(std::path::PathBuf, File)> {
    let parent = target
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let leaf = target
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("export");
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let tmp = parent.join(format!(".{leaf}.tmp.{}.{nanos}", std::process::id()));
    let file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&tmp)?;
    Ok((tmp, file))
}

fn remove_db_locked(
    datadir: &Path,
    force: bool,
    jwt_secret_path: Option<&str>,
    enforce_l2_guard: bool,
    l2_cli_backend: Option<StorageBackendArg>,
) -> eyre::Result<RemoveDbOutcome> {
    remove_db_locked_with_pre_wipe_hook(
        datadir,
        force,
        jwt_secret_path,
        enforce_l2_guard,
        l2_cli_backend,
        |_| Ok(()),
    )
}

fn remove_db_locked_with_pre_wipe_hook<F>(
    datadir: &Path,
    force: bool,
    jwt_secret_path: Option<&str>,
    enforce_l2_guard: bool,
    l2_cli_backend: Option<StorageBackendArg>,
    mut pre_wipe_hook: F,
) -> eyre::Result<RemoveDbOutcome>
where
    F: FnMut(&Path) -> eyre::Result<()>,
{
    if is_memory_datadir(datadir) {
        return Ok(RemoveDbOutcome::Removed(None));
    }
    match std::fs::symlink_metadata(datadir) {
        Ok(meta) if meta.file_type().is_symlink() || !meta.file_type().is_dir() => {
            return Err(eyre::eyre!(
                "refusing removedb on symlink or non-directory datadir {}",
                datadir.display()
            ));
        }
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => {
            return Err(eyre::eyre!(
                "failed to stat datadir {} before removedb: {e}",
                datadir.display()
            ));
        }
    }
    if let Some(jwt_path) = jwt_secret_path {
        crate::initializers::reject_datadir_artifact_collision(
            "--authrpc.jwtsecret",
            Path::new(jwt_path),
            datadir,
            true,
        )?;
    }
    let lock = crate::labs_self_heal::DatadirLock::try_acquire(datadir)
        .map_err(|e| eyre::eyre!("Failed to acquire datadir lock before removing DB: {e}"))?;
    if enforce_l2_guard {
        validate_l2_selection_and_datadir(l2_cli_backend, Some(datadir), "L2 removedb")?;
    }
    let guards = crate::labs_self_heal::preflight_explicit_removedb(&lock).map_err(|e| {
        eyre::eyre!(
            "Failed preflight checks before removing database state at {}: {e}",
            datadir.display()
        )
    })?;
    if !force {
        print!("Are you sure you want to remove the database? (y/n): ");
        io::stdout().flush()?;
        let mut input = String::new();
        io::stdin().read_line(&mut input)?;
        if !input.trim().eq_ignore_ascii_case("y") {
            println!("Operation canceled.");
            return Ok(RemoveDbOutcome::Canceled);
        }
    }
    // Run the authoritative pre-wipe discovery & validation hook strictly AFTER interactive
    // confirmation and immediately before deletion (while BOTH `DatadirLock` and the native
    // history `LOCK` + managed slab guards are held).
    pre_wipe_hook(datadir)?;
    crate::labs_self_heal::wipe_db_state_for_explicit_removedb_with_guards(&lock, guards).map_err(
        |e| {
            eyre::eyre!(
                "Failed to remove database state at {}: {e}",
                datadir.display()
            )
        },
    )?;
    info!("Database removed successfully.");
    Ok(RemoveDbOutcome::Removed(Some(lock)))
}

/// Acquires exclusive datadir ownership only if `datadir` already exists (never creating an
/// empty network directory that could suppress subsequent automatic migration), preserving
/// interactive confirmation when `force == false`.
fn remove_db_locked_if_exists(
    datadir: &Path,
    force: bool,
    jwt_secret_path: Option<&str>,
) -> eyre::Result<RemoveDbOutcome> {
    if is_memory_datadir(datadir) {
        return Ok(RemoveDbOutcome::Removed(None));
    }
    match std::fs::symlink_metadata(datadir) {
        Ok(meta) if meta.file_type().is_symlink() || !meta.file_type().is_dir() => {
            return Err(eyre::eyre!(
                "refusing removedb on symlink or non-directory datadir {}",
                datadir.display()
            ));
        }
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            warn!("Data directory does not exist: {datadir:?}");
            return Ok(RemoveDbOutcome::Removed(None));
        }
        Err(e) => {
            return Err(eyre::eyre!(
                "failed to stat datadir {} before removedb: {e}",
                datadir.display()
            ));
        }
    }
    remove_db_locked(datadir, force, jwt_secret_path, false, None)
}

/// Removes database state inside `datadir` strictly under an exclusive [`DatadirLock`] with
/// L2 EthrexDB/pure-Rust datadir layout protection enforced under the lock.
#[cfg(feature = "l2")]
pub fn remove_db_l2_guarded(
    datadir: &Path,
    force: bool,
    root_backend: Option<StorageBackendArg>,
) -> eyre::Result<()> {
    if is_memory_datadir(datadir) {
        return Ok(());
    }
    match std::fs::symlink_metadata(datadir) {
        Ok(meta) if meta.file_type().is_symlink() || !meta.file_type().is_dir() => {
            return Err(eyre::eyre!(
                "refusing L2 removedb on symlink or non-directory datadir {}",
                datadir.display()
            ));
        }
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            warn!("Data directory does not exist: {datadir:?}");
            return Ok(());
        }
        Err(e) => {
            return Err(eyre::eyre!(
                "failed to stat datadir {} before L2 removedb: {e}",
                datadir.display()
            ));
        }
    }
    let _ = remove_db_locked(datadir, force, None, true, root_backend)?;
    Ok(())
}

/// Removes database state inside `datadir` strictly under an exclusive [`DatadirLock`],
/// preserving interactive confirmation when `force == false`.
pub fn remove_db(datadir: &Path, force: bool) -> eyre::Result<()> {
    let _ = remove_db_locked_if_exists(datadir, force, None)?;
    Ok(())
}

/// Runs the offline integrity checker on the database at `datadir`, prints the
/// report and fails when it found a problem.
///
/// The database is opened read-only, so nothing is written to it: no WAL flush, no
/// column family created or dropped, no migration. A database of another schema
/// version is refused, since this binary may not read it correctly.
pub async fn check_db(
    datadir: &Path,
    opts: ethrex_storage::integrity::IntegrityOptions,
) -> eyre::Result<()> {
    if is_memory_datadir(datadir) || !has_valid_db(datadir) {
        return Err(eyre::eyre!("no ethrex database found at {datadir:?}"));
    }
    #[cfg(not(feature = "ethrexdb"))]
    {
        let _ = opts;
        Err(eyre::eyre!(
            "check-db needs a binary built with the `ethrexdb` feature"
        ))
    }
    #[cfg(feature = "ethrexdb")]
    {
        info!("Checking database at {datadir:?} (read-only)");
        let path = datadir.to_path_buf();
        let report = tokio::task::spawn_blocking(move || {
            ethrex_storage::integrity::check_history_read_only(&path, &opts)
        })
        .await??;
        println!("{report}");
        if report.is_consistent() {
            Ok(())
        } else {
            Err(eyre::eyre!(
                "database integrity check failed: {} problem(s)",
                report.total_problems
            ))
        }
    }
}

async fn repack_db(datadir: &Path, output: PathBuf, leaf_fill: f64) -> eyre::Result<()> {
    if is_memory_datadir(datadir) || !has_valid_db(datadir) {
        return Err(eyre::eyre!("no ethrex database found at {datadir:?}"));
    }
    #[cfg(not(feature = "ethrexdb"))]
    {
        let _ = (output, leaf_fill);
        Err(eyre::eyre!(
            "repack-db needs a binary built with the `ethrexdb` feature"
        ))
    }
    #[cfg(feature = "ethrexdb")]
    {
        let source = datadir.to_path_buf();
        let fill = ethrex_storage::repack::PageFill {
            leaf: leaf_fill,
            ..Default::default()
        };
        let report = tokio::task::spawn_blocking(move || {
            ethrex_storage::repack::repack_datadir(&source, &output, fill)
        })
        .await??;
        println!("{report:?}");
        Ok(())
    }
}

/// Imports blocks from an RLP chain file, or from every file in a directory: files
/// named by a number (`1.rlp`, `2.rlp`, ..., `10.rlp`) in numeric order, then any
/// others by name.
///
/// A directory import keeps going when one file fails, so the blocks in the other
/// files are still applied: hive's consume-rlp simulator writes one block per file,
/// and its fixtures include blocks the client must reject. It still returns an error
/// once every file has been tried, as geth's `import` does with several files. A
/// file import stops at the first failure.
pub async fn import_blocks(
    path: &str,
    datadir: &Path,
    genesis: Genesis,
    blockchain_opts: BlockchainOptions,
) -> Result<(), ChainError> {
    import_blocks_with_backend(path, datadir, genesis, blockchain_opts, None).await
}

fn resolve_import_files(path: &str) -> Result<(bool, Vec<PathBuf>), ChainError> {
    let path_metadata = metadata(path)
        .map_err(|e| ChainError::Custom(format!("failed to read path {path}: {e}")))?;
    if path_metadata.is_dir() {
        Ok((true, chain_files_in_dir(Path::new(path))?))
    } else {
        Ok((false, vec![PathBuf::from(path)]))
    }
}

pub async fn import_blocks_with_backend(
    path: &str,
    datadir: &Path,
    genesis: Genesis,
    blockchain_opts: BlockchainOptions,
    backend_override: Option<&str>,
) -> Result<(), ChainError> {
    let import_files = resolve_import_files(path)?;
    import_blocks_with_backend_and_lock(
        path,
        import_files,
        datadir,
        genesis,
        blockchain_opts,
        backend_override,
        None,
        ethrex_storage::StoreConfig::default(),
        &crate::config::SelfHealConfig::default(),
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn import_blocks_with_backend_and_lock(
    path: &str,
    import_files: (bool, Vec<PathBuf>),
    datadir: &Path,
    genesis: Genesis,
    blockchain_opts: BlockchainOptions,
    backend_override: Option<&str>,
    held_lock: Option<crate::labs_self_heal::DatadirLock>,
    store_config: ethrex_storage::StoreConfig,
    self_heal_config: &crate::config::SelfHealConfig,
) -> Result<(), ChainError> {
    let start_time = Instant::now();
    let (is_dir, files) = import_files;
    let is_l1 = matches!(blockchain_opts.r#type, BlockchainType::L1);
    let env_backend = crate::labs_self_heal::read_env_utf8_strict("ETHREX_STORAGE_BACKEND")?;
    let explicit_raw = backend_override
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            env_backend
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
        });
    if !is_l1 {
        if let Some(raw) = explicit_raw {
            crate::labs_self_heal::normalize_storage_backend_name(Some(raw))?;
        }
        if !is_memory_datadir(datadir) && datadir.exists() {
            validate_l2_datadir_layout(datadir, "L2 import")
                .map_err(|e| ethrex_storage::error::StoreError::Custom(e.to_string()))?;
        }
    }
    if is_dir {
        info!(path = %path, "Importing blocks from directory");
    }
    init_datadir(datadir);
    let _datadir_lock = if held_lock.is_some() {
        held_lock
    } else if !is_memory_datadir(datadir) {
        Some(crate::labs_self_heal::DatadirLock::try_acquire(datadir)?)
    } else {
        None
    };
    if !is_l1 && !is_memory_datadir(datadir) {
        crate::initializers::refuse_database_under_verification(datadir)?;
    }
    let (existing_backend, existing_epoch) = if !is_memory_datadir(datadir)
        && !datadir
            .join(crate::labs_self_heal::TRANSITION_MARKER_FILENAME)
            .try_exists()
            .unwrap_or(false)
    {
        let (backend, epoch, _) = crate::labs_self_heal::detect_existing_datadir_state(datadir)?;
        (backend, epoch)
    } else {
        (None, None)
    };
    let effective_backend = if explicit_raw.is_some() {
        crate::labs_self_heal::normalize_storage_backend_name(explicit_raw)?
    } else if matches!(blockchain_opts.r#type, BlockchainType::L1)
        && let Some(detected) = existing_backend
            .as_deref()
            .and_then(ethrexdb_backend_static_name)
    {
        detected
    } else {
        "ethrexdb-pure"
    };
    let is_l1 = matches!(blockchain_opts.r#type, BlockchainType::L1);
    let requested_epoch = if let Some(ref lock) = _datadir_lock {
        let requested_epoch =
            crate::labs_self_heal::requested_data_epoch_from_env_or_config(self_heal_config)?
                .or_else(|| {
                    (existing_backend.as_deref() == Some(effective_backend))
                        .then_some(existing_epoch)
                        .flatten()
                });
        crate::labs_self_heal::prepare_datadir_non_destructive(
            lock,
            effective_backend,
            requested_epoch.as_deref(),
            !is_l1,
        )?;
        requested_epoch
    } else {
        None
    };
    let expected_chain_id = genesis.config.chain_id;
    let expected_genesis_hash = genesis.get_block().hash();
    let store =
        init_store_with_config_and_backend(datadir, genesis, store_config, Some(effective_backend))
            .await?;
    if let Some(ref lock) = _datadir_lock {
        let actual_genesis_hash = store
            .get_canonical_block_hash(0)
            .await?
            .unwrap_or(expected_genesis_hash);
        let import_identity = crate::labs_self_heal::ExpectedDbIdentity {
            chain_id: expected_chain_id,
            genesis_hash: actual_genesis_hash,
            sync_mode: if is_l1 { "full" } else { "l2" },
        };
        crate::labs_self_heal::stamp_validated_storage_meta(
            lock,
            effective_backend,
            requested_epoch.as_deref(),
            &import_identity,
        )?;
    }
    let blockchain = init_blockchain(store.clone(), blockchain_opts);
    blockchain.warm_up_for_execution();
    // Re-execute any blocks above the last committed state root so the in-memory diff
    // layers are populated before this import appends. They are dropped whenever an
    // earlier import or node run exits, and the next block's parent state would
    // otherwise be unreachable.
    crate::initializers::regenerate_head_state(&store, &blockchain)
        .await
        .map_err(|e| ChainError::Custom(format!("regenerate_head_state failed: {e}")))?;
    blockchain.warm_up_head_storage();

    let mut total_blocks_imported = 0;
    let mut failed_files = 0;
    for file in &files {
        info!(path = %file.display(), "Importing blocks from file");
        let head_before = store.get_latest_block_number()?;
        let result = match utils::read_chain_file(file) {
            Ok(blocks) => import_chain(&store, &blockchain, blocks).await,
            Err(e) => Err(ChainError::Custom(format!(
                "failed to read chain file {}: {e:#}",
                file.display()
            ))),
        };
        match result {
            Ok(imported) => total_blocks_imported += imported,
            Err(err) if is_dir && !is_store_failure(&err) => {
                // Only a file that is too long to be taken back leaves some of its blocks canonical.
                let kept = store.get_latest_block_number()?.saturating_sub(head_before);
                if kept > 0 {
                    warn!(path = %file.display(), %err, kept, "Skipping the rest of a file that failed to import. The blocks before stay canonical");
                    total_blocks_imported += usize::try_from(kept).unwrap_or(usize::MAX);
                } else {
                    warn!(path = %file.display(), %err, "Skipping file that failed to import");
                }
                failed_files += 1;
            }
            Err(err) => {
                if is_dir {
                    warn!(path = %file.display(), %err, "Stopping the import at a file that failed with a database error");
                }
                return Err(err);
            }
        }
    }

    // Enforce an authoritative final durability barrier (draining persist queue, flushing
    // buffered block data, syncing chain history WAL, and checkpointing EthrexDB v6 head) BEFORE
    // returning completion so power loss after exit never loses acknowledged imported blocks.
    store.shutdown().await?;

    let total_duration = start_time.elapsed();
    if failed_files > 0 {
        warn!(
            blocks = total_blocks_imported,
            failed_files,
            seconds = total_duration.as_secs_f64(),
            "Import completed with files that failed"
        );
        return Err(ChainError::Custom(format!(
            "{failed_files} of {} files failed to import",
            files.len()
        )));
    }
    info!(
        blocks = total_blocks_imported,
        seconds = total_duration.as_secs_f64(),
        "Import completed"
    );
    Ok(())
}

/// Lists the files in a directory of chain files in import order. See
/// [`chain_file_sort_key`]. Hidden files, such as the `.DS_Store` macOS adds to a
/// directory, and subdirectories are left out: they are not chain files, and each would
/// count as a file that failed to import.
fn chain_files_in_dir(dir: &Path) -> Result<Vec<PathBuf>, ChainError> {
    let read_err = |e: io::Error| {
        ChainError::Custom(format!("failed to read directory {}: {e}", dir.display()))
    };
    let entries = read_dir(dir)
        .map_err(read_err)?
        .map(|entry| entry.map(|entry| entry.path()))
        .collect::<Result<Vec<_>, _>>()
        .map_err(read_err)?;
    let mut chain_files = Vec::with_capacity(entries.len());
    for path in entries {
        let hidden = path
            .file_name()
            .is_some_and(|name| name.to_string_lossy().starts_with('.'));
        if hidden {
            continue;
        }
        // An entry that cannot be inspected is an error, not an entry to leave out:
        // it may be a chain file, and the import would report success without it.
        if metadata(&path).map_err(read_err)?.is_file() {
            chain_files.push(path);
        }
    }
    chain_files.sort_by_cached_key(|path| chain_file_sort_key(path));
    Ok(chain_files)
}

/// Orders files whose name is a number (`2.rlp` before `10.rlp`, and zero-padded
/// names such as `0001.rlp`) by that number, then any other files by name.
fn chain_file_sort_key(path: &Path) -> (bool, Option<u64>, PathBuf) {
    let number = path
        .file_stem()
        .and_then(|stem| stem.to_str())
        .and_then(|stem| stem.parse::<u64>().ok());
    // `None` sorts before `Some`, so lead with a flag that puts numbered files first.
    (number.is_none(), number, path.to_path_buf())
}

/// Whether an import error comes from the database rather than from the blocks being
/// imported. Such a failure would recur for every remaining file, so a directory
/// import stops instead of skipping the file. The store errors raised while a block
/// executes, the missing state of its parent among them, arrive as EVM errors that
/// [`ethrex_vm::EvmError::is_local_failure`] classifies as the node's own.
///
/// A missing parent state stops the import on purpose, although it can also be the
/// state of one old block that is no longer held: the error does not tell the two
/// apart, and skipping it would report a database that lost state as a list of
/// failed files.
///
/// A block whose parent is not in the store is not such a failure: it is what the
/// blocks built on a rejected block get, and the files after them can still import.
fn is_store_failure(err: &ChainError) -> bool {
    matches!(
        err,
        ChainError::StoreError(_) | ChainError::TrieError(_) | ChainError::ParentStateNotFound
    ) || matches!(err, ChainError::EvmError(error) if error.is_local_failure())
}

/// Walks the actual `parent_hash` ancestry of `head_hash` down to the first already-canonical
/// ancestor, returning `(head_number, ancestors_below_head)` in ascending height order.
///
/// Always derives canonical mappings from `head_hash`'s true ancestry rather than raw input order
/// so mixed-branch RLP files (e.g. `[A1, B1, A2]`) can never publish a disconnected canonical chain.
async fn collect_ancestry_canonical_entries(
    store: &Store,
    head_hash: ethrex_common::types::BlockHash,
) -> Result<(u64, Vec<(u64, ethrex_common::types::BlockHash)>), ChainError> {
    let head_header = store
        .get_block_header_by_hash(head_hash)?
        .ok_or(ChainError::ParentNotFound)?;
    let head_number = head_header.number;
    let mut entries = Vec::new();
    let mut cursor_parent = (head_number > 0).then_some(head_header.parent_hash);
    while let Some(hash) = cursor_parent {
        let Some(header) = store.get_block_header_by_hash(hash)? else {
            return Err(ChainError::ParentNotFound);
        };
        if store.get_canonical_block_hash(header.number).await? == Some(hash) {
            break;
        }
        entries.push((header.number, hash));
        cursor_parent = (header.number > 0).then_some(header.parent_hash);
    }
    entries.reverse();
    Ok((head_number, entries))
}

/// Adds one chain of blocks and makes its last block the canonical head. Returns the
/// number of blocks in the chain, including any that were already stored.
///
/// If a block fails, the error is returned and the head stays where it was, or, in a file too
/// long to be taken back, at the last block that was imported (see [`extend_head_in_chunks`]). The
/// blocks ahead of the failed one stay in the store, and become canonical once a later chain
/// builds on them: a chain makes canonical every stored block below it, down to the
/// first one that already is.
async fn import_chain(
    store: &Store,
    blockchain: &Blockchain,
    blocks: Vec<Block>,
) -> Result<usize, ChainError> {
    let size = blocks.len();
    if store.is_inline_merkle_v2() && !blocks.is_empty() {
        let partial = partial_import(std::env::var_os("ETHREX_IMPORT_ALLOW_PARTIAL"));
        return import_chain_v2_bounded(store, blockchain, blocks, &partial).await;
    }
    let last_hash = blocks.last().map(Block::hash);
    add_chain_blocks(store, blockchain, blocks).await?;

    let Some(head_hash) = last_hash else {
        return Ok(size);
    };
    let (head_number, numbers_and_hashes) =
        collect_ancestry_canonical_entries(store, head_hash).await?;

    // Make head canonical and label all special blocks correctly.
    store
        .forkchoice_update(
            numbers_and_hashes,
            head_number,
            head_hash,
            Some(head_number),
            Some(head_number),
        )
        .await?;

    Ok(size)
}

/// Reads `ETHREX_IMPORT_ALLOW_PARTIAL`: `1` is `Some(true)`, `0` is `Some(false)`, unset or empty is `None`.
/// Spaces around the value do not matter.
fn partial_import(value: Option<std::ffi::OsString>) -> Result<Option<bool>, String> {
    let value = value.unwrap_or_default();
    match value.to_str().map(str::trim) {
        Some("") => Ok(None),
        Some("0") => Ok(Some(false)),
        Some("1") => Ok(Some(true)),
        _ => Err(format!(
            "ETHREX_IMPORT_ALLOW_PARTIAL is {value:?}, give 0 or 1"
        )),
    }
}

/// Format v2 inline-Merkle chain import that respects EthrexDB's unsealed rollback window.
///
/// - Skips any already-canonical contiguous prefix (verified by canonical hash + stored header +
///   stored body) so re-importing an already-imported or interrupted file is idempotent and never
///   attempts to reconcile below EthrexDB's durable floor.
/// - For files whose remaining non-canonical tail fits within the atomic rollback window
///   (`<= window - 1` blocks), executes the entire file before publishing FCU once (preserving
///   strict file-level head immutability on failure) and derives canonical mappings strictly from
///   the final head's actual ancestry. If the overlay memory has no room for all these blocks, even
///   after canonical ones were sealed for them, the file is treated like a longer one that extends the
///   canonical head of an L1, or it fails.
/// - Longer files cannot be taken back as a whole. One that only extends the canonical head of an L1 is
///   imported by [`extend_head_in_chunks`]. Any other is refused, unless `ETHREX_IMPORT_ALLOW_PARTIAL=1`
///   allows to replace canonical blocks for good before the whole file is known to be valid (this
///   requires strictly contiguous linear ancestry and commits canonical/safe/finalized + durable
///   checkpoints at each chunk boundary). `ETHREX_IMPORT_ALLOW_PARTIAL=0` refuses every longer file.
async fn import_chain_v2_bounded(
    store: &Store,
    blockchain: &Blockchain,
    blocks: Vec<Block>,
    partial: &Result<Option<bool>, String>,
) -> Result<usize, ChainError> {
    let size = blocks.len();
    let is_l1 = matches!(blockchain.options.r#type, BlockchainType::L1);
    let max_unsealed = store
        .inline_merkle_v2_rollback_window()
        .saturating_sub(1)
        .max(1);

    // Skip any already-canonical contiguous prefix (bounded by `current_latest` and verifying
    // contiguous parent linkage across the prefix and across the skipped-prefix -> remaining
    // boundary) so re-importing a chain file is idempotent and never skips rolled-back stale rows.
    let current_latest = store.get_latest_block_number()?;
    let mut prefix_len = 0usize;
    let mut prev_prefix_hdr: Option<(
        u64,
        ethrex_common::types::BlockHash,
        ethrex_common::types::BlockHash,
    )> = None;
    for block in &blocks {
        let hash = block.hash();
        let contiguous_with_prev = prev_prefix_hdr.is_none_or(|(prev_num, prev_hash, _)| {
            block.header.number == prev_num.saturating_add(1)
                && block.header.parent_hash == prev_hash
        });
        let is_canonical_executed = contiguous_with_prev
            && block.header.number <= current_latest
            && store.get_canonical_block_hash(block.header.number).await? == Some(hash)
            && store.get_block_header_by_hash(hash)?.is_some()
            && store.get_block_body_by_hash(hash).await?.is_some();
        if is_canonical_executed {
            prev_prefix_hdr = Some((block.header.number, hash, block.header.parent_hash));
            prefix_len += 1;
        } else {
            break;
        }
    }
    let mut remaining: Vec<Block> = blocks.into_iter().skip(prefix_len).collect();
    if remaining.is_empty() {
        return Ok(size);
    }

    // Enforce contiguous parent linkage across the skipped already-canonical prefix boundary
    // UNCONDITIONALLY (both short and multi-chunk files) so gapped (`[A1, A3]`), duplicate
    // (`[A1, A1]`), or descending (`[A2, A1]`) inputs can never skip intermediate blocks or
    // rewind an ahead canonical head. Only a strict extension OR an intentional non-canonical
    // competing sibling of the last prefix block is permitted across the boundary.
    if let Some((prev_num, prev_hash, prev_parent)) = prev_prefix_hdr {
        let first = &remaining[0];
        let first_hash = first.hash();
        let extends_prefix = first.header.number == prev_num.saturating_add(1)
            && first.header.parent_hash == prev_hash;
        let is_competing_sibling = first.header.number == prev_num
            && first_hash != prev_hash
            && first.header.parent_hash == prev_parent
            && store.get_canonical_block_hash(first.header.number).await? != Some(first_hash);
        if !extends_prefix && !is_competing_sibling {
            return Err(ChainError::Custom(format!(
                "non-contiguous EthrexDB import across already-canonical prefix boundary: block {} ({first_hash:#x}, parent {:#x}) does not extend canonical block {prev_num} ({prev_hash:#x})",
                first.header.number, first.header.parent_hash
            )));
        }
    }

    // The first block of a short import that its checks reject.
    let mut rejected: Option<ChainError> = None;
    if remaining.len() > max_unsealed {
        let too_long = format!(
            "chain file has {} non-canonical blocks which exceeds EthrexDB's atomic rollback window ({max_unsealed} blocks)",
            remaining.len()
        );
        match partial {
            Ok(Some(true)) => {}
            Ok(Some(false)) => {
                return Err(ChainError::Custom(format!(
                    "{too_long}; refusing it, as ETHREX_IMPORT_ALLOW_PARTIAL=0 asks"
                )));
            }
            Ok(None) => {
                if is_l1 && extends_head(store, &remaining).await? {
                    extend_head_in_chunks(store, blockchain, remaining).await?;
                    return Ok(size);
                }
                return Err(ChainError::Custom(format!(
                    "{too_long} and does not only extend the canonical head of an L1; refusing it, as a failure could not be taken back (ETHREX_IMPORT_ALLOW_PARTIAL=1 imports it in chunks all the same)"
                )));
            }
            Err(err) => return Err(ChainError::Custom(err.clone())),
        }
        // Resumable chunked mode requires a strictly linear, contiguous chain (including across
        // any skipped-prefix boundary) before mutating any canonical state so mixed-branch or
        // corrupt/wrong-network files are rejected up front.
        for (idx, block) in remaining.iter().enumerate() {
            if idx == 0
                && let Some((prev_num, prev_hash, _)) = prev_prefix_hdr
                && (block.header.number != prev_num.saturating_add(1)
                    || block.header.parent_hash != prev_hash)
            {
                return Err(ChainError::Custom(format!(
                    "chunked EthrexDB import requires strictly contiguous parent linkage across already-canonical prefix boundary: block {} (parent {:#x}) does not extend canonical block {prev_num} ({prev_hash:#x})",
                    block.header.number, block.header.parent_hash
                )));
            }
            if idx > 0 {
                let prev = &remaining[idx - 1];
                if block.header.number != prev.header.number.saturating_add(1)
                    || block.header.parent_hash != prev.hash()
                {
                    return Err(ChainError::Custom(format!(
                        "chunked EthrexDB import requires strictly contiguous parent linkage at index {idx}: block {} (parent {:#x}) does not extend block {} ({:#x})",
                        block.header.number,
                        block.header.parent_hash,
                        prev.header.number,
                        prev.hash()
                    )));
                }
            }
            check_before_adding(store, block, &remaining[..idx]).await?;
        }
        warn!(
            blocks = remaining.len(),
            chunk_limit = max_unsealed,
            "ETHREX_IMPORT_ALLOW_PARTIAL=1: running resumable chunked EthrexDB import (each committed chunk advances canonical/safe/finalized and checkpoints durably)"
        );
    } else {
        // Validate short imports up front BEFORE any capacity-preparation checkpoint so an
        // invalid body or unknown parent can never advance the durable checkpoint before failing.
        for (idx, block) in remaining.iter().enumerate() {
            let Err(err) = check_before_adding(store, block, &remaining[..idx]).await else {
                continue;
            };
            // The blocks ahead of it are still stored, so that a later file can build on them,
            // but only where that needs no checkpoint. An L2 cannot run stored blocks again that
            // were rolled back, so there the whole file is dropped.
            let fits = store.inline_merkle_v2_unsealed_depth() + idx <= max_unsealed;
            if idx == 0 || !fits || !is_l1 || is_store_failure(&err) {
                return Err(err);
            }
            remaining.truncate(idx);
            rejected = Some(err);
            break;
        }
    }

    // Free any unsealed headroom above the durable checkpoint ONLY AFTER upfront validation
    // succeeds, and ONLY when every incoming block proves its actual canonical common ancestor
    // so an incomplete side-chain walk can never seal away a required fork point.
    if store.inline_merkle_v2_unsealed_depth() + remaining.len() > max_unsealed {
        let canon_num = store.get_latest_block_number()?;
        let durable_num = store
            .inline_merkle_v2_durable_head_block()
            .map(|(n, _, _)| n)
            .unwrap_or(0);
        let mut fork_point = canon_num;
        let mut all_ancestors_proven = true;
        // Memoize in-batch blocks and proven canonical-ancestor heights so ancestry proof is O(N).
        let mut in_batch_parents: std::collections::HashMap<
            ethrex_common::types::BlockHash,
            (u64, ethrex_common::types::BlockHash),
        > = std::collections::HashMap::with_capacity(remaining.len());
        let mut proven_canon_height: std::collections::HashMap<
            ethrex_common::types::BlockHash,
            u64,
        > = std::collections::HashMap::with_capacity(remaining.len());
        for block in &remaining {
            let mut ancestor_num = block.header.number.saturating_sub(1);
            let mut ancestor_hash = block.header.parent_hash;
            let mut visited: Vec<ethrex_common::types::BlockHash> = Vec::new();
            let mut resolved_height: Option<u64> = None;
            loop {
                if let Some(&cached_h) = proven_canon_height.get(&ancestor_hash) {
                    resolved_height = Some(cached_h);
                    break;
                }
                if ancestor_num <= canon_num
                    && store.get_canonical_block_hash_sync(ancestor_num)? == Some(ancestor_hash)
                {
                    resolved_height = Some(ancestor_num);
                    break;
                }
                if ancestor_num == 0 {
                    break;
                }
                visited.push(ancestor_hash);
                if let Some(&(num, parent_hash)) = in_batch_parents.get(&ancestor_hash)
                    && num == ancestor_num
                {
                    ancestor_num = num.saturating_sub(1);
                    ancestor_hash = parent_hash;
                    continue;
                }
                let Some(hdr) = store.get_block_header_by_hash(ancestor_hash)? else {
                    break;
                };
                if hdr.number != ancestor_num {
                    break;
                }
                ancestor_num = hdr.number.saturating_sub(1);
                ancestor_hash = hdr.parent_hash;
            }
            let Some(h) = resolved_height else {
                all_ancestors_proven = false;
                break;
            };
            for v in visited {
                proven_canon_height.insert(v, h);
            }
            let block_hash = block.hash();
            in_batch_parents.insert(block_hash, (block.header.number, block.header.parent_hash));
            proven_canon_height.insert(block_hash, h);
            fork_point = fork_point.min(h);
        }
        if all_ancestors_proven
            && fork_point > durable_num
            && let Some(ckpt_hash) = store.get_canonical_block_hash(fork_point).await?
        {
            store.checkpoint_inline_merkle_v2_through(ckpt_hash)?;
        }
    }

    let restore_canonical_on_err =
        |orig_canon_hdr: &Option<ethrex_common::types::BlockHeader>| -> Result<(), ChainError> {
            if let Some(canon_hdr) = orig_canon_hdr {
                let _v2_guard = store.lock_v2_branch_mutation()?;
                if store.inline_merkle_v2_head_block()
                    != Some((canon_hdr.number, canon_hdr.hash(), canon_hdr.state_root))
                {
                    blockchain
                    .reconcile_v2_state_to_block(canon_hdr)
                    .map_err(|restore_err| {
                        error!(
                            canon_num = canon_hdr.number,
                            canon_hash = %canon_hdr.hash(),
                            error = %restore_err,
                            "Failed to restore EthrexDB v2 canonical head after failed import chunk"
                        );
                        ChainError::StoreError(StoreError::Custom(format!(
                            "failed to restore EthrexDB v2 canonical head {} ({:#x}) after failed import chunk: {restore_err}",
                            canon_hdr.number,
                            canon_hdr.hash()
                        )))
                    })?;
                }
            }
            Ok(())
        };

    // Kept in case that the blocks of a short file do not fit into the overlay memory all at once.
    let may_chunk = is_l1
        && rejected.is_none()
        && remaining.len() <= max_unsealed
        && matches!(partial, Ok(None | Some(true)));
    let mut again = may_chunk.then(|| remaining.clone());

    // A file that is known to fail must not seal canonical blocks to make room for its own.
    let no_checkpoints = match rejected {
        Some(_) => Some(store.pause_inline_merkle_v2_checkpoints().await?),
        None => None,
    };

    while !remaining.is_empty() {
        let take = remaining.len().min(max_unsealed);
        let chunk: Vec<Block> = remaining.drain(..take).collect();
        let is_last_chunk = remaining.is_empty();
        let chunk_last_header = chunk.last().map(|b| b.header.clone());
        let orig_canon_num = store.get_latest_block_number()?;
        let orig_canon_hdr = match store.get_canonical_block_hash_sync(orig_canon_num)? {
            Some(h) => store.get_block_header_by_hash(h)?,
            None => None,
        };

        type PreparedImportFcu = (
            u64,
            ethrex_common::types::BlockHash,
            Vec<(u64, ethrex_common::types::BlockHash)>,
        );
        let rejected = rejected.take();
        let pre_fcu_res: Result<PreparedImportFcu, ChainError> = async {
            let added = add_chain_blocks(store, blockchain, chunk).await;
            if let Some(rejected) = rejected {
                return Err(match added {
                    Err(ChainError::StoreError(full)) if full.is_unsealed_capacity_exhausted() => {
                        warn!(%full, "No room for all blocks ahead of a rejected one");
                        rejected
                    }
                    Err(err) => err,
                    Ok(()) => rejected,
                });
            }
            added?;

            let Some(last_hdr) = chunk_last_header else {
                return Err(ChainError::ParentNotFound);
            };
            let head_hash = last_hdr.hash();
            let (head_number, numbers_and_hashes) =
                collect_ancestry_canonical_entries(store, head_hash).await?;

            // Never allow a mixed/re-imported tail ending on an already-canonical ancestor (e.g.
            // `[A1, B1, A1]` when canonical head is already `A3`) to rewind an ahead canonical
            // chain.
            let current_latest = store.get_latest_block_number()?;
            if head_number < current_latest
                && store.get_canonical_block_hash(head_number).await? == Some(head_hash)
            {
                return Err(ChainError::Custom(format!(
                    "refusing to rewind canonical head {current_latest} to already-canonical ancestor {head_number} ({head_hash:#x})"
                )));
            }

            {
                let _v2_guard = store.lock_v2_branch_mutation()?;
                if !store.inline_merkle_v2_can_extend_block(
                    head_number,
                    head_hash,
                    last_hdr.state_root,
                ) {
                    blockchain.reconcile_v2_state_to_block(&last_hdr)?;
                }
            }
            Ok((head_number, head_hash, numbers_and_hashes))
        }
        .await;

        let (head_number, head_hash, numbers_and_hashes) = match pre_fcu_res {
            Ok(prepared) => prepared,
            Err(err) => {
                // Pre-FCU failure (execution, ancestry, rewind guard, or reconciliation): FCU was
                // never attempted, so always restore EthrexDB back to `orig_canon_hdr`.
                restore_canonical_on_err(&orig_canon_hdr)?;
                let out_of_room =
                    matches!(&err, ChainError::StoreError(e) if e.is_unsealed_capacity_exhausted());
                if out_of_room || no_checkpoints.is_some() {
                    // The blocks that ran out of room are gone. The checkpoint worker, which goes
                    // on when the pause ends, must not seal canonical blocks for them either.
                    store.forget_inline_merkle_v2_overlay_pressure();
                }
                if out_of_room
                    && let Some(blocks) = again.take()
                    && extends_head(store, &blocks).await?
                {
                    warn!(%err, "No room for all blocks of the file at once");
                    extend_head_in_chunks(store, blockchain, blocks).await?;
                    return Ok(size);
                }
                return Err(err);
            }
        };

        if let Err(err) = store
            .forkchoice_update(
                numbers_and_hashes,
                head_number,
                head_hash,
                Some(head_number),
                Some(head_number),
            )
            .await
        {
            // FCU was attempted: require positive evidence from the durable chain history head before
            // rolling EthrexDB back so we never undo an already-committed canonical FCU or
            // silently act on an ambiguous durability read.
            match store.durable_canonical_head_hash().await {
                Ok(Some(committed)) if committed == head_hash => {
                    return Err(err.into());
                }
                Ok(Some(committed))
                    if orig_canon_hdr
                        .as_ref()
                        .is_some_and(|c| c.hash() == committed) =>
                {
                    restore_canonical_on_err(&orig_canon_hdr)?;
                    return Err(err.into());
                }
                Ok(other) => {
                    return Err(ChainError::StoreError(StoreError::Custom(format!(
                        "ambiguous durable canonical head ({other:?}) after failed import FCU to {head_number} ({head_hash:#x}): {err}"
                    ))));
                }
                Err(read_err) => {
                    return Err(ChainError::StoreError(StoreError::Custom(format!(
                        "failed to verify durable canonical head after failed import FCU to {head_number} ({head_hash:#x}): fcu_err={err}; read_err={read_err}"
                    ))));
                }
            }
        }

        if !is_last_chunk {
            store.checkpoint_inline_merkle_v2_through(head_hash)?;
        }
    }

    Ok(size)
}

/// Whether `blocks` are one chain, each on the one before, and the first on the canonical head.
async fn extends_head(store: &Store, blocks: &[Block]) -> Result<bool, ChainError> {
    let head = store.get_latest_block_number()?;
    let Some(mut parent) = store.get_canonical_block_hash(head).await? else {
        return Ok(false);
    };
    for (number, block) in (head.saturating_add(1)..).zip(blocks) {
        if block.header.number != number || block.header.parent_hash != parent {
            return Ok(false);
        }
        parent = block.hash();
    }
    Ok(true)
}

/// Makes the state of `header` the one that EthrexDB is at. Blocks that are stored and known to be valid
/// are not executed by an import, but their state is gone if they were rolled back.
fn materialize(
    store: &Store,
    blockchain: &Blockchain,
    header: &BlockHeader,
) -> Result<(), ChainError> {
    let _guard = store.lock_v2_branch_mutation()?;
    let block = (header.number, header.hash(), header.state_root);
    if store.inline_merkle_v2_head_block() != Some(block) {
        blockchain.reconcile_v2_state_to_block(header)?;
    }
    Ok(())
}

/// Imports a chain that [`extends_head`] and is too long, or too big for the overlay memory, to be taken
/// back. Like a sync does: in chunks that fit into the free part of the rollback window. Each valid chunk becomes canonical. Canonical
/// blocks are sealed only between chunks and as far as the checkpoints of a running node do it, so the
/// usual reorgs stay possible and a chunk that fails has sealed nothing. The exception is a single block
/// that does not fit into the overlay memory beside the canonical ones: for it, they are sealed up to
/// the head.
///
/// If a block fails, the head is the last block of the chunk before. The log names it, and the same
/// import with a corrected file goes on from there.
async fn extend_head_in_chunks(
    store: &Store,
    blockchain: &Blockchain,
    mut blocks: Vec<Block>,
) -> Result<(), ChainError> {
    /// As in full sync.
    const CHUNK: usize = 64;
    for (idx, block) in blocks.iter().enumerate() {
        check_before_adding(store, block, &blocks[..idx]).await?;
    }
    let window = store.inline_merkle_v2_rollback_window().saturating_sub(1);
    let lag = store.inline_merkle_v2_fcu_checkpoint_lag();
    info!(
        blocks = blocks.len(),
        "Importing a chain in chunks. Each one becomes canonical"
    );
    let mut limit = CHUNK;
    // Held from before a chunk runs until it is canonical, also between its attempts: neither the pipeline
    // nor the checkpoint worker may seal canonical blocks for one that may fail.
    let mut no_checkpoints = None;
    while !blocks.is_empty() {
        let head = store.get_latest_block_number()?;
        let head_header = store
            .get_block_header(head)?
            .ok_or(ChainError::ParentNotFound)?;
        let room = || window.saturating_sub(store.inline_merkle_v2_unsealed_depth());
        if no_checkpoints.is_none()
            && room() < limit.min(blocks.len())
            && let Some(hash) = store
                .get_canonical_block_hash(head.saturating_sub(lag))
                .await?
        {
            store.checkpoint_inline_merkle_v2_through(hash)?;
        }
        let take = room().max(1).min(limit).min(blocks.len());
        let chunk = blocks[..take].to_vec();
        let mut entries = Vec::with_capacity(take);
        for block in &chunk {
            entries.push((block.header.number, block.hash()));
        }
        let last_header = chunk.last().map(|block| block.header.clone());
        if no_checkpoints.is_none() {
            no_checkpoints = Some(store.pause_inline_merkle_v2_checkpoints().await?);
        }
        let added = match add_chain_blocks(store, blockchain, chunk).await {
            Ok(()) => last_header
                .as_ref()
                .map_or(Ok(()), |last| materialize(store, blockchain, last)),
            Err(err) => Err(err),
        };
        if let Err(err) = added {
            // The blocks before the failed one are in the store, but not canonical.
            materialize(store, blockchain, &head_header)?;
            store.forget_inline_merkle_v2_overlay_pressure();
            let out_of_room =
                matches!(&err, ChainError::StoreError(e) if e.is_unsealed_capacity_exhausted());
            if out_of_room && take > 1 {
                limit = take / 2;
                warn!(%err, limit, "No room for a chunk of blocks, trying a smaller one");
                continue;
            }
            // Blocks so big that the usual number of reversible ones does not fit into memory.
            let unsealed = store.inline_merkle_v2_unsealed_depth();
            if out_of_room && unsealed > 0 {
                no_checkpoints = None;
                store.checkpoint_inline_merkle_v2_through(head_header.hash())?;
                if store.inline_merkle_v2_unsealed_depth() < unsealed {
                    continue;
                }
            }
            error!(
                head,
                hash = %head_header.hash(),
                %err,
                left = blocks.len(),
                "The import stopped. The blocks up to this head are canonical"
            );
            return Err(err);
        }
        let Some(&(number, hash)) = entries.last() else {
            break;
        };
        blocks.drain(..take);
        // As for a short file, an import that has succeeded is final.
        let last = blocks.is_empty().then_some(number);
        store
            .forkchoice_update(entries, number, hash, last, last)
            .await?;
        no_checkpoints = None;
    }
    Ok(())
}

/// Executes and stores the blocks of a chain that are not in the store yet.
///
/// The first blocks of a long chain are queued and added in batches. A block that is
/// rejected before it is executed does not drop the ones queued ahead of it: they are
/// added first, so they are in the store when the error is returned.
async fn add_chain_blocks(
    store: &Store,
    blockchain: &Blockchain,
    blocks: Vec<Block>,
) -> Result<(), ChainError> {
    const IMPORT_BATCH_SIZE: usize = 1024;
    // Leave room for the checkpoint lag when importing a full batch.
    const MIN_FULL_BLOCKS: usize = 132;

    let mut block_batch: Vec<Block> = vec![];
    let size = blocks.len();
    // Execute block by block
    let mut last_progress_log = Instant::now();
    for (index, block) in blocks.into_iter().enumerate() {
        let hash = block.hash();
        let number = block.header.number;

        // Log progress every 10 seconds
        if last_progress_log.elapsed() >= Duration::from_secs(10) {
            let processed = index + 1;
            let percent = (((processed as f64 / size as f64) * 100.0) * 10.0).round() / 10.0;
            info!(processed, total = size, percent, "Import progress");
            last_progress_log = Instant::now();
        }

        // Check if the block is already executed and stored (header + body present; on EthrexDB
        // also require canonical membership or live validation so noncanonical blocks left over
        // from an earlier failed import before a process restart are cleanly re-executed and
        // re-validated).
        let already_stored = store.get_block_number(hash).await?.is_some()
            && store.get_block_body_by_hash(hash).await?.is_some();
        let already_valid_for_v2 = !store.is_inline_merkle_v2()
            || store.get_canonical_block_hash(number).await? == Some(hash)
            || store.is_block_validated(number, hash, block.header.state_root)?;
        if already_stored && already_valid_for_v2 {
            info!("Block {hash:#x} is already in the blockchain");
            continue;
        }

        if let Err(err) = check_before_adding(store, &block, &block_batch).await {
            add_queued_blocks(blockchain, &mut block_batch).await?;
            return Err(err);
        }

        if index + MIN_FULL_BLOCKS < size {
            block_batch.push(block);
            if block_batch.len() >= IMPORT_BATCH_SIZE {
                add_queued_blocks(blockchain, &mut block_batch).await?;
            }
        } else {
            // We need to have the state of the latest 128 blocks
            add_queued_blocks(blockchain, &mut block_batch).await?;
            blockchain
                .add_block_pipeline_bounded_verified(block, None, DB_COMMIT_THRESHOLD)
                .inspect_err(|_| warn!("Failed to add block {number} with hash {hash:#x}"))?;
        }
    }

    // Nothing is left here unless the chain ended on blocks that were already stored.
    add_queued_blocks(blockchain, &mut block_batch).await
}

/// The checks a block passes before it is executed: its parent is known and its body
/// matches its header. `queued` are the blocks queued ahead of it, which have not
/// reached the store yet.
///
/// The parent is checked here because adding a block whose parent is unknown keeps it
/// in the store as a pending block, and a chain of another network would leave one
/// for each of its blocks.
async fn check_before_adding(
    store: &Store,
    block: &Block,
    queued: &[Block],
) -> Result<(), ChainError> {
    let parent_hash = block.header.parent_hash;
    // The last queued block first: it is the parent in a chain without branches.
    let parent_is_known = queued
        .iter()
        .rev()
        .any(|queued| queued.hash() == parent_hash)
        || store.get_block_number(parent_hash).await?.is_some();
    if !parent_is_known {
        if block.header.number == 1 {
            // Block number 1's parent not found, the chain must not belong to the same network as the genesis file
            warn!(
                "The chain file is not compatible with the genesis file. Are you sure you selected the correct network?"
            );
        }
        return Err(ChainError::ParentNotFound);
    }
    validate_block_body(&block.header, &block.body, &ethrex_crypto::NativeCrypto)
        .map_err(InvalidBlockError::InvalidBody)?;
    Ok(())
}

/// Adds the queued blocks of a chain to the store, in a batch.
async fn add_queued_blocks(
    blockchain: &Blockchain,
    queued: &mut Vec<Block>,
) -> Result<(), ChainError> {
    if queued.is_empty() {
        return Ok(());
    }
    blockchain
        .add_blocks_in_batch_verified(mem::take(queued), &[], CancellationToken::new())
        .await
        .map_err(|(err, _)| err)
}

pub async fn import_blocks_bench(
    path: &str,
    datadir: &Path,
    genesis: Genesis,
    blockchain_opts: BlockchainOptions,
    export_bal_path: Option<&str>,
    with_bal_path: Option<&str>,
) -> Result<(), ChainError> {
    import_blocks_bench_with_store_config(
        path,
        datadir,
        genesis,
        ethrex_storage::StoreConfig::default(),
        blockchain_opts,
        export_bal_path,
        with_bal_path,
    )
    .await
}

pub async fn import_blocks_bench_with_store_config(
    path: &str,
    datadir: &Path,
    genesis: Genesis,
    store_config: ethrex_storage::StoreConfig,
    blockchain_opts: BlockchainOptions,
    export_bal_path: Option<&str>,
    with_bal_path: Option<&str>,
) -> Result<(), ChainError> {
    import_blocks_bench_with_store_config_and_backend(
        path,
        datadir,
        genesis,
        store_config,
        blockchain_opts,
        export_bal_path,
        with_bal_path,
        None,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub async fn import_blocks_bench_with_store_config_and_backend(
    path: &str,
    datadir: &Path,
    genesis: Genesis,
    store_config: ethrex_storage::StoreConfig,
    blockchain_opts: BlockchainOptions,
    export_bal_path: Option<&str>,
    with_bal_path: Option<&str>,
    backend_override: Option<&str>,
) -> Result<(), ChainError> {
    let import_files = resolve_import_files(path)?;
    import_blocks_bench_with_store_config_and_backend_and_lock(
        path,
        import_files,
        datadir,
        genesis,
        store_config,
        blockchain_opts,
        export_bal_path,
        with_bal_path,
        backend_override,
        None,
        &crate::config::SelfHealConfig::default(),
        &[],
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn import_blocks_bench_with_store_config_and_backend_and_lock(
    path: &str,
    import_files: (bool, Vec<PathBuf>),
    datadir: &Path,
    genesis: Genesis,
    store_config: ethrex_storage::StoreConfig,
    blockchain_opts: BlockchainOptions,
    export_bal_path: Option<&str>,
    with_bal_path: Option<&str>,
    backend_override: Option<&str>,
    held_lock: Option<crate::labs_self_heal::DatadirLock>,
    self_heal_config: &crate::config::SelfHealConfig,
    extra_excluded_export_paths: &[PathBuf],
) -> Result<(), ChainError> {
    let start_time = Instant::now();
    let (is_dir, files) = import_files;
    let is_l1 = matches!(blockchain_opts.r#type, BlockchainType::L1);
    let ethrexdb_cfg_for_export = store_config.ethrexdb.clone();
    let env_backend = crate::labs_self_heal::read_env_utf8_strict("ETHREX_STORAGE_BACKEND")?;
    let explicit_raw = backend_override
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            env_backend
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
        });
    if !is_l1 {
        if let Some(raw) = explicit_raw {
            crate::labs_self_heal::normalize_storage_backend_name(Some(raw))?;
        }
        if !is_memory_datadir(datadir) && datadir.exists() {
            validate_l2_datadir_layout(datadir, "L2 import")
                .map_err(|e| ethrex_storage::error::StoreError::Custom(e.to_string()))?;
        }
    }
    if let Some(bal_path) = export_bal_path {
        validate_export_output_path(
            Path::new(bal_path),
            datadir,
            &ethrexdb_cfg_for_export,
            extra_excluded_export_paths,
        )
        .map_err(|e| ethrex_storage::error::StoreError::Custom(e.to_string()))?;
    }
    init_datadir(datadir);
    let _datadir_lock = if held_lock.is_some() {
        held_lock
    } else if !is_memory_datadir(datadir) {
        Some(crate::labs_self_heal::DatadirLock::try_acquire(datadir)?)
    } else {
        None
    };
    if !is_l1 && !is_memory_datadir(datadir) {
        crate::initializers::refuse_database_under_verification(datadir)?;
    }
    let (existing_backend, existing_epoch) = if !is_memory_datadir(datadir)
        && !datadir
            .join(crate::labs_self_heal::TRANSITION_MARKER_FILENAME)
            .try_exists()
            .unwrap_or(false)
    {
        let (backend, epoch, _) = crate::labs_self_heal::detect_existing_datadir_state(datadir)?;
        (backend, epoch)
    } else {
        (None, None)
    };
    let effective_backend = if explicit_raw.is_some() {
        crate::labs_self_heal::normalize_storage_backend_name(explicit_raw)?
    } else if matches!(blockchain_opts.r#type, BlockchainType::L1)
        && let Some(detected) = existing_backend
            .as_deref()
            .and_then(ethrexdb_backend_static_name)
    {
        detected
    } else {
        "ethrexdb-pure"
    };
    let is_l1 = matches!(blockchain_opts.r#type, BlockchainType::L1);
    let requested_epoch = if let Some(ref lock) = _datadir_lock {
        let requested_epoch =
            crate::labs_self_heal::requested_data_epoch_from_env_or_config(self_heal_config)?
                .or_else(|| {
                    (existing_backend.as_deref() == Some(effective_backend))
                        .then_some(existing_epoch)
                        .flatten()
                });
        crate::labs_self_heal::prepare_datadir_non_destructive(
            lock,
            effective_backend,
            requested_epoch.as_deref(),
            !is_l1,
        )?;
        requested_epoch
    } else {
        None
    };
    let expected_chain_id = genesis.config.chain_id;
    let expected_genesis_hash = genesis.get_block().hash();
    let store =
        init_store_with_config_and_backend(datadir, genesis, store_config, Some(effective_backend))
            .await?;
    if let Some(ref lock) = _datadir_lock {
        let actual_genesis_hash = store
            .get_canonical_block_hash(0)
            .await?
            .unwrap_or(expected_genesis_hash);
        let import_identity = crate::labs_self_heal::ExpectedDbIdentity {
            chain_id: expected_chain_id,
            genesis_hash: actual_genesis_hash,
            sync_mode: if is_l1 { "full" } else { "l2" },
        };
        crate::labs_self_heal::stamp_validated_storage_meta(
            lock,
            effective_backend,
            requested_epoch.as_deref(),
            &import_identity,
        )?;
    }
    let blockchain = init_blockchain(store.clone(), blockchain_opts);
    blockchain.warm_up_for_execution();
    regenerate_head_state(&store, &blockchain).await.unwrap();
    blockchain.warm_up_head_storage();

    if let Some(bal_path) = export_bal_path {
        info!(path = %bal_path, "Will export BALs to file");
    }

    // If it's an .rlp file it will be just one chain, but if it's a directory there can be multiple chains.
    if is_dir {
        info!(path = %path, "Importing blocks from directory");
    }
    let chains: Vec<Vec<Block>> = files
        .iter()
        .map(|entry| {
            info!(path = %entry.display(), "Importing blocks from file");
            utils::read_chain_file(entry)
                .unwrap_or_else(|e| panic!("failed to read chain file {}: {e:#}", entry.display()))
        })
        .collect();

    // Pre-load all BALs into memory upfront to avoid per-block I/O during benchmark.
    // Done after chain loading so we can validate the count matches the number of
    // Amsterdam+ blocks across all chains and fail fast on truncated BAL files.
    let preloaded_bals = if let Some(bal_path) = with_bal_path {
        info!(path = %bal_path, "Loading BALs from file (parallel path)");
        use ethrex_common::types::block_access_list::BlockAccessList;
        use ethrex_rlp::decode::RLPDecode as _;
        use std::sync::Arc;
        let data = std::fs::read(bal_path)
            .unwrap_or_else(|e| panic!("failed to read BAL file at {bal_path:?}: {e}"));
        let mut remaining = data.as_slice();
        let mut bals: Vec<Arc<BlockAccessList>> = Vec::new();
        while !remaining.is_empty() {
            let (bal, rest) = BlockAccessList::decode_unfinished(remaining)
                .unwrap_or_else(|e| panic!("failed to decode BAL from {bal_path:?}: {e}"));
            bals.push(Arc::new(bal));
            remaining = rest;
        }
        let amsterdam_blocks = chains
            .iter()
            .flatten()
            .filter(|b| b.header.block_access_list_hash.is_some())
            .count();
        assert_eq!(
            bals.len(),
            amsterdam_blocks,
            "--with-bal file at {bal_path:?} has {} entries but chain has {} Amsterdam+ blocks (block_access_list_hash set). \
             Mismatched BAL files would silently fall through to sequential execution and produce misleading benchmark numbers.",
            bals.len(),
            amsterdam_blocks,
        );
        info!(count = bals.len(), "Loaded BALs into memory");
        Some(bals)
    } else {
        None
    };

    let mut exported_bals = Vec::new();
    let mut total_blocks_imported = 0;
    // Shared across chains: a directory import processes multiple chain files
    // sequentially and the preloaded BAL list spans all Amsterdam+ blocks across
    // all chains, so the cursor must persist between chains.
    let mut bal_index = 0usize;
    let v2_max_unsealed = if store.is_inline_merkle_v2() {
        store
            .inline_merkle_v2_rollback_window()
            .saturating_sub(1)
            .max(1)
    } else {
        usize::MAX
    };
    for blocks in chains {
        let size = blocks.len();
        let mut numbers_and_hashes = Vec::new();
        // Execute block by block
        let mut last_progress_log = Instant::now();
        for (index, block) in blocks.into_iter().enumerate() {
            let hash = block.hash();
            let number = block.header.number;
            let header_clone = block.header.clone();

            // Log progress every 10 seconds
            if last_progress_log.elapsed() >= Duration::from_secs(10) {
                let processed = index + 1;
                let percent = (((processed as f64 / size as f64) * 100.0) * 10.0).round() / 10.0;
                info!(processed, total = size, percent, "Import progress");
                last_progress_log = Instant::now();
            }

            // Check if the block is already in the blockchain (on EthrexDB also require canonical
            // membership or live validation so noncanonical blocks left over across a restart are
            // re-executed and validated cleanly).
            let already_stored = store
                .get_block_number(hash)
                .await
                .map_err(|_e| {
                    ChainError::Custom(String::from(
                        "Couldn't check if block is already in the blockchain",
                    ))
                })?
                .is_some()
                && store.get_block_body_by_hash(hash).await?.is_some();
            let already_valid_for_v2 = !store.is_inline_merkle_v2()
                || store.get_canonical_block_hash(number).await? == Some(hash)
                || store.is_block_validated(number, hash, block.header.state_root)?;

            if already_stored && already_valid_for_v2 {
                info!("Block {} is already in the blockchain", block.hash());
                numbers_and_hashes.push((number, hash));
                continue;
            }

            validate_block_body(&block.header, &block.body, &ethrex_crypto::NativeCrypto)
                .map_err(InvalidBlockError::InvalidBody)?;

            // Look up preloaded BAL for this block (if --with-bal was provided).
            // BALs are only produced for Amsterdam+ blocks, so use a separate counter
            // that only advances for blocks that have a BAL hash in the header.
            let bal = if block.header.block_access_list_hash.is_some() {
                let b = preloaded_bals
                    .as_ref()
                    .and_then(|bals| bals.get(bal_index))
                    .cloned();
                bal_index += 1;
                b
            } else {
                None
            };

            if export_bal_path.is_some() {
                // Sequential path: execute and capture the produced BAL
                let produced_bal = blockchain
                    .add_block_pipeline_bounded_verified(block, None, DB_COMMIT_THRESHOLD)
                    .inspect_err(|err| match err {
                        ChainError::ParentNotFound if number == 1 => warn!("The chain file is not compatible with the genesis file. Are you sure you selected the correct network?"),
                        _ => warn!("Failed to add block {number} with hash {hash:#x}"),
                    })?;

                if let Some(bal) = produced_bal {
                    exported_bals.push(bal);
                }
            } else {
                // Normal path (or parallel if BAL was loaded)
                blockchain
                    .add_block_pipeline_bounded_verified(block, bal, DB_COMMIT_THRESHOLD)
                    .inspect_err(|err| match err {
                        ChainError::ParentNotFound if number == 1 => warn!("The chain file is not compatible with the genesis file. Are you sure you selected the correct network?"),
                        _ => warn!("Failed to add block {number} with hash {hash:#x}"),
                    })?;
            }

            // Wait for the persist worker to drain the block just applied: its
            // trie diff-layer build, the disk flush and the in-memory eviction.
            // Keeps the next block's per-block timer from absorbing the previous
            // block's background persistence cost.
            store.wait_for_persistence_idle().await?;
            numbers_and_hashes.push((number, hash));

            // On Format v2 inline-Merkle storage, publish verified canonical FCU + checkpoint
            // before exceeding the rollback window so long benchmark chains never stall.
            if store.is_inline_merkle_v2()
                && store.inline_merkle_v2_unsealed_depth() >= v2_max_unsealed
                && let Some((head_number, head_hash)) = numbers_and_hashes.pop()
            {
                if let Ok(current_latest) = store.get_latest_block_number()
                    && head_number < current_latest
                    && store.get_canonical_block_hash(head_number).await? == Some(head_hash)
                {
                    return Err(ChainError::Custom(format!(
                        "refusing to rewind canonical head {current_latest} to already-canonical ancestor {head_number} ({head_hash:#x})"
                    )));
                }
                let _v2_guard = store.lock_v2_branch_mutation()?;
                if !store.inline_merkle_v2_can_extend_block(
                    head_number,
                    head_hash,
                    header_clone.state_root,
                ) {
                    blockchain.reconcile_v2_state_to_block(&header_clone)?;
                }
                drop(_v2_guard);
                let chunk_entries = std::mem::take(&mut numbers_and_hashes);
                store
                    .forkchoice_update(
                        chunk_entries,
                        head_number,
                        head_hash,
                        Some(head_number),
                        Some(head_number),
                    )
                    .await?;
                store.checkpoint_inline_merkle_v2_through(head_hash)?;
            }
        }

        // Make head canonical and label all special blocks correctly.
        if let Some((head_number, head_hash)) = numbers_and_hashes.pop() {
            if store.is_inline_merkle_v2()
                && let Ok(current_latest) = store.get_latest_block_number()
                && head_number < current_latest
                && store.get_canonical_block_hash(head_number).await? == Some(head_hash)
            {
                return Err(ChainError::Custom(format!(
                    "refusing to rewind canonical head {current_latest} to already-canonical ancestor {head_number} ({head_hash:#x})"
                )));
            }
            if store.is_inline_merkle_v2()
                && let Some(head_hdr) = store.get_block_header_by_hash(head_hash)?
            {
                let _v2_guard = store.lock_v2_branch_mutation()?;
                if !store.inline_merkle_v2_can_extend_block(
                    head_number,
                    head_hash,
                    head_hdr.state_root,
                ) {
                    blockchain.reconcile_v2_state_to_block(&head_hdr)?;
                }
            }
            store
                .forkchoice_update(
                    numbers_and_hashes,
                    head_number,
                    head_hash,
                    Some(head_number),
                    Some(head_number),
                )
                .await?;
        }

        total_blocks_imported += size;
    }

    // Re-validate against effective post-open storage paths and write exported BALs atomically
    // into the verified canonical parent directory.
    if let Some(bal_path) = export_bal_path {
        let resolved_target = validate_export_output_path(
            Path::new(bal_path),
            datadir,
            &ethrexdb_cfg_for_export,
            extra_excluded_export_paths,
        )
        .map_err(|e| ethrex_storage::error::StoreError::Custom(e.to_string()))?;
        let mut buf = Vec::new();
        for bal in &exported_bals {
            bal.encode(&mut buf);
        }
        let (tmp_path, mut tmp_file) =
            create_atomic_output_temp(&resolved_target).map_err(|e| {
                ethrex_storage::error::StoreError::Custom(format!(
                    "failed to create BAL temp file for {bal_path}: {e}"
                ))
            })?;
        if let Err(e) = tmp_file.write_all(&buf).and_then(|()| tmp_file.sync_all()) {
            drop(tmp_file);
            let _ = std::fs::remove_file(&tmp_path);
            return Err(ethrex_storage::error::StoreError::Custom(format!(
                "failed writing BAL file at {bal_path}: {e}"
            ))
            .into());
        }
        drop(tmp_file);
        if let Err(e) = std::fs::rename(&tmp_path, &resolved_target) {
            let _ = std::fs::remove_file(&tmp_path);
            return Err(ethrex_storage::error::StoreError::Custom(format!(
                "failed publishing BAL file at {bal_path}: {e}"
            ))
            .into());
        }
        info!(count = exported_bals.len(), "Exported BALs to file");
    }

    let total_duration = start_time.elapsed();

    if std::env::var("ETHREX_IRA_TELEMETRY")
        .ok()
        .is_some_and(|v| matches!(v.trim(), "1" | "true" | "TRUE" | "on" | "ON"))
    {
        let (active_prepared, active_snapshots) = store.ira_pin_counts();
        eprintln!(
            "[IRA_PINS_FINAL] active_prepared={active_prepared} active_snapshots={active_snapshots}"
        );
    }

    // Enforce an authoritative final durability barrier (outside benchmark execution timing).
    store.shutdown().await?;

    info!(
        blocks = total_blocks_imported,
        seconds = total_duration.as_secs_f64(),
        "Import completed"
    );
    Ok(())
}

pub async fn export_blocks(
    path: &str,
    datadir: &Path,
    first_number: Option<u64>,
    last_number: Option<u64>,
) -> eyre::Result<()> {
    export_blocks_with_backend(path, datadir, first_number, last_number, None).await
}

pub async fn export_blocks_with_backend(
    path: &str,
    datadir: &Path,
    first_number: Option<u64>,
    last_number: Option<u64>,
    backend_override: Option<&str>,
) -> eyre::Result<()> {
    export_blocks_with_backend_and_config(
        path,
        datadir,
        first_number,
        last_number,
        backend_override,
        ethrex_storage::StoreConfig::default(),
    )
    .await
}

async fn export_blocks_with_backend_and_config(
    path: &str,
    datadir: &Path,
    first_number: Option<u64>,
    last_number: Option<u64>,
    backend_override: Option<&str>,
    store_config: ethrex_storage::StoreConfig,
) -> eyre::Result<()> {
    init_datadir(datadir);
    let _datadir_lock = if !is_memory_datadir(datadir) {
        Some(
            crate::labs_self_heal::DatadirLock::try_acquire(datadir)
                .map_err(|err| eyre::eyre!("Failed to acquire datadir lock: {err}"))?,
        )
    } else {
        None
    };
    if !is_memory_datadir(datadir)
        && datadir
            .join(crate::labs_self_heal::TRANSITION_MARKER_FILENAME)
            .try_exists()
            .map_err(|e| eyre::eyre!("Failed to check transition marker in {datadir:?}: {e}"))?
    {
        return Err(eyre::eyre!(
            "datadir {datadir:?} has an interrupted transition marker ({}); refusing to export incomplete database state",
            crate::labs_self_heal::TRANSITION_MARKER_FILENAME
        ));
    }
    let env_backend = crate::labs_self_heal::read_env_utf8_strict("ETHREX_STORAGE_BACKEND")
        .map_err(|err| eyre::eyre!("Invalid ETHREX_STORAGE_BACKEND: {err}"))?;
    let effective_backend = if backend_override.is_some()
        || env_backend.as_deref().is_some_and(|v| !v.trim().is_empty())
    {
        backend_override
    } else if !is_memory_datadir(datadir)
        && let Some(detected) = crate::labs_self_heal::detect_existing_datadir_state(datadir)
            .map_err(|err| eyre::eyre!("Failed to detect storage backend in {datadir:?}: {err}"))?
            .0
            .as_deref()
            .and_then(ethrexdb_backend_static_name)
    {
        Some(detected)
    } else {
        None
    };
    let resolved_target_path =
        validate_export_output_path(Path::new(path), datadir, &store_config.ethrexdb, &[])?;
    let store = load_store_with_config_and_backend(datadir, store_config, effective_backend)
        .await
        .map_err(|err| eyre::eyre!("Failed to load Store due to: {err}"))?;
    let start = first_number.unwrap_or_default();

    // If we have no latest block then we don't have any blocks to export
    let latest_number = match store.get_latest_block_number() {
        Ok(number) => number,
        Err(StoreError::MissingLatestBlockNumber) => {
            warn!("No blocks in the current chain, nothing to export!");
            return Ok(());
        }
        Err(err) => return Err(eyre::eyre!("Internal DB Error: {err}")),
    };

    // Get the earliest available block number to detect pruned blocks
    let earliest_number = match store.get_earliest_block_number().await {
        Ok(number) => number,
        Err(StoreError::MissingEarliestBlockNumber) => {
            // No earliest block set means everything from genesis is available
            0
        }
        Err(err) => {
            return Err(eyre::eyre!("Failed to get earliest block number: {err}"));
        }
    };

    // Check that the requested range doesn't exceed our current chain length
    if last_number.is_some_and(|number| number > latest_number) {
        warn!(
            "The requested block range exceeds the current amount of blocks in the chain {latest_number}"
        );
        return Ok(());
    }
    let end = last_number.unwrap_or(latest_number);

    // Check if start is before earliest available block (pruned data)
    let adjusted_start = if start < earliest_number {
        warn!(
            requested_start = start,
            earliest_available = earliest_number,
            "Requested start block has been pruned, adjusting to earliest available block"
        );
        earliest_number
    } else {
        start
    };

    // Check that the requested range makes sense
    if adjusted_start > end {
        warn!("Cannot export block range [{adjusted_start}..{end}], please input a valid range");
        return Ok(());
    }

    // Write blocks atomically via exclusive temp file + rename into the verified canonical parent.
    let (tmp_path, mut file) = create_atomic_output_temp(&resolved_target_path)?;
    let mut buffer = vec![];
    let mut last_output = Instant::now();
    let mut exported_count: u64 = 0;

    // Denominator for percent completed; avoid division by zero
    let denom = end.saturating_sub(adjusted_start) + 1;
    let export_result: eyre::Result<()> = async {
        for n in adjusted_start..=end {
            let block = match store.get_block_by_number(n).await {
                Ok(Some(block)) => block,
                Ok(None) => {
                    error!(
                        block_number = n,
                        earliest_available = earliest_number,
                        latest_available = latest_number,
                        "Block is missing within the available range - this indicates database corruption or unexpected state"
                    );
                    return Err(eyre::eyre!(
                        "block {n} is missing within available range [{earliest_number}..={latest_number}]"
                    ));
                }
                Err(err) => {
                    error!(block_number = n, error = %err, "Failed to read block from DB");
                    return Err(eyre::eyre!("failed to read block {n} from DB: {err}"));
                }
            };
            block.encode(&mut buffer);
            file.write_all(&buffer)?;
            buffer.clear();
            exported_count += 1;

            // Exporting the whole chain can take a while, so we need to show some output in the meantime
            if last_output.elapsed() > Duration::from_secs(5) {
                let percent = (exported_count * 100) / denom;
                info!(
                    current_block = n,
                    end_block = end,
                    percent_complete = percent,
                    blocks_exported = exported_count,
                    "Exporting blocks"
                );
                last_output = Instant::now();
            }
        }
        file.sync_all()?;
        Ok(())
    }
    .await;
    drop(file);
    if let Err(err) = export_result {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(err);
    }
    if let Err(err) = std::fs::rename(&tmp_path, &resolved_target_path) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(err.into());
    }

    info!(
        blocks_exported = exported_count,
        blocks_requested = end.saturating_sub(start) + 1,
        path = %path,
        "Exported blocks to file"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;
    use ethrex_rpc::RpcNamespace;

    /// Imports of more blocks than the rollback window, in an EthrexDB with little overlay memory.
    #[cfg(feature = "ethrexdb")]
    mod long_chain {
        use super::*;
        use ethrex_blockchain::payload::{BuildPayloadArgs, create_payload};
        use ethrex_common::{H160, H256};
        use ethrex_storage::{EngineType, backend::ethrexdb_hybrid::EthrexDbHybridBackend};
        use std::sync::Arc;

        fn genesis() -> Genesis {
            Genesis::try_from(Path::new(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../../fixtures/genesis/execution-api.json"
            )))
            .unwrap()
        }

        async fn open(dir: &Path, overlay_budget: usize) -> (Store, Arc<Blockchain>) {
            let backend =
                EthrexDbHybridBackend::open_with_unsealed_limits_for_test(dir, 256, overlay_budget)
                    .unwrap();
            let mut store = Store::from_backend_for_test(Arc::new(backend), dir).unwrap();
            store.add_initial_state(genesis()).await.unwrap();
            let blockchain = Arc::new(Blockchain::default_with_store(store.clone()));
            (store, blockchain)
        }

        /// `length` empty blocks on the genesis block.
        async fn chain(length: usize) -> Vec<Block> {
            let mut store = Store::new("chain", EngineType::InMemory).unwrap();
            store.add_initial_state(genesis()).await.unwrap();
            let blockchain = Blockchain::default_with_store(store.clone());
            let mut parent = store.get_block_header(0).unwrap().unwrap();
            let mut blocks = Vec::new();
            for _ in 0..length {
                let args = BuildPayloadArgs {
                    parent: parent.hash(),
                    timestamp: parent.timestamp + 12,
                    fee_recipient: H160::zero(),
                    random: H256::zero(),
                    withdrawals: Some(Vec::new()),
                    beacon_root: Some(H256::zero()),
                    slot_number: None,
                    version: 1,
                    elasticity_multiplier: 2,
                    gas_ceil: parent.gas_limit,
                };
                let payload = create_payload(&args, &store, Default::default()).unwrap();
                let block = blockchain.build_payload(payload).unwrap().payload;
                blockchain.add_block(block.clone()).unwrap();
                parent = block.header.clone();
                blocks.push(block);
            }
            blocks
        }

        /// `blocks` with a wrong state root in block `index`, and the ones after it on that block.
        fn broken_at(blocks: &[Block], index: usize) -> Vec<Block> {
            let mut chain = blocks.to_vec();
            chain[index].header.state_root = H256::repeat_byte(0xab);
            for i in index..chain.len() {
                let mut header = chain[i].header.clone();
                header.hash = Default::default();
                if i > index {
                    header.parent_hash = chain[i - 1].hash();
                }
                chain[i] = Block::new(header, chain[i].body.clone());
            }
            chain
        }

        fn durable(store: &Store) -> u64 {
            store.inline_merkle_v2_durable_head_block().unwrap().0
        }

        /// A budget that some blocks fit into, but not a whole chunk, and how many do.
        async fn budget(blocks: &[Block]) -> (usize, usize) {
            for shift in 10..30 {
                let dir = tempfile::tempdir().unwrap();
                let (store, blockchain) = open(dir.path(), 1 << shift).await;
                let mut fits = 0;
                for block in &blocks[..60] {
                    let added = import_chain(&store, &blockchain, vec![block.clone()]).await;
                    if added.is_err() || durable(&store) > 0 {
                        break;
                    }
                    fits += 1;
                }
                if (8..50).contains(&fits) {
                    return (1 << shift, fits);
                }
            }
            panic!("no budget that some of the blocks use up");
        }

        /// A chunk that runs out of memory is rolled back, and its first half run again. Those blocks are
        /// known to be valid by then, but their state is gone.
        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn a_long_chain_imports_with_room_for_a_part_of_a_chunk() {
            let blocks = chain(300).await;
            let (budget, _) = budget(&blocks).await;
            let dir = tempfile::tempdir().unwrap();
            let (store, blockchain) = open(dir.path(), budget).await;
            import_chain(&store, &blockchain, blocks.clone())
                .await
                .unwrap();
            let head = blocks.last().unwrap();
            assert_eq!(store.get_latest_block_number().unwrap(), 300);
            let engine = store.inline_merkle_v2_head_block().unwrap();
            assert_eq!(engine, (300, head.hash(), head.header.state_root));
        }

        /// With little memory the way back is given up only for blocks that became canonical in exchange,
        /// never for a chunk that fails.
        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn a_long_chain_that_fails_seals_only_for_blocks_it_adds() {
            let blocks = chain(330).await;
            let (budget, fits) = budget(&blocks).await;
            let canonical = fits - 4;
            // The bad block comes while there is room, right after that, and much later.
            for good in [1, 6, 20] {
                let dir = tempfile::tempdir().unwrap();
                let (store, blockchain) = open(dir.path(), budget).await;
                for block in &blocks[..canonical] {
                    import_chain(&store, &blockchain, vec![block.clone()])
                        .await
                        .unwrap();
                }
                assert_eq!(durable(&store), 0);
                import_chain(&store, &blockchain, broken_at(&blocks, canonical + good))
                    .await
                    .unwrap_err();
                let head = store.get_latest_block_number().unwrap() as usize;
                assert!((canonical..=canonical + good).contains(&head), "{head}");
                // A checkpoint that was asked for before or during the import may still come.
                assert_eq!(
                    store.wait_for_inline_merkle_v2_checkpoints_for_test().await,
                    None
                );
                let sealed = durable(&store);
                assert!(
                    sealed == 0 || head > canonical,
                    "sealed {sealed}, head {head}"
                );
                let engine = store.inline_merkle_v2_head_block().unwrap();
                assert_eq!(
                    engine.1,
                    blocks[head - 1].hash(),
                    "the state is at the head"
                );

                import_chain(&store, &blockchain, blocks.clone())
                    .await
                    .unwrap();
                assert_eq!(store.get_latest_block_number().unwrap(), 330);
            }
        }

        /// The rest of a corrected file can be short enough for the window, but still too big for the memory.
        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn a_corrected_long_chain_goes_on_when_its_rest_is_short() {
            let blocks = chain(330).await;
            let (budget, _) = budget(&blocks).await;
            let dir = tempfile::tempdir().unwrap();
            let (store, blockchain) = open(dir.path(), budget).await;
            import_chain(&store, &blockchain, broken_at(&blocks, 150))
                .await
                .unwrap_err();
            let head = store.get_latest_block_number().unwrap();
            assert!((100..=150).contains(&head), "{head}");
            let at_head = |number: u64| {
                let block = &blocks[number as usize - 1];
                assert_eq!(store.get_latest_block_number().unwrap(), number);
                let engine = store.inline_merkle_v2_head_block().unwrap();
                assert_eq!(engine, (number, block.hash(), block.header.state_root));
            };

            // Only as a whole: it does not fit, and the head stays.
            let refused =
                import_chain_v2_bounded(&store, &blockchain, blocks.clone(), &Ok(Some(false)));
            let err = refused.await.unwrap_err();
            assert!(
                matches!(&err, ChainError::StoreError(e) if e.is_unsealed_capacity_exhausted()),
                "{err:?}"
            );
            at_head(head);

            import_chain_v2_bounded(&store, &blockchain, blocks.clone(), &Ok(None))
                .await
                .unwrap();
            at_head(330);
        }

        /// A short file that does not fit into the memory ends at its last good chunk if a block fails, and
        /// the corrected file goes on from there. Without partial imports the head stays.
        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn a_short_chain_that_does_not_fit_ends_at_its_last_good_chunk() {
            let blocks = chain(100).await;
            let (budget, _) = budget(&blocks).await;
            let bad = 90;
            for (partial, keeps_chunks) in [(Ok(Some(false)), false), (Ok(None), true)] {
                let dir = tempfile::tempdir().unwrap();
                let (store, blockchain) = open(dir.path(), budget).await;
                let broken = broken_at(&blocks, bad);
                import_chain_v2_bounded(&store, &blockchain, broken, &partial)
                    .await
                    .unwrap_err();
                let head = store.get_latest_block_number().unwrap() as usize;
                if keeps_chunks {
                    assert!((1..=bad).contains(&head), "{head}");
                    let block = &blocks[head - 1];
                    let engine = store.inline_merkle_v2_head_block().unwrap();
                    assert_eq!(engine, (head as u64, block.hash(), block.header.state_root));
                } else {
                    assert_eq!(head, 0);
                    assert_eq!(store.inline_merkle_v2_head_block().unwrap().0, 0);
                }

                import_chain_v2_bounded(&store, &blockchain, blocks.clone(), &Ok(None))
                    .await
                    .unwrap();
                assert_eq!(store.get_latest_block_number().unwrap(), 100);
            }
        }

        /// A short file that fits into the memory is imported as a whole or not at all.
        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn a_short_chain_that_fits_is_all_or_nothing() {
            let blocks = chain(100).await;
            let dir = tempfile::tempdir().unwrap();
            let (store, blockchain) = open(dir.path(), 1 << 30).await;
            import_chain(&store, &blockchain, broken_at(&blocks, 90))
                .await
                .unwrap_err();
            assert_eq!(store.get_latest_block_number().unwrap(), 0);
            import_chain(&store, &blockchain, blocks).await.unwrap();
            assert_eq!(store.get_latest_block_number().unwrap(), 100);
        }
    }

    #[test]
    fn partial_import_setting() {
        let read = |value: &str| partial_import(Some(value.into()));
        assert_eq!(partial_import(None), Ok(None));
        assert_eq!(read(""), Ok(None));
        assert_eq!(read(" "), Ok(None));
        assert_eq!(read("1"), Ok(Some(true)));
        assert_eq!(read(" 1 "), Ok(Some(true)));
        assert_eq!(read("0"), Ok(Some(false)));
        assert_eq!(read("0\n"), Ok(Some(false)));
        assert!(read("yes").unwrap_err().contains("yes"));
    }

    /// Numbered chain files import in numeric order whether or not their names are
    /// zero-padded, ahead of any other files.
    #[test]
    fn chain_files_sort_by_number_then_name() {
        let mut files = ["b.rlp", "10.rlp", "a.rlp", "2.rlp", "0001.rlp"].map(PathBuf::from);
        files.sort_by_cached_key(|path| chain_file_sort_key(path));
        assert_eq!(
            files,
            ["0001.rlp", "2.rlp", "10.rlp", "a.rlp", "b.rlp"].map(PathBuf::from)
        );
    }

    #[cfg(feature = "ethrexdb")]
    mod rejected_block {
        use super::*;
        use ethrex_blockchain::payload::{BuildPayloadArgs, create_payload};
        use ethrex_common::{H160, H256};
        use ethrex_storage::{EngineType, backend::ethrexdb_hybrid::EthrexDbHybridBackend};
        use std::sync::Arc;

        const CHAIN: usize = 60;

        fn genesis() -> Genesis {
            Genesis::try_from(Path::new(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../../fixtures/genesis/execution-api.json"
            )))
            .unwrap()
        }

        /// A store whose unsealed blocks may take `overlay_budget` bytes.
        async fn open(dir: &Path, overlay_budget: usize) -> Store {
            let backend =
                EthrexDbHybridBackend::open_with_unsealed_limits_for_test(dir, 256, overlay_budget)
                    .unwrap();
            let mut store = Store::from_backend_for_test(Arc::new(backend), dir).unwrap();
            store.add_initial_state(genesis()).await.unwrap();
            store
        }

        /// `length` empty blocks on the genesis block.
        async fn chain(length: usize) -> Vec<Block> {
            let mut store = Store::new("chain", EngineType::InMemory).unwrap();
            store.add_initial_state(genesis()).await.unwrap();
            let blockchain = Blockchain::default_with_store(store.clone());
            let mut parent = store.get_block_header(0).unwrap().unwrap();
            let mut blocks = Vec::new();
            for _ in 0..length {
                let args = BuildPayloadArgs {
                    parent: parent.hash(),
                    timestamp: parent.timestamp + 12,
                    fee_recipient: H160::zero(),
                    random: H256::zero(),
                    withdrawals: Some(Vec::new()),
                    beacon_root: Some(H256::zero()),
                    slot_number: None,
                    version: 1,
                    elasticity_multiplier: 2,
                    gas_ceil: parent.gas_limit,
                };
                let payload = create_payload(&args, &store, Default::default()).unwrap();
                let block = blockchain.build_payload(payload).unwrap().payload;
                blockchain.add_block(block.clone()).unwrap();
                parent = block.header.clone();
                blocks.push(block);
            }
            blocks
        }

        fn with_bad_body(block: &Block) -> Block {
            let mut header = block.header.clone();
            header.hash = Default::default();
            header.transactions_root = H256::repeat_byte(0xcd);
            Block::new(header, block.body.clone())
        }

        fn durable(store: &Store) -> u64 {
            store
                .inline_merkle_v2_durable_head_block()
                .map_or(0, |head| head.0)
        }

        /// A file with a rejected block SHALL NOT seal canonical blocks to make room for the
        /// blocks ahead of it, and the corrected file SHALL import, sealing what it needs.
        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn a_file_with_a_rejected_block_seals_nothing() {
            let blocks = chain(CHAIN).await;
            // The smallest budget that holds a dozen blocks, and how many it holds.
            let mut found = None;
            for shift in 10..24 {
                let dir = tempfile::tempdir().unwrap();
                let store = open(dir.path(), 1 << shift).await;
                let blockchain = Blockchain::default_with_store(store.clone());
                let mut fits = 0;
                for block in &blocks {
                    let added = import_chain(&store, &blockchain, vec![block.clone()]).await;
                    if added.is_err() || durable(&store) > 0 {
                        break;
                    }
                    fits += 1;
                }
                if (12..CHAIN - 8).contains(&fits) {
                    found = Some((1 << shift, fits));
                    break;
                }
            }
            let (budget, fits) = found.expect("a budget that some of the blocks use up");

            let dir = tempfile::tempdir().unwrap();
            let store = open(dir.path(), budget).await;
            let blockchain = Blockchain::default_with_store(store.clone());
            let (canonical, file) = blocks[..fits + 3].split_at(fits - 1);
            // Checkpoints asked for from here on wait until the file has failed.
            let worker = store
                .pause_inline_merkle_v2_checkpoint_thread_for_test()
                .await
                .unwrap();
            for block in canonical {
                import_chain(&store, &blockchain, vec![block.clone()])
                    .await
                    .unwrap();
            }
            assert_eq!(durable(&store), 0);

            let mut failing = file.to_vec();
            *failing.last_mut().unwrap() = with_bad_body(file.last().unwrap());
            let err = import_chain(&store, &blockchain, failing)
                .await
                .unwrap_err();
            assert!(matches!(err, ChainError::InvalidBlock(_)), "{err:?}");
            drop(worker);
            assert_eq!(
                store.wait_for_inline_merkle_v2_checkpoints_for_test().await,
                None
            );
            assert_eq!(durable(&store), 0, "the failing file sealed blocks");
            let head = canonical.last().unwrap();
            assert_eq!(store.get_latest_block_number().unwrap(), head.header.number);
            assert_eq!(
                store.inline_merkle_v2_head_block().unwrap().1,
                head.hash(),
                "the state is back at the head"
            );

            import_chain(&store, &blockchain, file.to_vec())
                .await
                .unwrap();
            assert!(
                durable(&store) > 0,
                "the file needs more room than there was"
            );
            assert_eq!(
                store.get_latest_block_number().unwrap(),
                file.last().unwrap().header.number
            );
        }

        /// The corrected version of a file with a rejected block SHALL import on top of the
        /// blocks that were kept. For an L2, which keeps none, see `l2::p2p_block_import`.
        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn a_corrected_file_imports_after_the_one_with_a_rejected_block() {
            let blocks = chain(2).await;
            let dir = tempfile::tempdir().unwrap();
            let store = open(dir.path(), 1 << 30).await;
            let blockchain = Blockchain::default_with_store(store.clone());

            let failing = vec![blocks[0].clone(), with_bad_body(&blocks[1])];
            let err = import_chain(&store, &blockchain, failing)
                .await
                .unwrap_err();
            assert!(matches!(err, ChainError::InvalidBlock(_)), "{err:?}");
            assert_eq!(store.get_latest_block_number().unwrap(), 0);
            let kept = store.get_block_number(blocks[0].hash()).await.unwrap();
            assert_eq!(kept, Some(1));

            import_chain(&store, &blockchain, blocks).await.unwrap();
            assert_eq!(store.get_latest_block_number().unwrap(), 2);
        }
    }

    /// `--http.addr` must default to `127.0.0.1` so a fresh install on a public
    /// host is not exposed to the open internet.
    #[test]
    fn http_addr_defaults_to_loopback() {
        let cli = CLI::parse_from(["ethrex"]);
        assert_eq!(cli.opts.http_addr, "127.0.0.1");
    }

    /// `--ws.addr`/`--ws.port` inherit the HTTP address/port when unset, so an enabled
    /// WebSocket defaults to a single listener on the (loopback) HTTP endpoint — matching
    /// geth/reth/nethermind and keeping WS off public interfaces by default.
    #[test]
    fn ws_defaults_to_http_endpoint() {
        let cli = CLI::parse_from(["ethrex", "--ws.enabled"]);
        assert!(cli.opts.ws_addr.is_none());
        assert!(cli.opts.ws_port.is_none());
        let http = crate::initializers::get_http_socket_addr(&cli.opts);
        let ws = crate::initializers::get_ws_socket_addr(&cli.opts);
        assert!(
            ws.ip().is_loopback(),
            "WS must default to loopback like HTTP"
        );
        assert_eq!(
            ws, http,
            "WS must share the HTTP endpoint by default (single listener)"
        );
    }

    /// `--rpc.gascap` defaults to geth's 50M and accepts 0 to disable the cap.
    #[test]
    fn rpc_gascap_defaults_to_50m_and_accepts_zero() {
        let cli = CLI::parse_from(["ethrex"]);
        assert_eq!(cli.opts.rpc_gas_cap, 50_000_000);
        let cli = CLI::parse_from(["ethrex", "--rpc.gascap", "0"]);
        assert_eq!(cli.opts.rpc_gas_cap, 0);
    }

    /// `--http.api` must default to `eth,net,web3`. Operators have to opt in
    /// explicitly to expose `admin`, `debug` or `txpool`.
    #[test]
    fn http_api_defaults_to_safe_namespaces() {
        let cli = CLI::parse_from(["ethrex"]);
        assert_eq!(
            cli.opts.http_api,
            vec![RpcNamespace::Eth, RpcNamespace::Net, RpcNamespace::Web3]
        );
    }

    #[test]
    fn http_api_parses_comma_separated_values() {
        let cli = CLI::parse_from(["ethrex", "--http.api", "eth,debug,admin"]);
        assert_eq!(
            cli.opts.http_api,
            vec![RpcNamespace::Eth, RpcNamespace::Debug, RpcNamespace::Admin]
        );
    }

    #[cfg(feature = "quote")]
    #[test]
    fn quote_pairs_parse_and_reject_bad_input() {
        use ethrex_common::Address;
        let (a, b) = (Address::repeat_byte(0x11), Address::repeat_byte(0x22));
        assert!(CLI::parse_from(["ethrex"]).opts.quote_pairs.is_empty());
        let pairs = format!("{a:#x}/{b:#x},{b:#x}/{a:#x}");
        let cli = CLI::parse_from(["ethrex", "--quote.pairs", &pairs]);
        assert_eq!(cli.opts.quote_pairs, vec![(a, b), (b, a)]);
        for bad in [
            format!("{a:#x}"),
            format!("{a:#x}/{a:#x}"),
            "x/y".to_string(),
        ] {
            assert!(CLI::try_parse_from(["ethrex", "--quote.pairs", &bad]).is_err());
        }
        let any = CLI::parse_from(["ethrex", "--quote.any", "--quote.pairs", &pairs]);
        assert!(any.opts.quote_any && !cli.opts.quote_any);
        // Makers need one of the two.
        let makers = ["ethrex", "--quote.makers", "http://localhost"];
        assert!(CLI::try_parse_from(makers).is_err());
        assert!(CLI::try_parse_from(makers.into_iter().chain(["--quote.any"])).is_ok());
    }

    #[test]
    fn http_api_parses_testing_namespace() {
        let cli = CLI::parse_from(["ethrex", "--http.api", "eth,testing"]);
        assert_eq!(
            cli.opts.http_api,
            vec![RpcNamespace::Eth, RpcNamespace::Testing]
        );
    }

    #[test]
    fn http_api_rejects_engine_namespace() {
        let result = CLI::try_parse_from(["ethrex", "--http.api", "eth,engine"]);
        assert!(result.is_err(), "engine must not be allowed on --http.api");
    }

    #[test]
    fn http_api_rejects_unknown_namespace() {
        let result = CLI::try_parse_from(["ethrex", "--http.api", "eth,bogus"]);
        assert!(result.is_err());
    }

    #[test]
    fn log_query_limit_flags_default_parse_and_reject_an_empty_budget() {
        let opts = CLI::parse_from(["ethrex"]).opts;
        assert_eq!(
            (
                opts.rpc_max_blocks_per_filter,
                opts.rpc_max_logs_per_response,
                opts.rpc_max_log_query_work,
                opts.rpc_log_query_work_budget,
            ),
            (
                ethrex_rpc::DEFAULT_MAX_BLOCKS_PER_FILTER,
                ethrex_rpc::DEFAULT_MAX_LOGS_PER_RESPONSE,
                ethrex_rpc::DEFAULT_MAX_LOG_QUERY_WORK,
                ethrex_rpc::DEFAULT_LOG_QUERY_WORK_BUDGET,
            )
        );

        // Zero lifts each of the three limits.
        let opts = CLI::parse_from([
            "ethrex",
            "--rpc.max-blocks-per-filter",
            "0",
            "--rpc.max-logs-per-response",
            "0",
            "--rpc.max-log-query-work",
            "0",
            "--rpc.log-query-work-budget",
            "5",
        ])
        .opts;
        assert_eq!(
            (
                opts.rpc_max_blocks_per_filter,
                opts.rpc_max_logs_per_response,
                opts.rpc_max_log_query_work,
                opts.rpc_log_query_work_budget,
            ),
            (0, 0, 0, 5)
        );

        for arg in ["0", "-1", "bogus"] {
            let result = CLI::try_parse_from(["ethrex", "--rpc.log-query-work-budget", arg]);
            assert!(result.is_err(), "{arg:?} must be rejected");
        }
    }

    #[test]
    fn authrpc_max_inflight_body_size_defaults_and_rejects_less_than_one_body() {
        let cli = CLI::parse_from(["ethrex"]);
        assert_eq!(
            cli.opts.authrpc_max_inflight_body_size,
            ethrex_rpc::DEFAULT_AUTHRPC_MAX_INFLIGHT_BODY_SIZE as u64
        );
        let one_body = ethrex_rpc::AUTHRPC_MAX_BODY_SIZE.to_string();
        let cli = CLI::parse_from(["ethrex", "--authrpc.max-inflight-body-size", &one_body]);
        assert_eq!(
            cli.opts.authrpc_max_inflight_body_size,
            ethrex_rpc::AUTHRPC_MAX_BODY_SIZE as u64
        );
        let just_under = (ethrex_rpc::AUTHRPC_MAX_BODY_SIZE - 1).to_string();
        for arg in ["0", "1048576", &just_under, "-1", "bogus"] {
            let result = CLI::try_parse_from(["ethrex", "--authrpc.max-inflight-body-size", arg]);
            assert!(result.is_err(), "{arg:?} must be rejected");
        }
    }

    #[test]
    fn snap_version_defaults_to_auto() {
        let cli = CLI::parse_from(["ethrex"]);
        assert_eq!(cli.opts.snap_version, SnapVersion::Auto);
    }

    #[test]
    fn snap_version_parses_its_values_and_rejects_others() {
        for (arg, expected) in [
            ("auto", SnapVersion::Auto),
            ("1", SnapVersion::V1),
            ("2", SnapVersion::V2),
        ] {
            let cli = CLI::parse_from(["ethrex", "--snap-version", arg]);
            assert_eq!(cli.opts.snap_version, expected, "for --snap-version {arg}");
        }
        for arg in ["0", "3", "snap2", ""] {
            let result = CLI::try_parse_from(["ethrex", "--snap-version", arg]);
            assert!(result.is_err(), "{arg:?} must be rejected");
        }
    }

    #[test]
    fn history_chain_defaults_to_off() {
        let cli = CLI::parse_from(["ethrex"]);
        assert_eq!(cli.opts.history_chain, HistoryChain::Off);
    }

    #[test]
    fn history_chain_parses_keywords() {
        for (arg, expected) in [
            ("off", HistoryChain::Off),
            ("postmerge", HistoryChain::PostMerge),
            ("all", HistoryChain::All),
        ] {
            let cli = CLI::parse_from(["ethrex", "--history.chain", arg]);
            assert_eq!(
                cli.opts.history_chain, expected,
                "for --history.chain {arg}"
            );
        }
    }

    /// Operators who want only a recent slice of history pass an explicit floor
    /// block instead of `postmerge`/`all`.
    #[test]
    fn history_chain_parses_a_floor_block_number() {
        let cli = CLI::parse_from(["ethrex", "--history.chain", "22000000"]);
        assert_eq!(cli.opts.history_chain, HistoryChain::Block(22_000_000));
    }

    #[test]
    fn history_chain_rejects_invalid_values() {
        for arg in ["bogus", "-1", "22_000_000", "1.5", ""] {
            let result = CLI::try_parse_from(["ethrex", "--history.chain", arg]);
            assert!(result.is_err(), "--history.chain {arg:?} must be rejected");
        }
    }

    /// Flags hardcoded by external launchers (kurtosis ethereum-package, docker
    /// compose, etc.) must be overridable from `el_extra_params`. Without
    /// `overrides_with`, clap errors on a duplicate scalar flag and the node
    /// fails to start.
    #[test]
    fn scalar_launch_flags_allow_last_wins_override() {
        let cli = CLI::parse_from([
            "ethrex",
            "--syncmode=full",
            "--syncmode=snap",
            "--log.level=debug",
            "--log.level=trace",
            "--http.addr=0.0.0.0",
            "--http.addr=127.0.0.2",
            "--http.port=8545",
            "--http.port=9000",
            "--authrpc.addr=0.0.0.0",
            "--authrpc.addr=127.0.0.3",
            "--authrpc.port=8551",
            "--authrpc.port=9551",
            "--authrpc.jwtsecret=a.hex",
            "--authrpc.jwtsecret=b.hex",
            "--p2p.port=30303",
            "--p2p.port=30304",
            "--discovery.port=30303",
            "--discovery.port=30305",
            "--metrics.addr=0.0.0.0",
            "--metrics.addr=127.0.0.4",
            "--metrics.port=9090",
            "--metrics.port=9091",
            "--builder.gas-limit=30000000",
            "--builder.gas-limit=45000000",
        ]);
        assert!(matches!(cli.opts.syncmode, SyncMode::Snap));
        assert_eq!(cli.opts.log_level, Level::TRACE);
        assert_eq!(cli.opts.http_addr, "127.0.0.2");
        assert_eq!(cli.opts.http_port, "9000");
        assert_eq!(cli.opts.authrpc_addr, "127.0.0.3");
        assert_eq!(cli.opts.authrpc_port, "9551");
        assert_eq!(cli.opts.authrpc_jwtsecret, "b.hex");
        assert_eq!(cli.opts.p2p_port, "30304");
        assert_eq!(cli.opts.discovery_port, "30305");
        assert_eq!(cli.opts.metrics_addr, "127.0.0.4");
        assert_eq!(cli.opts.metrics_port, "9091");
        assert_eq!(cli.opts.gas_limit, 45000000);
    }

    /// `--http.api` should accumulate across repeated invocations (union) so
    /// operators can extend whatever a launcher passed without restating it.
    #[test]
    fn http_api_repeated_flags_accumulate() {
        let cli = CLI::parse_from([
            "ethrex",
            "--http.api=eth,net,web3",
            "--http.api=debug,admin",
        ]);
        assert_eq!(
            cli.opts.http_api,
            vec![
                RpcNamespace::Eth,
                RpcNamespace::Net,
                RpcNamespace::Web3,
                RpcNamespace::Debug,
                RpcNamespace::Admin,
            ]
        );
    }

    #[test]
    fn resolve_export_output_target_rejects_trailing_dot_and_preserves_symlink_parent() {
        let tmp = tempfile::tempdir().unwrap();
        let existing = tmp.path().join("existing.rlp");
        std::fs::write(&existing, b"keep").unwrap();

        assert!(
            resolve_export_output_target(&existing.join(".")).is_err(),
            "existing-file/. must be rejected before Path::components() strips trailing '.'"
        );
        assert!(
            resolve_export_output_target(&existing.join("..")).is_err(),
            "existing-file/.. must be rejected"
        );
        assert!(
            resolve_export_output_target(Path::new(&format!("{}/", existing.display()))).is_err(),
            "trailing slash must be rejected"
        );
        assert!(resolve_export_output_target(Path::new(".")).is_err());
        assert!(resolve_export_output_target(Path::new("..")).is_err());

        #[cfg(unix)]
        {
            let real_parent = tmp.path().join("real_parent");
            let real_sub = real_parent.join("sub");
            std::fs::create_dir_all(&real_sub).unwrap();
            let link_dir = tmp.path().join("link_to_sub");
            std::os::unix::fs::symlink(&real_sub, &link_dir).unwrap();

            let resolved =
                resolve_export_output_target(&link_dir.join("..").join("out.rlp")).unwrap();
            assert_eq!(
                resolved,
                std::fs::canonicalize(&real_parent).unwrap().join("out.rlp"),
                "symlink/../leaf must resolve through symlink target parent, not lexical collapse"
            );

            // Verify `validate_export_output_path` rejects reserved nested datadir directories
            // (including `chain_history/` direct and symlinked aliases) as well as root artifacts
            // and external CodeSlab paths, while allowing an ordinary external export file.
            let dd = tmp.path().join("datadir");
            std::fs::create_dir_all(&dd).unwrap();
            let history = ethrex_storage::backend::pure_rust_history::EthrexDbChainHistory::open(
                &dd,
                4 * 1024 * 1024,
            )
            .unwrap();
            drop(history);
            let ch_dir = dd.join(ethrex_storage::CHAIN_HISTORY_SUBDIR);
            let ch_sub = ch_dir.join("nested");
            std::fs::create_dir_all(&ch_sub).unwrap();
            let ch_alias = tmp.path().join("alias_to_chain_history");
            std::os::unix::fs::symlink(&ch_dir, &ch_alias).unwrap();
            let cfg = ethrex_storage::EthrexDbConfig::default();

            assert!(
                validate_export_output_path(&ch_dir.join("manifest.bin"), &dd, &cfg, &[]).is_err(),
                "direct target inside chain_history/ must be rejected"
            );
            assert!(
                validate_export_output_path(&ch_sub.join("out.rlp"), &dd, &cfg, &[]).is_err(),
                "deeply nested target inside chain_history/ must be rejected"
            );
            assert!(
                validate_export_output_path(&ch_alias.join("manifest.bin"), &dd, &cfg, &[])
                    .is_err(),
                "aliased target inside chain_history/ must be rejected"
            );
            assert!(
                validate_export_output_path(&dd.join("ethrexdb.dat"), &dd, &cfg, &[]).is_err(),
                "reserved root datadir artifact must be rejected"
            );
            std::fs::remove_dir(&ch_sub).unwrap();
            assert!(
                validate_export_output_path(&tmp.path().join("safe_export.rlp"), &dd, &cfg, &[])
                    .is_ok(),
                "ordinary external export file must be allowed"
            );
        }
    }

    #[cfg(feature = "l2")]
    #[test]
    fn l2_nested_and_root_cli_options_survive_from_matches_with_config() {
        let mut nested_args = vec![
            "ethrex",
            "l2",
            "--http.port",
            "18545",
            "--datadir",
            "/tmp/l2-parse-test",
            "--storage-backend",
            "ethrexdb-pure",
        ];
        nested_args.extend_from_slice(REQUIRED_L2_ARGS);
        let matches = CLI::command().try_get_matches_from(nested_args).unwrap();
        let (cli, _) = CLI::from_matches_with_config(&matches).unwrap();
        let Some(Subcommand::L2(l2_cmd)) = cli.command else {
            panic!("expected L2 subcommand");
        };
        let l2_opts = l2_cmd
            .opts
            .expect("nested L2 options must not be discarded by Clap 4.6 flatten Option");
        assert_eq!(l2_opts.node_opts.http_port, "18545");
        assert_eq!(
            l2_opts.node_opts.datadir,
            PathBuf::from("/tmp/l2-parse-test")
        );
        assert_eq!(
            l2_opts.node_opts.storage_backend,
            Some(StorageBackendArg::EthrexdbPure)
        );

        let mut root_args = vec![
            "ethrex",
            "--datadir",
            "/tmp/l2-root-datadir-test",
            "--storage-backend",
            "ethrexdb-pure",
            "l2",
            "--http.port",
            "18546",
        ];
        root_args.extend_from_slice(REQUIRED_L2_ARGS);
        let root_override_matches = CLI::command().try_get_matches_from(root_args).unwrap();
        let (root_cli, _) = CLI::from_matches_with_config(&root_override_matches).unwrap();
        let Some(Subcommand::L2(root_l2)) = root_cli.command else {
            panic!("expected L2 subcommand");
        };
        let root_l2_opts = root_l2.opts.expect("L2 opts populated on root override");
        assert_eq!(root_l2_opts.node_opts.http_port, "18546");
        assert_eq!(
            root_l2_opts.node_opts.datadir,
            PathBuf::from("/tmp/l2-root-datadir-test")
        );
        assert_eq!(
            root_l2_opts.node_opts.storage_backend,
            Some(StorageBackendArg::EthrexdbPure)
        );
    }

    /// What the CLI wants to be told for an L2.
    #[cfg(feature = "l2")]
    const REQUIRED_L2_ARGS: &[&str] = &[
        "--l1.bridge-address",
        "0x0000000000000000000000000000000000000001",
        "--l1.on-chain-proposer-address",
        "0x0000000000000000000000000000000000000002",
        "--block-producer.coinbase-address",
        "0x0000000000000000000000000000000000000003",
        "--committer.l1-private-key",
        "0x0000000000000000000000000000000000000000000000000000000000000001",
        "--proof-coordinator.l1-private-key",
        "0x0000000000000000000000000000000000000000000000000000000000000002",
    ];

    /// Dev mode of an L2 deletes databases, so this has to fail before, wherever the option stands.
    #[cfg(feature = "l2")]
    #[tokio::test]
    async fn an_l2_refuses_to_verify_a_database() {
        for args in [
            ["ethrex", "--verify-database", "l2"],
            ["ethrex", "l2", "--verify-database"],
        ] {
            let args = args.iter().chain(REQUIRED_L2_ARGS);
            let matches = CLI::command().try_get_matches_from(args).unwrap();
            let (cli, _) = CLI::from_matches_with_config(&matches).unwrap();
            let result = cli.command.unwrap().run(&cli.opts).await;
            let error = result.unwrap_err().to_string();
            assert!(error.contains("--verify-database is for L1"), "{error}");
        }
    }
}
