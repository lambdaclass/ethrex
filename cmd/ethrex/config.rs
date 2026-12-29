//! Typed TOML configuration file (`ethrex.toml`) loaded via `--config <PATH>`.
//!
//! # Precedence
//!
//! Configuration values are resolved with strict precedence (highest to lowest):
//! 1. Explicit CLI flags (`--http.port 9000`, etc.)
//! 2. Explicit `ETHREX_*` / runtime environment variables (`ETHREX_HTTP_PORT`, `RAYON_NUM_THREADS`, `TOKIO_WORKER_THREADS`, etc.)
//! 3. Values from the `--config <PATH>` TOML file
//! 4. Typed defaults
//!
//! Every section uses `#[serde(deny_unknown_fields)]` so typos or obsolete keys fail fast at startup.

use std::{
    ffi::OsString,
    fmt::Write as _,
    path::{Path, PathBuf},
    str::FromStr,
    sync::Once,
};

use clap::{ArgMatches, parser::ValueSource};
use ethrex_config::networks::Network;
use ethrex_p2p::{
    sync::{HistoryChain, SnapVersion, SyncMode},
    types::Node,
};
use eyre::{Context, bail};
use serde::{Deserialize, Serialize};
use tracing::Level;

use crate::{
    cli::{LogColor, Options, StorageBackendArg},
    utils,
};

/// Top-level typed configuration loaded from `ethrex.toml`.
#[derive(Debug, Default, Clone, Deserialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct EthrexConfig {
    pub node: NodeConfig,
    pub mempool: MempoolConfig,
    pub storage: StorageConfig,
    pub sync: SyncConfig,
    pub p2p: P2pConfig,
    pub rpc: RpcConfig,
    pub metrics: MetricsConfig,
    pub stream: StreamConfig,
    pub builder: BuilderConfig,
    pub runtime: RuntimeConfig,
}

#[derive(Debug, Default, Clone, Deserialize, PartialEq, Eq)]
#[serde(default, deny_unknown_fields)]
pub struct NodeConfig {
    /// Network name (`mainnet`, `sepolia`, `hoodi`, `plataberget`) or path to a genesis JSON file.
    pub network: Option<String>,
    /// Base data directory (or `"memory"` for an in-memory store).
    pub datadir: Option<PathBuf>,
    /// Run in local dev mode (requires the `dev` Cargo feature).
    pub dev: Option<bool>,
    /// Log verbosity (`error`, `warn`, `info`, `debug`, `trace`).
    pub log_level: Option<String>,
    /// Log ANSI color mode (`auto`, `always`, `never`).
    pub log_color: Option<String>,
    /// Optional directory for persistent log files.
    pub log_dir: Option<PathBuf>,
    /// Skip automatic migration of legacy unsuffixed datadirs.
    pub no_migrate: Option<bool>,
    /// Skip recomputing the genesis state root on an existing datadir.
    pub skip_genesis_validation: Option<bool>,
    /// Verify a database that was synced before ethrex did this by itself.
    pub verify_database: Option<bool>,
    /// Precompute execution witnesses upon `engine_newPayload`.
    pub precompute_witnesses: Option<bool>,
    /// Optional cap on maximum reorg depth (`0` disables deep reorgs).
    pub max_reorg_depth: Option<u64>,
    /// Disable the per-block precompile result cache (benchmarking only).
    pub no_precompile_cache: Option<bool>,
    /// Disable BAL-driven parallel execution on Amsterdam+ blocks.
    pub no_bal_parallel_exec: Option<bool>,
    /// Disable BAL-driven state prefetching on Amsterdam+ blocks.
    pub no_bal_prefetch: Option<bool>,
    /// Disable BAL-driven optimistic parallel trie merkleization on Amsterdam+ blocks.
    pub no_bal_parallel_trie: Option<bool>,
}

#[derive(Debug, Default, Clone, Deserialize, PartialEq, Eq)]
#[serde(default, deny_unknown_fields)]
pub struct MempoolConfig {
    /// Maximum number of transactions held in the mempool.
    pub max_size: Option<usize>,
    /// Minimum priority fee cap (wei) required for mempool admission.
    pub min_tip: Option<u64>,
    /// Keep RPC-submitted transactions private (do not broadcast to peers).
    pub private: Option<bool>,
    /// Minimum fee bump percent required to replace a non-blob transaction.
    pub price_bump: Option<u64>,
    /// Minimum fee bump percent required to replace an EIP-4844 blob transaction.
    pub blob_price_bump: Option<u64>,
    /// Mempool occupancy percentage (`0..=100`) above which nonce-gapped txs are rejected.
    pub gap_admit_occupancy_threshold: Option<u8>,
    /// Maximum queued (nonce-gapped) transactions per sender account.
    pub max_queued_txs_per_account: Option<usize>,
}

#[derive(Debug, Default, Clone, Deserialize, PartialEq, Eq)]
#[serde(default, deny_unknown_fields)]
pub struct StorageConfig {
    /// Storage backend engine (`"ethrexdb-pure"` or its alias `"ethrexdb"`).
    pub backend: Option<String>,
    /// Chain history cache size in bytes.
    pub history_cache_size: Option<usize>,
    /// In-memory contract bytecode cache budget in bytes.
    pub code_cache_size: Option<u64>,
    /// EthrexDB-specific storage tuning (`[storage.ethrexdb]`).
    /// Explicit `ETHREXDB_*` / `ETHREX_IRA_ARENA` environment variables override these values.
    pub ethrexdb: EthrexDbTomlConfig,
    /// Fleet storage self-healing policy (`[storage.self_heal]`).
    /// Explicit `ETHREX_AUTO_RESET_*` / `ETHREX_MAX_BOOT_FAILURES` / `ETHREX_DATA_EPOCH`
    /// environment variables override these values.
    pub self_heal: SelfHealConfig,
}

/// Typed `[storage.ethrexdb]` configuration section in `ethrex.toml`.
#[derive(Debug, Default, Clone, Deserialize, PartialEq, Eq)]
#[serde(default, deny_unknown_fields)]
pub struct EthrexDbTomlConfig {
    /// EthrexDB page cache size in bytes (`ETHREXDB_CACHE_BYTES`).
    pub cache_bytes: Option<usize>,
    /// `io_uring` worker thread count (`1..=128`, `ETHREXDB_WORKERS`).
    pub workers: Option<usize>,
    /// Explicit I/O backend (`"posix"`, `"uring-buffered"`, or `"uring-direct"`; `ETHREXDB_IO_BACKEND`).
    pub io_backend: Option<String>,
    /// Request `O_DIRECT` `io_uring` (`ETHREXDB_DIRECT_IO`).
    pub direct_io: Option<bool>,
    /// Enable/disable the EthrexDB bytecode slab (`ETHREXDB_CODE_SLAB`).
    pub code_slab: Option<bool>,
    /// External bytecode slab file path (`ETHREXDB_CODE_SLAB_PATH`).
    pub code_slab_path: Option<PathBuf>,
    /// Enable/disable the 1-hop `.lidx` leaf directory sidecar (`ETHREXDB_LIDX`).
    pub lidx: Option<bool>,
    /// Enable/disable background `.sflt` Ribbon filter auto-build (`ETHREXDB_AUTO_SFLT`).
    pub auto_sflt: Option<bool>,
    /// Custom `.sflt` storage slot filter sidecar path (`ETHREXDB_SFLT_PATH`).
    pub sflt_path: Option<PathBuf>,
    /// Pin the base snapshot in memory (`ETHREXDB_PIN_BASE_SNAPSHOT`).
    pub pin_base_snapshot: Option<bool>,
    /// Flat state cache budget in MiB (`0..=1_048_576`, `ETHREXDB_FLAT_CACHE_MIB`).
    pub flat_cache_mib: Option<usize>,
    /// Enable tight streaming flush threshold in LEVM (`ETHREXDB_TIGHT_STREAM`).
    pub tight_stream: Option<bool>,
    /// Enable/disable the Ira shared read arena (`ETHREX_IRA_ARENA`).
    pub ira_arena: Option<bool>,
}

/// Typed `[storage.self_heal]` configuration section in `ethrex.toml`.
#[derive(Debug, Default, Clone, Deserialize, PartialEq, Eq)]
#[serde(default, deny_unknown_fields)]
pub struct SelfHealConfig {
    /// Automatically wipe & resync when the datadir backend/epoch mismatches (`ETHREX_AUTO_RESET_ON_MISMATCH`).
    pub auto_reset_on_mismatch: Option<bool>,
    /// Automatically wipe & resync on fatal store corruption at boot (`ETHREX_AUTO_RESET_ON_CORRUPT`).
    pub auto_reset_on_corrupt: Option<bool>,
    /// Maximum consecutive boot failures before the crash-loop circuit breaker trips (`>= 1`, `ETHREX_MAX_BOOT_FAILURES`).
    pub max_boot_failures: Option<u32>,
    /// Operator storage data epoch tag (`ETHREX_DATA_EPOCH`).
    pub data_epoch: Option<String>,
}

/// Typed value for `sync.history_chain`: accepts `"off"`, `"postmerge"`, `"all"`,
/// a stringified block number (`"22000000"`), or an integer block number (`22000000`).
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[serde(untagged)]
pub enum HistoryChainValue {
    String(String),
    Block(u64),
}

impl HistoryChainValue {
    pub fn parse(&self) -> eyre::Result<HistoryChain> {
        match self {
            Self::String(raw) => utils::parse_history_chain(raw),
            Self::Block(block_num) => Ok(HistoryChain::Block(*block_num)),
        }
    }
}

/// Typed `[sync.snapshot]` configuration section in `ethrex.toml`. See `--snapshot.*`.
#[derive(Debug, Default, Clone, Deserialize, PartialEq, Eq)]
#[serde(default, deny_unknown_fields)]
pub struct SnapshotConfig {
    pub url: Option<String>,
    pub key: Option<String>,
    pub beacon_urls: Option<Vec<String>>,
    pub max_age_hours: Option<u64>,
    pub snap_sync_seconds: Option<u64>,
    /// Never start from a snapshot (`--trustless`).
    pub trustless: Option<bool>,
}

#[derive(Debug, Default, Clone, Deserialize, PartialEq, Eq)]
#[serde(default, deny_unknown_fields)]
pub struct SyncConfig {
    /// Sync mode (`"auto"`, `"snap"`, `"full"` or `"witness"`).
    pub mode: Option<String>,
    /// Trusted source of snapshots for `auto` (`[sync.snapshot]`).
    pub snapshot: SnapshotConfig,
    /// Snap protocol version a snap sync uses for state (`"auto"`, `"1"`, or `"2"`).
    pub snap_version: Option<String>,
    /// Historical chain backfill policy (`"off"`, `"postmerge"`, `"all"`, or block number).
    pub history_chain: Option<HistoryChainValue>,
    /// Blocks of backfilled history to index transactions for (`0` = entire backfilled range).
    pub history_transactions: Option<u64>,
}

#[derive(Debug, Default, Clone, Deserialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct P2pConfig {
    /// Disable P2P networking.
    pub disabled: Option<bool>,
    /// Local bind address for UDP discovery and TCP RLPx.
    pub addr: Option<String>,
    /// External IP address advertised via discovery and ENR.
    pub nat_extip: Option<String>,
    /// TCP port for RLPx P2P traffic.
    pub port: Option<u16>,
    /// UDP port for peer discovery.
    pub discovery_port: Option<u16>,
    /// Enable discv4 peer discovery.
    pub discv4: Option<bool>,
    /// Enable discv5 peer discovery.
    pub discv5: Option<bool>,
    /// List of enode URLs for P2P bootstrap.
    pub bootnodes: Option<Vec<String>>,
    /// Maximum number of connected peers.
    pub target_peers: Option<usize>,
    /// Interval (ms) between batched transaction broadcasts (`>= 1`).
    pub tx_broadcasting_interval_ms: Option<u64>,
    /// Initial interval (ms) between RLPx connection lookup attempts (finite, `> 0.0`).
    pub lookup_interval_ms: Option<f64>,
    /// Enable EIP-8070 PeerDAS blob sampling.
    pub blob_sampling: Option<bool>,
    /// Always act as provider (p=1.0) for EIP-8070 blob transactions.
    pub blob_eager_provider: Option<bool>,
}

#[derive(Debug, Default, Clone, Deserialize, PartialEq, Eq)]
#[serde(default, deny_unknown_fields)]
pub struct RpcConfig {
    /// Listening address for the HTTP JSON-RPC server.
    pub http_addr: Option<String>,
    /// Listening port for the HTTP JSON-RPC server.
    pub http_port: Option<u16>,
    /// JSON-RPC namespaces exposed on HTTP/WS/IPC (e.g. `["eth", "net", "web3"]`).
    pub http_api: Option<Vec<String>>,
    /// Gas cap for simulation RPC calls (`0` disables the cap).
    pub gas_cap: Option<u64>,
    /// Enable the WebSocket JSON-RPC server.
    pub ws_enabled: Option<bool>,
    /// Listening address for WebSocket JSON-RPC (requires `ws_enabled = true`).
    pub ws_addr: Option<String>,
    /// Listening port for WebSocket JSON-RPC (requires `ws_enabled = true`).
    pub ws_port: Option<u16>,
    /// Optional Unix domain socket path for IPC JSON-RPC.
    pub ipc_path: Option<PathBuf>,
    /// Maximum block range for a log query (`0` = no limit).
    pub max_blocks_per_filter: Option<u64>,
    /// Maximum logs returned by a log query (`0` = no limit).
    pub max_logs_per_response: Option<u64>,
    /// Maximum scan work for a single log query (`0` = no limit).
    pub max_log_query_work: Option<u64>,
    /// Total concurrent scan work budget across active log queries (`>= 1`).
    pub log_query_work_budget: Option<u64>,
    /// Listening address for the authenticated Engine API server.
    pub authrpc_addr: Option<String>,
    /// Listening port for the authenticated Engine API server.
    pub authrpc_port: Option<u16>,
    /// Path to the hex-encoded JWT secret for Engine API authentication.
    pub authrpc_jwtsecret: Option<String>,
    /// Maximum concurrent request body bytes held by Auth-RPC (`>= 128 MiB`).
    pub authrpc_max_inflight_body_size: Option<u64>,
}

#[derive(Debug, Default, Clone, Deserialize, PartialEq, Eq)]
#[serde(default, deny_unknown_fields)]
pub struct MetricsConfig {
    /// Enable Prometheus metrics collection and HTTP exposition.
    pub enabled: Option<bool>,
    /// Listening address for the Prometheus metrics server.
    pub addr: Option<String>,
    /// Listening port for the Prometheus metrics server.
    pub port: Option<u16>,
    /// Enable per-read execution profiling metrics (requires `enabled = true`).
    pub profiling: Option<bool>,
}

#[derive(Debug, Default, Clone, Deserialize, PartialEq, Eq)]
#[serde(default, deny_unknown_fields)]
pub struct BuilderConfig {
    /// Block extra data string.
    pub extra_data: Option<String>,
    /// Target block gas limit.
    pub gas_limit: Option<u64>,
    /// Maximum blobs per locally built block (`>= 1`).
    pub max_blobs: Option<u32>,
}

#[derive(Debug, Default, Clone, Deserialize, PartialEq, Eq)]
#[serde(default, deny_unknown_fields)]
pub struct RuntimeConfig {
    /// Global Rayon thread pool size (`>= 1`). Overridden by `RAYON_NUM_THREADS` / `RAYON_RS_NUM_CPUS`.
    pub rayon_threads: Option<usize>,
    /// Tokio multi-thread runtime worker count (`>= 1`). Overridden by `TOKIO_WORKER_THREADS`.
    pub tokio_threads: Option<usize>,
}

#[derive(Debug, Default, Clone, Deserialize, PartialEq, Eq)]
#[serde(default, deny_unknown_fields)]
pub struct StreamConfig {
    /// Enable the out-of-process Ethrex Streams NDJSON Unix domain socket server.
    pub enabled: Option<bool>,
    /// Unix domain socket path (defaults to `<datadir>/ethrex-stream.sock`).
    pub socket: Option<PathBuf>,
    /// Number of recent canonical blocks retained in the replay ring buffer (`1..=4096`).
    pub buffer_blocks: Option<usize>,
    /// Maximum concurrent subscribers (`1..=1024`).
    pub max_subscribers: Option<usize>,
}

/// Ethereum block header extra-data length limit (in bytes).
pub const MAX_EXTRA_DATA_BYTES: usize = 32;
/// Defensible upper bound on configured Rayon/Tokio thread pool sizes.
pub const MAX_RUNTIME_THREADS: usize = 4096;
/// Defensible upper bound on mempool transaction capacity (prevents `max_size * 2` overflow).
pub const MAX_MEMPOOL_SIZE: usize = 10_000_000;
/// Defensible upper bound on EthrexDB `io_uring` worker count.
pub const MAX_ETHREXDB_WORKERS: usize = 128;
/// Defensible upper bound on `storage.ethrexdb.flat_cache_mib` (1 TiB in MiB).
pub const MAX_ETHREXDB_FLAT_CACHE_MIB: usize = 1_048_576;

/// Validated, parsed representation of [`EthrexConfig`] ready to apply to [`Options`].
struct ValidatedConfig {
    network: Option<Network>,
    log_level: Option<Level>,
    log_color: Option<LogColor>,
    storage_backend: Option<StorageBackendArg>,
    ethrexdb: ethrex_storage::EthrexDbConfig,
    self_heal: SelfHealConfig,
    sync_mode: Option<SyncMode>,
    snap_version: Option<SnapVersion>,
    history_chain: Option<HistoryChain>,
    bootnodes: Option<Vec<Node>>,
    http_api: Option<Vec<ethrex_rpc::RpcNamespace>>,
}

impl EthrexConfig {
    /// Reads, parses, and validates an `ethrex.toml` configuration file from disk.
    pub fn from_file(path: &Path) -> eyre::Result<Self> {
        let (config, _) = Self::load_and_validate_file(path)?;
        Ok(config)
    }

    /// Reads, parses, and validates `path` once, returning the parsed config and its validated
    /// sub-values so callers avoid parsing twice.
    pub(crate) fn from_file_and_apply(
        path: &Path,
        opts: &mut Options,
        matches: &ArgMatches,
    ) -> eyre::Result<Self> {
        let (config, validated) = Self::load_and_validate_file(path)?;
        config.apply_validated(validated, opts, matches);
        Ok(config)
    }

    fn load_and_validate_file(path: &Path) -> eyre::Result<(Self, ValidatedConfig)> {
        let raw = std::fs::read_to_string(path)
            .with_context(|| format!("failed to read config file {}", path.display()))?;
        Self::parse_and_validate_str(&raw)
            .with_context(|| format!("invalid configuration in {}", path.display()))
    }

    /// Parses and validates an `ethrex.toml` configuration string.
    pub fn from_toml_str(contents: &str) -> eyre::Result<Self> {
        let (config, _) = Self::parse_and_validate_str(contents)?;
        Ok(config)
    }

    fn parse_and_validate_str(contents: &str) -> eyre::Result<(Self, ValidatedConfig)> {
        // Parse as a raw TOML table first so non-table top-level values (such as positional arrays
        // like `runtime = [8, 4]`, which serde's derived struct deserializer otherwise accepts)
        // are rejected cleanly before typed deserialization.
        let raw_table: toml::Table = toml::from_str(contents).context("failed to parse TOML")?;
        for (key, value) in &raw_table {
            if !value.is_table() {
                bail!("invalid top-level entry `{key}`: expected a TOML table section `[{key}]`");
            }
        }
        // Also enforce table shape for nested `[storage.ethrexdb]` and `[storage.self_heal]`
        // sub-tables so array-shaped entries like `ethrexdb = [...]` cannot populate fields
        // positionally via serde's derived struct deserializer.
        if let Some(toml::Value::Table(storage_tbl)) = raw_table.get("storage") {
            for nested in ["ethrexdb", "self_heal"] {
                if let Some(val) = storage_tbl.get(nested)
                    && !val.is_table()
                {
                    bail!(
                        "invalid nested entry `storage.{nested}`: expected a TOML table section `[storage.{nested}]`"
                    );
                }
            }
        }
        let config: Self = toml::Value::Table(raw_table)
            .try_into()
            .context("failed to parse TOML")?;
        let validated = config.parse_and_validate()?;
        Ok((config, validated))
    }

    /// Validates all configured fields fail-closed before merging with CLI flags.
    pub fn validate(&self) -> eyre::Result<()> {
        let _ = self.parse_and_validate()?;
        Ok(())
    }

    fn parse_and_validate(&self) -> eyre::Result<ValidatedConfig> {
        let network = match self.node.network.as_deref() {
            Some(raw) => {
                let trimmed = raw.trim();
                if trimmed.is_empty() {
                    bail!("invalid config value for `node.network`: must not be empty");
                }
                Some(Network::from(trimmed))
            }
            None => None,
        };

        if let Some(datadir) = &self.node.datadir
            && datadir.as_os_str().is_empty()
        {
            bail!("invalid config value for `node.datadir`: must not be empty");
        }
        if let Some(log_dir) = &self.node.log_dir
            && log_dir.as_os_str().is_empty()
        {
            bail!("invalid config value for `node.log_dir`: must not be empty");
        }

        let log_level = match self.node.log_level.as_deref() {
            Some(raw) => Some(Level::from_str(raw).map_err(|_| {
                eyre::eyre!(
                    "invalid config value for `node.log_level` ({raw:?}): expected one of error, warn, info, debug, trace"
                )
            })?),
            None => None,
        };

        let log_color = match self.node.log_color.as_deref() {
            Some(raw) => Some(
                LogColor::from_str(raw)
                    .map_err(|e| eyre::eyre!("invalid config value for `node.log_color`: {e}"))?,
            ),
            None => None,
        };

        if let Some(max_size) = self.mempool.max_size
            && max_size > MAX_MEMPOOL_SIZE
        {
            bail!(
                "invalid config value for `mempool.max_size`: must be <= {MAX_MEMPOOL_SIZE}, got {max_size}"
            );
        }

        if let Some(threshold) = self.mempool.gap_admit_occupancy_threshold
            && threshold > 100
        {
            bail!(
                "invalid config value for `mempool.gap_admit_occupancy_threshold`: must be in 0..=100, got {threshold}"
            );
        }

        let storage_backend = match self.storage.backend.as_deref() {
            Some("ethrexdb") => Some(StorageBackendArg::Ethrexdb),
            Some("ethrexdb-pure") => Some(StorageBackendArg::EthrexdbPure),
            Some(other) => {
                bail!(
                    "invalid config value for `storage.backend` ({other:?}): expected \"ethrexdb\" or \"ethrexdb-pure\""
                );
            }
            None => None,
        };

        let edb = &self.storage.ethrexdb;
        if let Some(cache_bytes) = edb.cache_bytes
            && cache_bytes == 0
        {
            bail!("invalid config value for `storage.ethrexdb.cache_bytes`: must be >= 1, got 0");
        }
        if let Some(workers) = edb.workers
            && (workers == 0 || workers > MAX_ETHREXDB_WORKERS)
        {
            bail!(
                "invalid config value for `storage.ethrexdb.workers`: must be in 1..={MAX_ETHREXDB_WORKERS}, got {workers}"
            );
        }
        let ethrexdb_io_backend = match edb.io_backend.as_deref() {
            Some(raw) => {
                let trimmed = raw.trim();
                let parsed = if trimmed.eq_ignore_ascii_case("posix") {
                    ethrex_storage::EthrexDbIoBackend::Posix
                } else if trimmed.eq_ignore_ascii_case("uring-buffered") {
                    ethrex_storage::EthrexDbIoBackend::UringBuffered
                } else if trimmed.eq_ignore_ascii_case("uring-direct") {
                    ethrex_storage::EthrexDbIoBackend::UringDirect
                } else {
                    bail!(
                        "invalid config value for `storage.ethrexdb.io_backend` ({raw:?}): expected \"posix\", \"uring-buffered\", or \"uring-direct\""
                    );
                };
                #[cfg(not(target_os = "linux"))]
                if matches!(
                    parsed,
                    ethrex_storage::EthrexDbIoBackend::UringBuffered
                        | ethrex_storage::EthrexDbIoBackend::UringDirect
                ) {
                    bail!(
                        "invalid config value for `storage.ethrexdb.io_backend`: {:?} is only supported on Linux",
                        parsed.as_str()
                    );
                }
                Some(parsed)
            }
            None => None,
        };
        if let Some(direct_io) = edb.direct_io {
            #[cfg(not(target_os = "linux"))]
            if direct_io {
                bail!(
                    "invalid config value for `storage.ethrexdb.direct_io`: direct io_uring is only supported on Linux"
                );
            }
            match (ethrexdb_io_backend, direct_io) {
                (Some(ethrex_storage::EthrexDbIoBackend::Posix), true) => {
                    bail!(
                        "conflicting config values: `storage.ethrexdb.direct_io = true` conflicts with `storage.ethrexdb.io_backend = \"posix\"`"
                    );
                }
                (Some(ethrex_storage::EthrexDbIoBackend::UringBuffered), true) => {
                    bail!(
                        "conflicting config values: `storage.ethrexdb.direct_io = true` conflicts with `storage.ethrexdb.io_backend = \"uring-buffered\"`"
                    );
                }
                (Some(ethrex_storage::EthrexDbIoBackend::UringDirect), false) => {
                    bail!(
                        "conflicting config values: `storage.ethrexdb.direct_io = false` conflicts with `storage.ethrexdb.io_backend = \"uring-direct\"`"
                    );
                }
                _ => {}
            }
        }
        if let Some(path) = &edb.code_slab_path
            && (path.as_os_str().is_empty() || path.to_str().is_some_and(|s| s.trim().is_empty()))
        {
            bail!("invalid config value for `storage.ethrexdb.code_slab_path`: must not be empty");
        }
        if let Some(path) = &edb.sflt_path
            && (path.as_os_str().is_empty() || path.to_str().is_some_and(|s| s.trim().is_empty()))
        {
            bail!("invalid config value for `storage.ethrexdb.sflt_path`: must not be empty");
        }
        if let Some(mib) = edb.flat_cache_mib
            && mib > MAX_ETHREXDB_FLAT_CACHE_MIB
        {
            bail!(
                "invalid config value for `storage.ethrexdb.flat_cache_mib`: must be <= {MAX_ETHREXDB_FLAT_CACHE_MIB}, got {mib}"
            );
        }
        let ethrexdb = ethrex_storage::EthrexDbConfig {
            #[cfg(all(feature = "ethrexdb", target_os = "linux"))]
            follower: None,
            cache_bytes: edb.cache_bytes,
            workers: edb.workers,
            io_backend: ethrexdb_io_backend,
            direct_io: edb.direct_io,
            code_slab: edb.code_slab,
            code_slab_path: edb.code_slab_path.clone(),
            lidx: edb.lidx,
            auto_sflt: edb.auto_sflt,
            sflt_path: edb.sflt_path.clone(),
            pin_base_snapshot: edb.pin_base_snapshot,
            flat_cache_mib: edb.flat_cache_mib,
            tight_stream: edb.tight_stream,
            ira_arena: edb.ira_arena,
        };

        let sh = &self.storage.self_heal;
        if let Some(max_failures) = sh.max_boot_failures
            && max_failures == 0
        {
            bail!(
                "invalid config value for `storage.self_heal.max_boot_failures`: must be >= 1, got 0"
            );
        }
        let trimmed_epoch = match sh.data_epoch.as_deref() {
            Some(raw) => {
                let trimmed = raw.trim();
                if trimmed.is_empty() {
                    bail!(
                        "invalid config value for `storage.self_heal.data_epoch`: must not be empty"
                    );
                }
                Some(trimmed.to_string())
            }
            None => None,
        };
        let self_heal = SelfHealConfig {
            auto_reset_on_mismatch: sh.auto_reset_on_mismatch,
            auto_reset_on_corrupt: sh.auto_reset_on_corrupt,
            max_boot_failures: sh.max_boot_failures,
            data_epoch: trimmed_epoch,
        };

        let sync_mode = match self.sync.mode.as_deref() {
            Some(raw) => Some(
                utils::parse_sync_mode(raw)
                    .map_err(|e| eyre::eyre!("invalid config value for `sync.mode`: {e}"))?,
            ),
            None => None,
        };

        if self.sync.snapshot.max_age_hours == Some(0) {
            bail!("invalid config value for `sync.snapshot.max_age_hours`: must be >= 1, got 0");
        }

        let snap_version =
            match self.sync.snap_version.as_deref() {
                Some(raw) => Some(utils::parse_snap_version(raw).map_err(|e| {
                    eyre::eyre!("invalid config value for `sync.snap_version`: {e}")
                })?),
                None => None,
            };

        let history_chain =
            match &self.sync.history_chain {
                Some(val) => Some(val.parse().map_err(|e| {
                    eyre::eyre!("invalid config value for `sync.history_chain`: {e}")
                })?),
                None => None,
            };

        validate_non_empty_str("p2p.addr", self.p2p.addr.as_deref())?;
        validate_non_empty_str("p2p.nat_extip", self.p2p.nat_extip.as_deref())?;

        let bootnodes = match &self.p2p.bootnodes {
            Some(list) => {
                let mut parsed = Vec::with_capacity(list.len());
                for (idx, raw) in list.iter().enumerate() {
                    let node = Node::from_str(raw).map_err(|e| {
                        eyre::eyre!(
                            "invalid config value for `p2p.bootnodes[{idx}]` ({raw:?}): {e}"
                        )
                    })?;
                    parsed.push(node);
                }
                Some(parsed)
            }
            None => None,
        };

        if let Some(ms) = self.p2p.tx_broadcasting_interval_ms
            && ms == 0
        {
            bail!(
                "invalid config value for `p2p.tx_broadcasting_interval_ms`: must be >= 1, got 0"
            );
        }
        if let Some(ms) = self.p2p.lookup_interval_ms
            && (!ms.is_finite() || ms <= 0.0)
        {
            bail!(
                "invalid config value for `p2p.lookup_interval_ms`: must be finite and > 0, got {ms}"
            );
        }

        validate_non_empty_str("rpc.http_addr", self.rpc.http_addr.as_deref())?;
        validate_non_empty_str("rpc.ws_addr", self.rpc.ws_addr.as_deref())?;
        validate_non_empty_str("rpc.authrpc_addr", self.rpc.authrpc_addr.as_deref())?;
        validate_non_empty_str(
            "rpc.authrpc_jwtsecret",
            self.rpc.authrpc_jwtsecret.as_deref(),
        )?;
        if let Some(ipc_path) = &self.rpc.ipc_path
            && ipc_path.as_os_str().is_empty()
        {
            bail!("invalid config value for `rpc.ipc_path`: must not be empty");
        }

        let http_api = match &self.rpc.http_api {
            Some(list) => {
                if list.is_empty() {
                    bail!(
                        "invalid config value for `rpc.http_api`: must contain at least one namespace"
                    );
                }
                let mut parsed = Vec::with_capacity(list.len());
                for (idx, raw) in list.iter().enumerate() {
                    let ns = utils::parse_http_namespace(raw).map_err(|e| {
                        eyre::eyre!("invalid config value for `rpc.http_api[{idx}]`: {e}")
                    })?;
                    parsed.push(ns);
                }
                Some(parsed)
            }
            None => None,
        };

        if let Some(budget) = self.rpc.log_query_work_budget
            && budget == 0
        {
            bail!("invalid config value for `rpc.log_query_work_budget`: must be >= 1, got 0");
        }

        if let Some(sock) = &self.stream.socket
            && sock.as_os_str().is_empty()
        {
            bail!("invalid config value for `stream.socket`: must not be empty");
        }
        if let Some(blocks) = self.stream.buffer_blocks
            && (blocks == 0 || blocks > ethrex_blockchain::streams::MAX_STREAM_BUFFER_BLOCKS)
        {
            bail!(
                "invalid config value for `stream.buffer_blocks`: must be in 1..={}, got {blocks}",
                ethrex_blockchain::streams::MAX_STREAM_BUFFER_BLOCKS
            );
        }
        if let Some(subs) = self.stream.max_subscribers
            && (subs == 0 || subs > ethrex_blockchain::streams::MAX_STREAM_MAX_SUBSCRIBERS)
        {
            bail!(
                "invalid config value for `stream.max_subscribers`: must be in 1..={}, got {subs}",
                ethrex_blockchain::streams::MAX_STREAM_MAX_SUBSCRIBERS
            );
        }
        let min_inflight = ethrex_rpc::AUTHRPC_MAX_BODY_SIZE as u64;
        if let Some(size) = self.rpc.authrpc_max_inflight_body_size
            && size < min_inflight
        {
            bail!(
                "invalid config value for `rpc.authrpc_max_inflight_body_size`: must be >= {min_inflight}, got {size}"
            );
        }

        validate_non_empty_str("metrics.addr", self.metrics.addr.as_deref())?;

        if let Some(extra_data) = &self.builder.extra_data
            && extra_data.len() > MAX_EXTRA_DATA_BYTES
        {
            bail!(
                "invalid config value for `builder.extra_data`: {} bytes exceeds Ethereum's {MAX_EXTRA_DATA_BYTES}-byte header limit",
                extra_data.len()
            );
        }

        if let Some(max_blobs) = self.builder.max_blobs
            && max_blobs == 0
        {
            bail!("invalid config value for `builder.max_blobs`: must be >= 1, got 0");
        }

        if let Some(threads) = self.runtime.rayon_threads
            && (threads == 0 || threads > MAX_RUNTIME_THREADS)
        {
            bail!(
                "invalid config value for `runtime.rayon_threads`: must be in 1..={MAX_RUNTIME_THREADS}, got {threads}"
            );
        }
        if let Some(threads) = self.runtime.tokio_threads
            && (threads == 0 || threads > MAX_RUNTIME_THREADS)
        {
            bail!(
                "invalid config value for `runtime.tokio_threads`: must be in 1..={MAX_RUNTIME_THREADS}, got {threads}"
            );
        }

        Ok(ValidatedConfig {
            network,
            log_level,
            log_color,
            storage_backend,
            ethrexdb,
            self_heal,
            sync_mode,
            snap_version,
            history_chain,
            bootnodes,
            http_api,
        })
    }

    /// Applies values from this TOML config to `opts` only where the corresponding CLI flag
    /// was NOT explicitly provided via command line or environment variable.
    pub fn apply_to_options(&self, opts: &mut Options, matches: &ArgMatches) -> eyre::Result<()> {
        let validated = self.parse_and_validate()?;
        self.apply_validated(validated, opts, matches);
        Ok(())
    }

    fn apply_validated(
        &self,
        validated: ValidatedConfig,
        opts: &mut Options,
        matches: &ArgMatches,
    ) {
        // [node]
        if let Some(network) = validated.network
            && !is_explicitly_set(matches, "network")
        {
            opts.network = Some(network);
        }
        if let Some(datadir) = &self.node.datadir
            && !is_explicitly_set(matches, "datadir")
        {
            opts.datadir = datadir.clone();
        }
        if let Some(dev) = self.node.dev
            && !is_explicitly_set(matches, "dev")
        {
            opts.dev = dev;
        }
        if let Some(log_level) = validated.log_level
            && !is_explicitly_set(matches, "log_level")
        {
            opts.log_level = log_level;
        }
        if let Some(log_color) = validated.log_color
            && !is_explicitly_set(matches, "log_color")
        {
            opts.log_color = log_color;
        }
        if let Some(log_dir) = &self.node.log_dir
            && !is_explicitly_set(matches, "log_dir")
        {
            opts.log_dir = Some(log_dir.clone());
        }
        if let Some(no_migrate) = self.node.no_migrate
            && !is_explicitly_set(matches, "no_migrate")
        {
            opts.no_migrate = no_migrate;
        }
        if let Some(skip) = self.node.skip_genesis_validation
            && !is_explicitly_set(matches, "skip_genesis_validation")
        {
            opts.skip_genesis_validation = skip;
        }
        if let Some(verify) = self.node.verify_database
            && !is_explicitly_set(matches, "verify_database")
        {
            opts.verify_database = verify;
        }
        if let Some(precompute) = self.node.precompute_witnesses
            && !is_explicitly_set(matches, "precompute_witnesses")
        {
            opts.precompute_witnesses = precompute;
        }
        if let Some(depth) = self.node.max_reorg_depth
            && !is_explicitly_set(matches, "max_reorg_depth")
        {
            opts.max_reorg_depth = Some(depth);
        }
        if let Some(val) = self.node.no_precompile_cache
            && !is_explicitly_set(matches, "no_precompile_cache")
        {
            opts.no_precompile_cache = val;
        }
        if let Some(val) = self.node.no_bal_parallel_exec
            && !is_explicitly_set(matches, "no_bal_parallel_exec")
        {
            opts.no_bal_parallel_exec = val;
        }
        if let Some(val) = self.node.no_bal_prefetch
            && !is_explicitly_set(matches, "no_bal_prefetch")
        {
            opts.no_bal_prefetch = val;
        }
        if let Some(val) = self.node.no_bal_parallel_trie
            && !is_explicitly_set(matches, "no_bal_parallel_trie")
        {
            opts.no_bal_parallel_trie = val;
        }

        // [mempool]
        if let Some(max_size) = self.mempool.max_size
            && !is_explicitly_set(matches, "mempool_max_size")
        {
            opts.mempool_max_size = max_size;
        }
        if let Some(min_tip) = self.mempool.min_tip
            && !is_explicitly_set(matches, "mempool_min_tip")
        {
            opts.mempool_min_tip = min_tip;
        }
        if let Some(private) = self.mempool.private
            && !is_explicitly_set(matches, "mempool_private")
        {
            opts.mempool_private = private;
        }
        if let Some(price_bump) = self.mempool.price_bump
            && !is_explicitly_set(matches, "mempool_price_bump")
        {
            opts.mempool_price_bump = price_bump;
        }
        if let Some(blob_price_bump) = self.mempool.blob_price_bump
            && !is_explicitly_set(matches, "mempool_blob_price_bump")
        {
            opts.mempool_blob_price_bump = blob_price_bump;
        }
        if let Some(threshold) = self.mempool.gap_admit_occupancy_threshold
            && !is_explicitly_set(matches, "mempool_gap_admit_occupancy_threshold")
        {
            opts.mempool_gap_admit_occupancy_threshold = threshold;
        }
        if let Some(max_queued) = self.mempool.max_queued_txs_per_account
            && !is_explicitly_set(matches, "mempool_max_queued_txs_per_account")
        {
            opts.mempool_max_queued_txs_per_account = max_queued;
        }

        // [storage]
        if let Some(backend) = validated.storage_backend
            && !is_explicitly_set(matches, "storage_backend")
        {
            opts.storage_backend = Some(backend);
        }
        if let Some(size) = self.storage.history_cache_size
            && !is_explicitly_set(matches, "history_cache_size")
        {
            opts.history_cache_size = Some(size);
        }
        if let Some(size) = self.storage.code_cache_size
            && !is_explicitly_set(matches, "code_cache_size")
        {
            opts.code_cache_size = Some(size);
        }
        opts.ethrexdb_config = validated.ethrexdb;
        opts.self_heal_config = validated.self_heal;

        // [sync]
        if let Some(mode) = validated.sync_mode
            && !is_explicitly_set(matches, "syncmode")
        {
            opts.syncmode = mode;
        }
        let (snapshot, target) = (&self.sync.snapshot, &mut opts.snapshot);
        if snapshot.url.is_some() && !is_explicitly_set(matches, "snapshot_url") {
            target.url.clone_from(&snapshot.url);
        }
        if snapshot.key.is_some() && !is_explicitly_set(matches, "snapshot_key") {
            target.key.clone_from(&snapshot.key);
        }
        if let Some(urls) = &snapshot.beacon_urls
            && !is_explicitly_set(matches, "snapshot_beacon_urls")
        {
            target.beacon_urls.clone_from(urls);
        }
        if snapshot.max_age_hours.is_some() && !is_explicitly_set(matches, "snapshot_max_age_hours")
        {
            target.max_age_hours = snapshot.max_age_hours;
        }
        if snapshot.snap_sync_seconds.is_some()
            && !is_explicitly_set(matches, "snapshot_snap_sync_seconds")
        {
            target.snap_sync_seconds = snapshot.snap_sync_seconds;
        }
        if snapshot.trustless.is_some() && !is_explicitly_set(matches, "snapshot_trustless") {
            target.trustless = snapshot.trustless;
        }
        if let Some(snap_version) = validated.snap_version
            && !is_explicitly_set(matches, "snap_version")
        {
            opts.snap_version = snap_version;
        }
        if let Some(history_chain) = validated.history_chain
            && !is_explicitly_set(matches, "history_chain")
        {
            opts.history_chain = history_chain;
        }
        if let Some(history_txs) = self.sync.history_transactions
            && !is_explicitly_set(matches, "history_transactions")
        {
            opts.history_transactions = history_txs;
        }

        // [p2p]
        if let Some(disabled) = self.p2p.disabled
            && !is_explicitly_set(matches, "p2p_disabled")
        {
            opts.p2p_disabled = disabled;
        }
        if let Some(addr) = &self.p2p.addr
            && !is_explicitly_set(matches, "p2p_addr")
        {
            opts.p2p_addr = Some(addr.clone());
        }
        if let Some(extip) = &self.p2p.nat_extip
            && !is_explicitly_set(matches, "nat_extip")
        {
            opts.nat_extip = Some(extip.clone());
        }
        if let Some(port) = self.p2p.port
            && !is_explicitly_set(matches, "p2p_port")
        {
            opts.p2p_port = port.to_string();
        }
        if let Some(port) = self.p2p.discovery_port
            && !is_explicitly_set(matches, "discovery_port")
        {
            opts.discovery_port = port.to_string();
        }
        if let Some(discv4) = self.p2p.discv4
            && !is_explicitly_set(matches, "discv4_enabled")
        {
            opts.discv4_enabled = discv4;
        }
        if let Some(discv5) = self.p2p.discv5
            && !is_explicitly_set(matches, "discv5_enabled")
        {
            opts.discv5_enabled = discv5;
        }
        if let Some(bootnodes) = validated.bootnodes
            && !is_explicitly_set(matches, "bootnodes")
        {
            opts.bootnodes = bootnodes;
        }
        if let Some(target_peers) = self.p2p.target_peers
            && !is_explicitly_set(matches, "target_peers")
        {
            opts.target_peers = target_peers;
        }
        if let Some(interval_ms) = self.p2p.tx_broadcasting_interval_ms
            && !is_explicitly_set(matches, "tx_broadcasting_time_interval")
        {
            opts.tx_broadcasting_time_interval = interval_ms;
        }
        if let Some(interval_ms) = self.p2p.lookup_interval_ms
            && !is_explicitly_set(matches, "lookup_interval")
        {
            opts.lookup_interval = interval_ms;
        }
        if let Some(sampling) = self.p2p.blob_sampling
            && !is_explicitly_set(matches, "blob_sampling")
        {
            opts.blob_sampling = sampling;
        }
        if let Some(eager) = self.p2p.blob_eager_provider
            && !is_explicitly_set(matches, "blob_eager_provider")
        {
            opts.blob_eager_provider = eager;
        }

        // [rpc]
        if let Some(addr) = &self.rpc.http_addr
            && !is_explicitly_set(matches, "http_addr")
        {
            opts.http_addr = addr.clone();
        }
        if let Some(port) = self.rpc.http_port
            && !is_explicitly_set(matches, "http_port")
        {
            opts.http_port = port.to_string();
        }
        if let Some(http_api) = validated.http_api
            && !is_explicitly_set(matches, "http_api")
        {
            opts.http_api = http_api;
        }
        if let Some(gas_cap) = self.rpc.gas_cap
            && !is_explicitly_set(matches, "rpc_gas_cap")
        {
            opts.rpc_gas_cap = gas_cap;
        }
        if let Some(ws_enabled) = self.rpc.ws_enabled
            && !is_explicitly_set(matches, "ws_enabled")
        {
            opts.ws_enabled = ws_enabled;
        }
        if let Some(ws_addr) = &self.rpc.ws_addr
            && !is_explicitly_set(matches, "ws_addr")
        {
            opts.ws_addr = Some(ws_addr.clone());
        }
        if let Some(ws_port) = self.rpc.ws_port
            && !is_explicitly_set(matches, "ws_port")
        {
            opts.ws_port = Some(ws_port.to_string());
        }
        if let Some(ipc_path) = &self.rpc.ipc_path
            && !is_explicitly_set(matches, "ipc_path")
        {
            opts.ipc_path = Some(ipc_path.clone());
        }
        if let Some(limit) = self.rpc.max_blocks_per_filter
            && !is_explicitly_set(matches, "rpc_max_blocks_per_filter")
        {
            opts.rpc_max_blocks_per_filter = limit;
        }
        if let Some(limit) = self.rpc.max_logs_per_response
            && !is_explicitly_set(matches, "rpc_max_logs_per_response")
        {
            opts.rpc_max_logs_per_response = limit;
        }
        if let Some(limit) = self.rpc.max_log_query_work
            && !is_explicitly_set(matches, "rpc_max_log_query_work")
        {
            opts.rpc_max_log_query_work = limit;
        }
        if let Some(budget) = self.rpc.log_query_work_budget
            && !is_explicitly_set(matches, "rpc_log_query_work_budget")
        {
            opts.rpc_log_query_work_budget = budget;
        }
        if let Some(addr) = &self.rpc.authrpc_addr
            && !is_explicitly_set(matches, "authrpc_addr")
        {
            opts.authrpc_addr = addr.clone();
        }
        if let Some(port) = self.rpc.authrpc_port
            && !is_explicitly_set(matches, "authrpc_port")
        {
            opts.authrpc_port = port.to_string();
        }
        if let Some(jwt) = &self.rpc.authrpc_jwtsecret
            && !is_explicitly_set(matches, "authrpc_jwtsecret")
        {
            opts.authrpc_jwtsecret = jwt.clone();
        }
        if let Some(size) = self.rpc.authrpc_max_inflight_body_size
            && !is_explicitly_set(matches, "authrpc_max_inflight_body_size")
        {
            opts.authrpc_max_inflight_body_size = size;
        }

        // [metrics]
        if let Some(enabled) = self.metrics.enabled
            && !is_explicitly_set(matches, "metrics_enabled")
        {
            opts.metrics_enabled = enabled;
        }
        if let Some(addr) = &self.metrics.addr
            && !is_explicitly_set(matches, "metrics_addr")
        {
            opts.metrics_addr = addr.clone();
        }
        if let Some(port) = self.metrics.port
            && !is_explicitly_set(matches, "metrics_port")
        {
            opts.metrics_port = port.to_string();
        }
        if let Some(profiling) = self.metrics.profiling
            && !is_explicitly_set(matches, "metrics_profiling")
        {
            opts.metrics_profiling = profiling;
        }

        // [stream]
        if let Some(enabled) = self.stream.enabled
            && !is_explicitly_set(matches, "stream_enabled")
        {
            opts.stream_enabled = enabled;
        }
        if let Some(socket) = &self.stream.socket
            && !is_explicitly_set(matches, "stream_socket")
        {
            opts.stream_socket = Some(socket.clone());
        }
        if let Some(buffer_blocks) = self.stream.buffer_blocks
            && !is_explicitly_set(matches, "stream_buffer_blocks")
        {
            opts.stream_buffer_blocks = buffer_blocks;
        }
        if let Some(max_subscribers) = self.stream.max_subscribers
            && !is_explicitly_set(matches, "stream_max_subscribers")
        {
            opts.stream_max_subscribers = max_subscribers;
        }

        // [builder]
        if let Some(extra_data) = &self.builder.extra_data
            && !is_explicitly_set(matches, "extra_data")
        {
            opts.extra_data = extra_data.clone();
        }
        if let Some(gas_limit) = self.builder.gas_limit
            && !is_explicitly_set(matches, "gas_limit")
        {
            opts.gas_limit = gas_limit;
        }
        if let Some(max_blobs) = self.builder.max_blobs
            && !is_explicitly_set(matches, "max_blobs_per_block")
        {
            opts.max_blobs_per_block = Some(max_blobs);
        }
    }
}

/// Validates cross-field and effective-value invariants on the final merged [`Options`] after
/// CLI, environment variables, and `ethrex.toml` have been resolved.
pub fn validate_effective_options(opts: &Options) -> eyre::Result<()> {
    if opts.dev && !cfg!(feature = "dev") {
        bail!(
            "dev mode (`--dev` / `node.dev = true`) requires building ethrex with the `dev` Cargo feature"
        );
    }
    if opts.metrics_profiling && !opts.metrics_enabled {
        bail!(
            "metrics profiling (`--metrics.profiling` / `metrics.profiling = true`) requires metrics to be enabled (`--metrics` / `metrics.enabled = true`)"
        );
    }
    if (opts.ws_addr.is_some() || opts.ws_port.is_some()) && !opts.ws_enabled {
        bail!(
            "WebSocket listener options (`--ws.addr`/`--ws.port` or `rpc.ws_addr`/`rpc.ws_port`) require WebSocket RPC to be enabled (`--ws.enabled` / `rpc.ws_enabled = true`)"
        );
    }
    if opts.extra_data.len() > MAX_EXTRA_DATA_BYTES {
        bail!(
            "invalid `--builder.extra-data` / `builder.extra_data`: {} bytes exceeds Ethereum's {MAX_EXTRA_DATA_BYTES}-byte header limit",
            opts.extra_data.len()
        );
    }
    if opts.tx_broadcasting_time_interval == 0 {
        bail!(
            "invalid `--p2p.tx-broadcasting-interval` / `p2p.tx_broadcasting_interval_ms`: must be >= 1, got 0"
        );
    }
    if !opts.lookup_interval.is_finite() || opts.lookup_interval <= 0.0 {
        bail!(
            "invalid `--p2p.lookup-interval` / `p2p.lookup_interval_ms`: must be finite and > 0, got {}",
            opts.lookup_interval
        );
    }
    if opts.mempool_max_size > MAX_MEMPOOL_SIZE {
        bail!(
            "invalid `--mempool.maxsize` / `mempool.max_size`: must be <= {MAX_MEMPOOL_SIZE}, got {}",
            opts.mempool_max_size
        );
    }
    if opts.stream_buffer_blocks == 0
        || opts.stream_buffer_blocks > ethrex_blockchain::streams::MAX_STREAM_BUFFER_BLOCKS
    {
        bail!(
            "invalid `--stream.buffer-blocks` / `stream.buffer_blocks`: must be in 1..={}, got {}",
            ethrex_blockchain::streams::MAX_STREAM_BUFFER_BLOCKS,
            opts.stream_buffer_blocks
        );
    }
    if opts.stream_max_subscribers == 0
        || opts.stream_max_subscribers > ethrex_blockchain::streams::MAX_STREAM_MAX_SUBSCRIBERS
    {
        bail!(
            "invalid `--stream.max-subscribers` / `stream.max_subscribers`: must be in 1..={}, got {}",
            ethrex_blockchain::streams::MAX_STREAM_MAX_SUBSCRIBERS,
            opts.stream_max_subscribers
        );
    }
    if let Some(ref sock) = opts.stream_socket
        && sock.as_os_str().is_empty()
    {
        bail!("invalid `--stream.socket` / `stream.socket`: must not be empty");
    }
    if opts.stream_enabled {
        if utils::is_memory_datadir(&opts.datadir) && opts.stream_socket.is_none() {
            bail!(
                "`--stream.socket` / `stream.socket` is required when `--stream.enabled` is used with `--datadir memory`"
            );
        }
        if let Some(ipc_sock) = &opts.ipc_path {
            let effective_network = crate::initializers::get_network(opts);
            let effective_datadir =
                crate::cli::compute_effective_datadir(&opts.datadir, &effective_network, opts.dev);
            let effective_stream_sock = opts
                .stream_socket
                .clone()
                .unwrap_or_else(|| effective_datadir.join("ethrex-stream.sock"));
            if normalize_lexical_path(&effective_stream_sock) == normalize_lexical_path(ipc_sock) {
                bail!(
                    "`--stream.socket` ({}) must not collide with `--ipcpath` ({})",
                    effective_stream_sock.display(),
                    ipc_sock.display()
                );
            }
        }
    }
    Ok(())
}

fn normalize_lexical_path(path: &Path) -> PathBuf {
    use std::path::Component;
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() {
                    out.push(comp.as_os_str());
                }
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

pub(crate) fn is_explicitly_set(matches: &ArgMatches, id: &str) -> bool {
    matches!(
        matches.value_source(id),
        Some(ValueSource::CommandLine | ValueSource::EnvVariable)
    )
}

/// Default global Rayon worker count: bounded by the fast/P-core CPU budget (`1..=16`).
pub fn default_rayon_threads(fast_cpus: usize) -> usize {
    fast_cpus.clamp(1, 16)
}

/// Default Tokio multi-thread worker count: bounded to `2..=8` (`fast_cpus / 2`).
pub fn default_tokio_threads(fast_cpus: usize) -> usize {
    (fast_cpus / 2).clamp(2, 8)
}

/// Resolves `TOKIO_WORKER_THREADS`: uses `default` when absent, and returns an error on zero,
/// out-of-range (`> MAX_RUNTIME_THREADS`), non-UTF-8, or unparseable values.
pub fn resolve_tokio_thread_count_override(
    raw: Result<String, std::env::VarError>,
    default: usize,
) -> eyre::Result<usize> {
    match raw {
        Err(std::env::VarError::NotPresent) => Ok(default),
        Err(std::env::VarError::NotUnicode(_)) => Err(eyre::eyre!(
            "TOKIO_WORKER_THREADS must be valid UTF-8 and a positive integer"
        )),
        Ok(value) => match value.parse::<usize>() {
            Ok(n) if (1..=MAX_RUNTIME_THREADS).contains(&n) => Ok(n),
            _ => Err(eyre::eyre!(
                "invalid TOKIO_WORKER_THREADS={value:?}; expected an integer in 1..={MAX_RUNTIME_THREADS}"
            )),
        },
    }
}

/// Resolves Rayon's thread-count override matching `rayon`'s own precedence:
/// `RAYON_NUM_THREADS` first (with `0` explicitly requesting automatic `auto_default` sizing
/// without consulting `RAYON_RS_NUM_CPUS`), then legacy `RAYON_RS_NUM_CPUS`, then an optional
/// `ethrex.toml` `[runtime].rayon_threads` value, otherwise `auto_default`.
pub fn resolve_rayon_thread_count(
    primary: Option<&str>,
    legacy: Option<&str>,
    config_value: Option<usize>,
    auto_default: usize,
) -> eyre::Result<usize> {
    let parse = |raw: Option<&str>| raw.and_then(|v| v.parse::<usize>().ok());
    let resolved = if let Some(n) = parse(primary) {
        if n == 0 { auto_default } else { n }
    } else if let Some(n) = parse(legacy) {
        if n == 0 { auto_default } else { n }
    } else {
        config_value.unwrap_or(auto_default)
    };
    if resolved == 0 || resolved > MAX_RUNTIME_THREADS {
        return Err(eyre::eyre!(
            "invalid Rayon thread count {resolved}; expected an integer in 1..={MAX_RUNTIME_THREADS}"
        ));
    }
    Ok(resolved)
}

fn validate_non_empty_str(field: &str, value: Option<&str>) -> eyre::Result<()> {
    if let Some(raw) = value
        && raw.trim().is_empty()
    {
        bail!("invalid config value for `{field}`: must not be empty");
    }
    Ok(())
}

/// Grouping of deprecated legacy environment variables.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DeprecatedEnvCategory {
    /// Migrated to `[storage.ethrexdb]` in `ethrex.toml`.
    EthrexDb,
    /// Migrated to `[storage.self_heal]` in `ethrex.toml`.
    SelfHeal,
    /// Legacy RocksDB tuning ignored by EthrexDB.
    LegacyRocksDb,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DeprecatedTomlValueKind {
    /// Case-insensitive `0`/`1`/`true`/`false`/`on`/`off`.
    BoolAsciiIgnoreCase,
    /// Case-sensitive `1`/`true`/`TRUE`/`on`/`ON` and `0`/`false`/`FALSE`/`off`/`OFF`.
    BoolStrictCase,
    /// Case-sensitive `1`/`true`/`TRUE`/`yes`/`YES`/`on`/`ON` and `0`/`false`/`FALSE`/`no`/`NO`/`off`/`OFF`.
    BoolStrictWithYesNo,
    UsizeMin1,
    UsizeRange {
        min: usize,
        max: usize,
    },
    U32Min1,
    IoBackend,
    /// Non-empty string trimmed before use (e.g. `ETHREXDB_SFLT_PATH`, `ETHREX_DATA_EPOCH`).
    NonEmptyTrimmedString,
    /// Non-empty path string preserving significant leading/trailing whitespace
    /// (`ETHREXDB_CODE_SLAB_PATH`).
    NonEmptyRawPathString,
    None,
}

/// Static specification of a deprecated legacy `ETHREX_*` / `ETHREXDB_*` environment variable.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DeprecatedEnvVarSpec {
    pub env_var: &'static str,
    pub category: DeprecatedEnvCategory,
    pub toml_section: Option<&'static str>,
    pub toml_key: Option<&'static str>,
    pub cli_flag: Option<&'static str>,
    value_kind: DeprecatedTomlValueKind,
    pub note: &'static str,
}

/// Complete registry of deprecated env-only operational/storage tuning variables for `v35.0.0`.
///
/// Standard CLI-backed `ETHREX_*` overrides (such as `ETHREX_NETWORK`, `ETHREX_HTTP_PORT`,
/// `ETHREX_DATADIR`), runtime overrides (`RAYON_NUM_THREADS`, `TOKIO_WORKER_THREADS`), and
/// emergency/diagnostic escape hatches (`RUST_LOG`, `ETHREX_DISABLE_CPU_AFFINITY`,
/// `ETHREX_STARTUP_REWIND_TO_DURABLE`, etc.) are intentionally NOT in this list.
pub const DEPRECATED_ENV_VARS: &[DeprecatedEnvVarSpec] = &[
    // --- [storage.ethrexdb] (13 vars migrated) ---
    DeprecatedEnvVarSpec {
        env_var: "ETHREXDB_CACHE_BYTES",
        category: DeprecatedEnvCategory::EthrexDb,
        toml_section: Some("storage.ethrexdb"),
        toml_key: Some("cache_bytes"),
        cli_flag: None,
        value_kind: DeprecatedTomlValueKind::UsizeMin1,
        note: "set `cache_bytes` under `[storage.ethrexdb]` in ethrex.toml",
    },
    DeprecatedEnvVarSpec {
        env_var: "ETHREXDB_WORKERS",
        category: DeprecatedEnvCategory::EthrexDb,
        toml_section: Some("storage.ethrexdb"),
        toml_key: Some("workers"),
        cli_flag: None,
        value_kind: DeprecatedTomlValueKind::UsizeRange {
            min: 1,
            max: MAX_ETHREXDB_WORKERS,
        },
        note: "set `workers` under `[storage.ethrexdb]` in ethrex.toml",
    },
    DeprecatedEnvVarSpec {
        env_var: "ETHREXDB_IO_BACKEND",
        category: DeprecatedEnvCategory::EthrexDb,
        toml_section: Some("storage.ethrexdb"),
        toml_key: Some("io_backend"),
        cli_flag: None,
        value_kind: DeprecatedTomlValueKind::IoBackend,
        note: "set `io_backend` under `[storage.ethrexdb]` in ethrex.toml",
    },
    DeprecatedEnvVarSpec {
        env_var: "ETHREXDB_DIRECT_IO",
        category: DeprecatedEnvCategory::EthrexDb,
        toml_section: Some("storage.ethrexdb"),
        toml_key: Some("direct_io"),
        cli_flag: None,
        value_kind: DeprecatedTomlValueKind::BoolAsciiIgnoreCase,
        note: "set `direct_io` under `[storage.ethrexdb]` in ethrex.toml",
    },
    DeprecatedEnvVarSpec {
        env_var: "ETHREXDB_CODE_SLAB",
        category: DeprecatedEnvCategory::EthrexDb,
        toml_section: Some("storage.ethrexdb"),
        toml_key: Some("code_slab"),
        cli_flag: None,
        value_kind: DeprecatedTomlValueKind::BoolAsciiIgnoreCase,
        note: "set `code_slab` under `[storage.ethrexdb]` in ethrex.toml",
    },
    DeprecatedEnvVarSpec {
        env_var: "ETHREXDB_CODE_SLAB_PATH",
        category: DeprecatedEnvCategory::EthrexDb,
        toml_section: Some("storage.ethrexdb"),
        toml_key: Some("code_slab_path"),
        cli_flag: None,
        value_kind: DeprecatedTomlValueKind::NonEmptyRawPathString,
        note: "set `code_slab_path` under `[storage.ethrexdb]` in ethrex.toml",
    },
    DeprecatedEnvVarSpec {
        env_var: "ETHREXDB_LIDX",
        category: DeprecatedEnvCategory::EthrexDb,
        toml_section: Some("storage.ethrexdb"),
        toml_key: Some("lidx"),
        cli_flag: None,
        value_kind: DeprecatedTomlValueKind::BoolStrictCase,
        note: "set `lidx` under `[storage.ethrexdb]` in ethrex.toml",
    },
    DeprecatedEnvVarSpec {
        env_var: "ETHREXDB_AUTO_SFLT",
        category: DeprecatedEnvCategory::EthrexDb,
        toml_section: Some("storage.ethrexdb"),
        toml_key: Some("auto_sflt"),
        cli_flag: None,
        value_kind: DeprecatedTomlValueKind::BoolStrictWithYesNo,
        note: "set `auto_sflt` under `[storage.ethrexdb]` in ethrex.toml",
    },
    DeprecatedEnvVarSpec {
        env_var: "ETHREXDB_SFLT_PATH",
        category: DeprecatedEnvCategory::EthrexDb,
        toml_section: Some("storage.ethrexdb"),
        toml_key: Some("sflt_path"),
        cli_flag: None,
        value_kind: DeprecatedTomlValueKind::NonEmptyTrimmedString,
        note: "set `sflt_path` under `[storage.ethrexdb]` in ethrex.toml",
    },
    DeprecatedEnvVarSpec {
        env_var: "ETHREXDB_PIN_BASE_SNAPSHOT",
        category: DeprecatedEnvCategory::EthrexDb,
        toml_section: Some("storage.ethrexdb"),
        toml_key: Some("pin_base_snapshot"),
        cli_flag: None,
        value_kind: DeprecatedTomlValueKind::BoolStrictCase,
        note: "set `pin_base_snapshot` under `[storage.ethrexdb]` in ethrex.toml",
    },
    DeprecatedEnvVarSpec {
        env_var: "ETHREXDB_FLAT_CACHE_MIB",
        category: DeprecatedEnvCategory::EthrexDb,
        toml_section: Some("storage.ethrexdb"),
        toml_key: Some("flat_cache_mib"),
        cli_flag: None,
        value_kind: DeprecatedTomlValueKind::UsizeRange {
            min: 0,
            max: MAX_ETHREXDB_FLAT_CACHE_MIB,
        },
        note: "set `flat_cache_mib` under `[storage.ethrexdb]` in ethrex.toml",
    },
    DeprecatedEnvVarSpec {
        env_var: "ETHREXDB_TIGHT_STREAM",
        category: DeprecatedEnvCategory::EthrexDb,
        toml_section: Some("storage.ethrexdb"),
        toml_key: Some("tight_stream"),
        cli_flag: None,
        value_kind: DeprecatedTomlValueKind::BoolStrictCase,
        note: "set `tight_stream` under `[storage.ethrexdb]` in ethrex.toml",
    },
    DeprecatedEnvVarSpec {
        env_var: "ETHREX_IRA_ARENA",
        category: DeprecatedEnvCategory::EthrexDb,
        toml_section: Some("storage.ethrexdb"),
        toml_key: Some("ira_arena"),
        cli_flag: None,
        value_kind: DeprecatedTomlValueKind::BoolStrictCase,
        note: "set `ira_arena` under `[storage.ethrexdb]` in ethrex.toml",
    },
    // --- [storage.self_heal] (4 vars migrated) ---
    DeprecatedEnvVarSpec {
        env_var: "ETHREX_AUTO_RESET_ON_MISMATCH",
        category: DeprecatedEnvCategory::SelfHeal,
        toml_section: Some("storage.self_heal"),
        toml_key: Some("auto_reset_on_mismatch"),
        cli_flag: None,
        value_kind: DeprecatedTomlValueKind::BoolAsciiIgnoreCase,
        note: "set `auto_reset_on_mismatch` under `[storage.self_heal]` in ethrex.toml",
    },
    DeprecatedEnvVarSpec {
        env_var: "ETHREX_AUTO_RESET_ON_CORRUPT",
        category: DeprecatedEnvCategory::SelfHeal,
        toml_section: Some("storage.self_heal"),
        toml_key: Some("auto_reset_on_corrupt"),
        cli_flag: None,
        value_kind: DeprecatedTomlValueKind::BoolAsciiIgnoreCase,
        note: "set `auto_reset_on_corrupt` under `[storage.self_heal]` in ethrex.toml",
    },
    DeprecatedEnvVarSpec {
        env_var: "ETHREX_MAX_BOOT_FAILURES",
        category: DeprecatedEnvCategory::SelfHeal,
        toml_section: Some("storage.self_heal"),
        toml_key: Some("max_boot_failures"),
        cli_flag: None,
        value_kind: DeprecatedTomlValueKind::U32Min1,
        note: "set `max_boot_failures` under `[storage.self_heal]` in ethrex.toml",
    },
    DeprecatedEnvVarSpec {
        env_var: "ETHREX_DATA_EPOCH",
        category: DeprecatedEnvCategory::SelfHeal,
        toml_section: Some("storage.self_heal"),
        toml_key: Some("data_epoch"),
        cli_flag: None,
        value_kind: DeprecatedTomlValueKind::NonEmptyTrimmedString,
        note: "set `data_epoch` under `[storage.self_heal]` in ethrex.toml",
    },
    // --- Legacy RocksDB tuning (5 ignored variables) ---
    DeprecatedEnvVarSpec {
        env_var: "ETHREX_ROCKSDB_LOW_COMPACTION_PRIORITY",
        category: DeprecatedEnvCategory::LegacyRocksDb,
        toml_section: None,
        toml_key: None,
        cli_flag: None,
        value_kind: DeprecatedTomlValueKind::None,
        note: "legacy RocksDB tuning ignored by EthrexDB; switching an existing datadir to `[storage] backend = \"ethrexdb\"` requires a fresh sync or an authorized reset",
    },
    DeprecatedEnvVarSpec {
        env_var: "ETHREX_ROCKSDB_DIRECT_COMPACTION",
        category: DeprecatedEnvCategory::LegacyRocksDb,
        toml_section: None,
        toml_key: None,
        cli_flag: None,
        value_kind: DeprecatedTomlValueKind::None,
        note: "legacy RocksDB tuning ignored by EthrexDB; switching an existing datadir to `[storage] backend = \"ethrexdb\"` requires a fresh sync or an authorized reset",
    },
    DeprecatedEnvVarSpec {
        env_var: "ETHREX_ROCKSDB_STATISTICS",
        category: DeprecatedEnvCategory::LegacyRocksDb,
        toml_section: None,
        toml_key: None,
        cli_flag: None,
        value_kind: DeprecatedTomlValueKind::None,
        note: "legacy RocksDB tuning ignored by EthrexDB; switching an existing datadir to `[storage] backend = \"ethrexdb\"` requires a fresh sync or an authorized reset",
    },
    DeprecatedEnvVarSpec {
        env_var: "ETHREX_ROCKSDB_BLOCK_CACHE_ENTRY_CHARGE",
        category: DeprecatedEnvCategory::LegacyRocksDb,
        toml_section: None,
        toml_key: None,
        cli_flag: None,
        value_kind: DeprecatedTomlValueKind::None,
        note: "legacy RocksDB tuning ignored by EthrexDB; switching an existing datadir to `[storage] backend = \"ethrexdb\"` requires a fresh sync or an authorized reset",
    },
    DeprecatedEnvVarSpec {
        env_var: "ETHREX_ROCKSDB_RIBBON_FILTER",
        category: DeprecatedEnvCategory::LegacyRocksDb,
        toml_section: None,
        toml_key: None,
        cli_flag: None,
        value_kind: DeprecatedTomlValueKind::None,
        note: "legacy RocksDB tuning ignored by EthrexDB; switching an existing datadir to `[storage] backend = \"ethrexdb\"` requires a fresh sync or an authorized reset",
    },
];

/// A single active deprecated environment variable detected in the current process environment.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ActiveDeprecatedEnvVar {
    pub env_var: &'static str,
    pub category: DeprecatedEnvCategory,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub toml_section: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub toml_key: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cli_flag: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub toml_assignment: Option<String>,
    pub note: String,
}

/// Structured summary of active deprecated environment variables and copy-pasteable TOML snippet.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct DeprecatedEnvReport {
    pub active: Vec<ActiveDeprecatedEnvVar>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub migration_toml_snippet: Option<String>,
}

/// Formats an arbitrary UTF-8 string as a spec-compliant single-line TOML basic string literal
/// without relying on `toml_write`'s `u8`-counted quote heuristic (which can overflow in
/// overflow-checked builds on 256+ consecutive quotes).
fn format_toml_basic_string(s: &str) -> String {
    let mut out = String::with_capacity(s.len().saturating_add(2));
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\u{0008}' => out.push_str("\\b"),
            '\t' => out.push_str("\\t"),
            '\n' => out.push_str("\\n"),
            '\u{000C}' => out.push_str("\\f"),
            '\r' => out.push_str("\\r"),
            c if c <= '\u{001F}' || c == '\u{007F}' => {
                let _ = write!(out, "\\u{:04X}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

fn format_env_value_as_toml(spec: &DeprecatedEnvVarSpec, raw: &OsString) -> Result<String, String> {
    let Ok(s) = raw.clone().into_string() else {
        return Err("non-UTF-8 value".to_string());
    };
    let trimmed = s.trim();
    if trimmed.is_empty() {
        return Err("empty value; unset variable if unused".to_string());
    }
    match spec.value_kind {
        DeprecatedTomlValueKind::BoolAsciiIgnoreCase => {
            if trimmed == "1"
                || trimmed.eq_ignore_ascii_case("true")
                || trimmed.eq_ignore_ascii_case("on")
            {
                #[cfg(not(target_os = "linux"))]
                if spec.env_var == "ETHREXDB_DIRECT_IO" {
                    return Err("direct_io = true is only supported on Linux".to_string());
                }
                Ok("true".to_string())
            } else if trimmed == "0"
                || trimmed.eq_ignore_ascii_case("false")
                || trimmed.eq_ignore_ascii_case("off")
            {
                Ok("false".to_string())
            } else {
                Err(format!(
                    "expected boolean (0/1/true/false/on/off), got {trimmed:?}"
                ))
            }
        }
        DeprecatedTomlValueKind::BoolStrictCase => match trimmed {
            "1" | "true" | "TRUE" | "on" | "ON" => Ok("true".to_string()),
            "0" | "false" | "FALSE" | "off" | "OFF" => Ok("false".to_string()),
            _ => Err(format!(
                "non-canonical boolean token {trimmed:?} (legacy parser is case-sensitive); verify intent before migrating"
            )),
        },
        DeprecatedTomlValueKind::BoolStrictWithYesNo => match trimmed {
            "1" | "true" | "TRUE" | "yes" | "YES" | "on" | "ON" => Ok("true".to_string()),
            "0" | "false" | "FALSE" | "no" | "NO" | "off" | "OFF" => Ok("false".to_string()),
            _ => Err(format!(
                "non-canonical boolean token {trimmed:?} (legacy parser is case-sensitive); verify intent before migrating"
            )),
        },
        DeprecatedTomlValueKind::UsizeMin1 => match trimmed.parse::<usize>() {
            Ok(v) if v >= 1 && v <= i64::MAX as usize => Ok(v.to_string()),
            Ok(0) => Err("expected integer >= 1, got 0".to_string()),
            Ok(_) => Err("value exceeds signed 64-bit TOML integer range".to_string()),
            Err(_) => Err(format!("expected positive integer, got {trimmed:?}")),
        },
        DeprecatedTomlValueKind::UsizeRange { min, max } => match trimmed.parse::<usize>() {
            Ok(v) if (min..=max).contains(&v) && v <= i64::MAX as usize => Ok(v.to_string()),
            Ok(v) => Err(format!("expected integer in {min}..={max}, got {v}")),
            Err(_) => Err(format!(
                "expected integer in {min}..={max}, got {trimmed:?}"
            )),
        },
        DeprecatedTomlValueKind::U32Min1 => match trimmed.parse::<u32>() {
            Ok(0) => Err("expected integer >= 1, got 0".to_string()),
            Ok(v) => Ok(v.to_string()),
            Err(_) => Err(format!("expected integer >= 1, got {trimmed:?}")),
        },
        DeprecatedTomlValueKind::IoBackend => {
            let canonical = if trimmed.eq_ignore_ascii_case("posix") {
                "posix"
            } else if trimmed.eq_ignore_ascii_case("uring-buffered")
                || trimmed.eq_ignore_ascii_case("buffered")
            {
                "uring-buffered"
            } else if trimmed.eq_ignore_ascii_case("uring-direct")
                || trimmed.eq_ignore_ascii_case("direct")
                || trimmed.eq_ignore_ascii_case("uring")
            {
                "uring-direct"
            } else {
                return Err(format!(
                    "expected 'posix', 'uring-buffered', or 'uring-direct', got {trimmed:?}"
                ));
            };
            #[cfg(not(target_os = "linux"))]
            if matches!(canonical, "uring-buffered" | "uring-direct") {
                return Err(format!("{canonical:?} is only supported on Linux"));
            }
            Ok(format_toml_basic_string(canonical))
        }
        DeprecatedTomlValueKind::NonEmptyTrimmedString => Ok(format_toml_basic_string(trimmed)),
        DeprecatedTomlValueKind::NonEmptyRawPathString => Ok(format_toml_basic_string(&s)),
        DeprecatedTomlValueKind::None => Err("no ethrex.toml equivalent".to_string()),
    }
}

/// Inspects deprecated legacy environment variables via an injectable lookup function (for pure
/// deterministic unit testing) and constructs a validated, copy-pasteable `ethrex.toml` migration
/// snippet for all active migrated variables.
pub fn inspect_deprecated_env_vars_with<F>(mut lookup: F) -> DeprecatedEnvReport
where
    F: FnMut(&str) -> Option<OsString>,
{
    let mut active: Vec<ActiveDeprecatedEnvVar> = Vec::new();
    let mut ethrexdb_lines: Vec<String> = Vec::new();
    let mut self_heal_lines: Vec<String> = Vec::new();

    // Pre-inspect `ETHREXDB_IO_BACKEND` so we can detect conflicting `ETHREXDB_DIRECT_IO` pairs
    // and avoid emitting a copy-pasteable snippet that `EthrexConfig::validate()` would reject.
    let resolved_io_backend = DEPRECATED_ENV_VARS
        .iter()
        .find(|s| s.env_var == "ETHREXDB_IO_BACKEND")
        .and_then(|spec| {
            lookup(spec.env_var).and_then(|raw| format_env_value_as_toml(spec, &raw).ok())
        });

    for spec in DEPRECATED_ENV_VARS {
        let Some(raw) = lookup(spec.env_var) else {
            continue;
        };

        let (toml_assignment, snippet_line, note) = match (spec.toml_section, spec.toml_key) {
            (Some(_section), Some(key)) => match format_env_value_as_toml(spec, &raw) {
                Ok(rendered_val) => {
                    // Check `io_backend` vs `direct_io` conflict before emitting both lines.
                    let conflicts_with_io_backend = spec.env_var == "ETHREXDB_DIRECT_IO"
                        && matches!(
                            (resolved_io_backend.as_deref(), rendered_val.as_str()),
                            (Some("\"posix\"" | "\"uring-buffered\""), "true")
                                | (Some("\"uring-direct\""), "false")
                        );
                    if conflicts_with_io_backend {
                        let msg = format!(
                            "{}; omitted from snippet because `{key} = {rendered_val}` conflicts with `io_backend`",
                            spec.note
                        );
                        (
                            None,
                            Some(format!(
                                "# {key} = {rendered_val}  # omitted: conflicts with io_backend above"
                            )),
                            msg,
                        )
                    } else {
                        let assign = format!("{key} = {rendered_val}");
                        (Some(assign.clone()), Some(assign), spec.note.to_string())
                    }
                }
                Err(reason) => {
                    let msg = format!(
                        "{} (current env value could not be auto-converted: {reason})",
                        spec.note
                    );
                    (
                        None,
                        Some(format!(
                            "# {key} = <manual migration required from {}: {reason}>",
                            spec.env_var
                        )),
                        msg,
                    )
                }
            },
            _ => (None, None, spec.note.to_string()),
        };

        if let Some(line) = snippet_line {
            match spec.toml_section {
                Some("storage.ethrexdb") => ethrexdb_lines.push(line),
                Some("storage.self_heal") => self_heal_lines.push(line),
                _ => {}
            }
        }

        active.push(ActiveDeprecatedEnvVar {
            env_var: spec.env_var,
            category: spec.category,
            toml_section: spec.toml_section,
            toml_key: spec.toml_key,
            cli_flag: spec.cli_flag,
            toml_assignment,
            note,
        });
    }

    let migration_toml_snippet = if ethrexdb_lines.is_empty() && self_heal_lines.is_empty() {
        None
    } else {
        let mut snippet = String::new();
        if !ethrexdb_lines.is_empty() {
            let _ = writeln!(snippet, "[storage.ethrexdb]");
            for line in &ethrexdb_lines {
                let _ = writeln!(snippet, "{line}");
            }
        }
        if !self_heal_lines.is_empty() {
            if !snippet.is_empty() {
                snippet.push('\n');
            }
            let _ = writeln!(snippet, "[storage.self_heal]");
            for line in &self_heal_lines {
                let _ = writeln!(snippet, "{line}");
            }
        }
        Some(snippet)
    };

    DeprecatedEnvReport {
        active,
        migration_toml_snippet,
    }
}

/// Inspects the current process environment for deprecated legacy `ETHREX_*` / `ETHREXDB_*` vars.
pub fn inspect_deprecated_env_vars() -> DeprecatedEnvReport {
    inspect_deprecated_env_vars_with(|name| std::env::var_os(name))
}

/// Emits structured deprecation warnings for each entry in `report` (pure helper invoked once per
/// process by [`emit_deprecated_env_warnings_once`]).
pub fn emit_deprecated_env_warnings(report: &DeprecatedEnvReport) {
    if report.active.is_empty() {
        return;
    }
    for entry in &report.active {
        match (entry.toml_section, entry.toml_key) {
            (Some(section), Some(key)) => {
                tracing::warn!(
                    env_var = entry.env_var,
                    toml_section = section,
                    toml_key = key,
                    cli_flag = entry.cli_flag.unwrap_or(""),
                    "Deprecated environment variable `{}` is set; migrate to `[{section}].{key}` in ethrex.toml; legacy environment variables will be removed in a future release ({})",
                    entry.env_var,
                    entry.note,
                );
            }
            _ => {
                tracing::warn!(
                    env_var = entry.env_var,
                    "Deprecated environment variable `{}` is set; {}",
                    entry.env_var,
                    entry.note,
                );
            }
        }
    }
    if report.migration_toml_snippet.is_some() {
        tracing::warn!(
            deprecated_env_count = report.active.len(),
            "Detected {} deprecated environment variable(s); existing precedence remains active for compatibility. Run `ethrex doctor` for a copy-pasteable ethrex.toml migration snippet.",
            report.active.len(),
        );
    } else {
        tracing::warn!(
            deprecated_env_count = report.active.len(),
            "Detected {} deprecated environment variable(s); existing precedence remains active for compatibility. Run `ethrex doctor` to inspect active legacy variables.",
            report.active.len(),
        );
    }
}

/// Emits structured deprecation warnings for any active legacy `ETHREX_*` / `ETHREXDB_*` env vars
/// strictly once per process (never spamming hot paths). Call right after initializing tracing.
pub fn emit_deprecated_env_warnings_once() {
    static EMITTED: Once = Once::new();
    EMITTED.call_once(|| {
        let report = inspect_deprecated_env_vars();
        emit_deprecated_env_warnings(&report);
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::{CLI, Subcommand};
    use clap::CommandFactory;
    use ethrex_config::networks::PublicNetwork;
    use ethrex_rpc::RpcNamespace;
    use tempfile::NamedTempFile;

    const SAMPLE_ENODE: &str = "enode://d860a01f9722d78051619d1e2351aba3f43f943f6f00718d1b9baa4101932a1f5011f16bb2b1bb35db20d6fe28fa0bf09636d26a87d31de9ec6203eeedb1f666@18.138.108.67:30303";

    const CONFIG_MAPPED_ARG_IDS: &[&str] = &[
        "network",
        "datadir",
        "dev",
        "log_level",
        "log_color",
        "log_dir",
        "no_migrate",
        "skip_genesis_validation",
        "verify_database",
        "precompute_witnesses",
        "max_reorg_depth",
        "no_precompile_cache",
        "no_bal_parallel_exec",
        "no_bal_prefetch",
        "no_bal_parallel_trie",
        "mempool_max_size",
        "mempool_min_tip",
        "mempool_private",
        "mempool_price_bump",
        "mempool_blob_price_bump",
        "mempool_gap_admit_occupancy_threshold",
        "mempool_max_queued_txs_per_account",
        "storage_backend",
        "history_cache_size",
        "code_cache_size",
        "syncmode",
        "snapshot_url",
        "snapshot_key",
        "snapshot_beacon_urls",
        "snapshot_max_age_hours",
        "snapshot_snap_sync_seconds",
        "snapshot_trustless",
        "snap_version",
        "history_chain",
        "history_transactions",
        "p2p_disabled",
        "p2p_addr",
        "nat_extip",
        "p2p_port",
        "discovery_port",
        "discv4_enabled",
        "discv5_enabled",
        "bootnodes",
        "target_peers",
        "tx_broadcasting_time_interval",
        "lookup_interval",
        "blob_sampling",
        "blob_eager_provider",
        "http_addr",
        "http_port",
        "http_api",
        "rpc_gas_cap",
        "ws_enabled",
        "ws_addr",
        "ws_port",
        "ipc_path",
        "stream_enabled",
        "stream_socket",
        "stream_buffer_blocks",
        "stream_max_subscribers",
        "rpc_max_blocks_per_filter",
        "rpc_max_logs_per_response",
        "rpc_max_log_query_work",
        "rpc_log_query_work_budget",
        "authrpc_addr",
        "authrpc_port",
        "authrpc_jwtsecret",
        "authrpc_max_inflight_body_size",
        "metrics_enabled",
        "metrics_addr",
        "metrics_port",
        "metrics_profiling",
        "extra_data",
        "gas_limit",
        "max_blobs_per_block",
    ];

    fn write_temp_config(contents: &str) -> NamedTempFile {
        let mut file = NamedTempFile::new().expect("create temp config file");
        std::io::Write::write_all(&mut file, contents.as_bytes()).expect("write temp config");
        file
    }

    #[test]
    fn all_config_mapped_arg_ids_exist_in_cli_command() {
        let cmd = CLI::command();
        let valid_ids: std::collections::HashSet<&str> = cmd
            .get_arguments()
            .map(|arg| arg.get_id().as_str())
            .collect();
        for id in CONFIG_MAPPED_ARG_IDS {
            assert!(
                valid_ids.contains(id),
                "arg id {id:?} mapped in config.rs does not exist in CLI::command()"
            );
        }
    }

    #[test]
    fn example_toml_doc_parses_and_validates() {
        let example = include_str!("../../docs/l1/running/ethrex.toml.example");
        let parsed = EthrexConfig::from_toml_str(example)
            .expect("docs/l1/running/ethrex.toml.example must stay valid against EthrexConfig");
        assert_eq!(parsed.node.network.as_deref(), Some("mainnet"));
        assert_eq!(parsed.sync.mode.as_deref(), Some("snap"));

        // Every uncommented value in `ethrex.toml.example` must match the built-in CLI defaults.
        let file = write_temp_config(example);
        let (baseline, _) = CLI::try_parse_from_with_config(["ethrex"]).unwrap();
        let (from_example, _) =
            CLI::try_parse_from_with_config(["ethrex", "--config", file.path().to_str().unwrap()])
                .unwrap();
        assert_eq!(
            from_example.opts.mempool_min_tip,
            baseline.opts.mempool_min_tip
        );
        assert_eq!(
            from_example.opts.mempool_gap_admit_occupancy_threshold,
            baseline.opts.mempool_gap_admit_occupancy_threshold
        );
        assert_eq!(from_example.opts.target_peers, baseline.opts.target_peers);
        assert_eq!(
            from_example.opts.tx_broadcasting_time_interval,
            baseline.opts.tx_broadcasting_time_interval
        );
        assert!(
            (from_example.opts.lookup_interval - baseline.opts.lookup_interval).abs()
                < f64::EPSILON
        );
        assert_eq!(
            from_example.opts.rpc_max_blocks_per_filter,
            baseline.opts.rpc_max_blocks_per_filter
        );
        assert_eq!(
            from_example.opts.rpc_max_logs_per_response,
            baseline.opts.rpc_max_logs_per_response
        );
        assert_eq!(
            from_example.opts.rpc_max_log_query_work,
            baseline.opts.rpc_max_log_query_work
        );
        assert_eq!(
            from_example.opts.rpc_log_query_work_budget,
            baseline.opts.rpc_log_query_work_budget
        );
        assert_eq!(
            from_example.opts.authrpc_max_inflight_body_size,
            baseline.opts.authrpc_max_inflight_body_size
        );
        assert_eq!(from_example.opts.gas_limit, baseline.opts.gas_limit);
    }

    #[test]
    fn empty_toml_is_valid_and_preserves_defaults() {
        let file = write_temp_config("");
        let (baseline, _) = CLI::try_parse_from_with_config(["ethrex"]).unwrap();
        let (with_empty, runtime) =
            CLI::try_parse_from_with_config(["ethrex", "--config", file.path().to_str().unwrap()])
                .unwrap();

        assert_eq!(with_empty.opts.http_addr, baseline.opts.http_addr);
        assert_eq!(with_empty.opts.http_port, baseline.opts.http_port);
        assert_eq!(with_empty.opts.http_api, baseline.opts.http_api);
        assert_eq!(with_empty.opts.syncmode, baseline.opts.syncmode);
        assert_eq!(with_empty.opts.p2p_port, baseline.opts.p2p_port);
        assert_eq!(
            with_empty.opts.metrics_enabled,
            baseline.opts.metrics_enabled
        );
        assert_eq!(runtime, Some(RuntimeConfig::default()));
    }

    #[test]
    fn full_toml_overrides_defaults_across_all_sections() {
        let dev_flag = cfg!(feature = "dev");
        let toml = format!(
            r#"
[node]
network = "sepolia"
datadir = "/var/lib/ethrex"
dev = {dev_flag}
log_level = "debug"
log_color = "never"
log_dir = "/var/log/ethrex"
no_migrate = true
skip_genesis_validation = true
verify_database = true
precompute_witnesses = true
max_reorg_depth = 64
no_precompile_cache = true
no_bal_parallel_exec = true
no_bal_prefetch = true
no_bal_parallel_trie = true

[mempool]
max_size = 25000
min_tip = 2000000
private = true
price_bump = 15
blob_price_bump = 120
gap_admit_occupancy_threshold = 75
max_queued_txs_per_account = 32

[storage]
backend = "ethrexdb"
history_cache_size = 1073741824
code_cache_size = 536870912

[sync]
mode = "full"
history_chain = 22000000
history_transactions = 50000

[p2p]
disabled = true
addr = "0.0.0.0"
nat_extip = "203.0.113.10"
port = 30304
discovery_port = 30305
discv4 = false
discv5 = false
bootnodes = ["{SAMPLE_ENODE}"]
target_peers = 80
tx_broadcasting_interval_ms = 500
lookup_interval_ms = 250.5
blob_sampling = true
blob_eager_provider = true

[rpc]
http_addr = "0.0.0.0"
http_port = 9545
http_api = ["eth", "net", "web3", "debug"]
gas_cap = 25000000
ws_enabled = true
ws_addr = "127.0.0.1"
ws_port = 9546
ipc_path = "/tmp/ethrex.ipc"
max_blocks_per_filter = 500
max_logs_per_response = 10000
max_log_query_work = 100000
log_query_work_budget = 500000
authrpc_addr = "127.0.0.1"
authrpc_port = 9551
authrpc_jwtsecret = "/etc/ethrex/jwt.hex"
authrpc_max_inflight_body_size = 268435456

[metrics]
enabled = true
addr = "127.0.0.1"
port = 9191
profiling = true

[builder]
extra_data = "custom-builder"
gas_limit = 45000000
max_blobs = 6

[runtime]
rayon_threads = 6
tokio_threads = 4
"#
        );
        let file = write_temp_config(&toml);
        let (cli, runtime) =
            CLI::try_parse_from_with_config(["ethrex", "--config", file.path().to_str().unwrap()])
                .unwrap();
        let o = &cli.opts;

        assert_eq!(
            o.network,
            Some(Network::PublicNetwork(PublicNetwork::Sepolia))
        );
        assert_eq!(o.datadir, PathBuf::from("/var/lib/ethrex"));
        assert_eq!(o.dev, dev_flag);
        assert_eq!(o.log_level, Level::DEBUG);
        assert_eq!(o.log_color, LogColor::Never);
        assert_eq!(o.log_dir, Some(PathBuf::from("/var/log/ethrex")));
        assert!(o.no_migrate);
        assert!(o.skip_genesis_validation);
        assert!(o.verify_database);
        assert!(o.precompute_witnesses);
        assert_eq!(o.max_reorg_depth, Some(64));
        assert!(o.no_precompile_cache);
        assert!(o.no_bal_parallel_exec);
        assert!(o.no_bal_prefetch);
        assert!(o.no_bal_parallel_trie);

        assert_eq!(o.mempool_max_size, 25_000);
        assert_eq!(o.mempool_min_tip, 2_000_000);
        assert!(o.mempool_private);
        assert_eq!(o.mempool_price_bump, 15);
        assert_eq!(o.mempool_blob_price_bump, 120);
        assert_eq!(o.mempool_gap_admit_occupancy_threshold, 75);
        assert_eq!(o.mempool_max_queued_txs_per_account, 32);

        assert_eq!(o.storage_backend, Some(StorageBackendArg::Ethrexdb));
        assert_eq!(o.history_cache_size, Some(1_073_741_824));
        assert_eq!(o.code_cache_size, Some(536_870_912));

        assert_eq!(o.syncmode, SyncMode::Full);
        assert_eq!(o.history_chain, HistoryChain::Block(22_000_000));
        assert_eq!(o.history_transactions, 50_000);

        assert!(o.p2p_disabled);
        assert_eq!(o.p2p_addr.as_deref(), Some("0.0.0.0"));
        assert_eq!(o.nat_extip.as_deref(), Some("203.0.113.10"));
        assert_eq!(o.p2p_port, "30304");
        assert_eq!(o.discovery_port, "30305");
        assert!(!o.discv4_enabled);
        assert!(!o.discv5_enabled);
        assert_eq!(o.bootnodes.len(), 1);
        assert_eq!(o.target_peers, 80);
        assert_eq!(o.tx_broadcasting_time_interval, 500);
        assert!((o.lookup_interval - 250.5).abs() < f64::EPSILON);
        assert!(o.blob_sampling);
        assert!(o.blob_eager_provider);

        assert_eq!(o.http_addr, "0.0.0.0");
        assert_eq!(o.http_port, "9545");
        assert_eq!(
            o.http_api,
            vec![
                RpcNamespace::Eth,
                RpcNamespace::Net,
                RpcNamespace::Web3,
                RpcNamespace::Debug
            ]
        );
        assert_eq!(o.rpc_gas_cap, 25_000_000);
        assert!(o.ws_enabled);
        assert_eq!(o.ws_addr.as_deref(), Some("127.0.0.1"));
        assert_eq!(o.ws_port.as_deref(), Some("9546"));
        assert_eq!(o.ipc_path, Some(PathBuf::from("/tmp/ethrex.ipc")));
        assert_eq!(o.rpc_max_blocks_per_filter, 500);
        assert_eq!(o.rpc_max_logs_per_response, 10_000);
        assert_eq!(o.rpc_max_log_query_work, 100_000);
        assert_eq!(o.rpc_log_query_work_budget, 500_000);
        assert_eq!(o.authrpc_addr, "127.0.0.1");
        assert_eq!(o.authrpc_port, "9551");
        assert_eq!(o.authrpc_jwtsecret, "/etc/ethrex/jwt.hex");
        assert_eq!(o.authrpc_max_inflight_body_size, 268_435_456);

        assert!(o.metrics_enabled);
        assert_eq!(o.metrics_addr, "127.0.0.1");
        assert_eq!(o.metrics_port, "9191");
        assert!(o.metrics_profiling);

        assert_eq!(o.extra_data, "custom-builder");
        assert_eq!(o.gas_limit, 45_000_000);
        assert_eq!(o.max_blobs_per_block, Some(6));

        assert_eq!(
            runtime,
            Some(RuntimeConfig {
                rayon_threads: Some(6),
                tokio_threads: Some(4),
            })
        );
    }

    #[test]
    fn cli_flags_override_toml_values() {
        let toml = r#"
[node]
network = "sepolia"
datadir = "/var/lib/ethrex-toml"
log_level = "debug"

[storage]
backend = "ethrexdb-pure"

[sync]
mode = "full"
history_chain = "postmerge"

[p2p]
port = 30304
discv4 = false

[rpc]
http_addr = "0.0.0.0"
http_port = 9545
http_api = ["eth", "debug"]

[metrics]
enabled = true
port = 9191
"#;
        let file = write_temp_config(toml);
        let (cli, _) = CLI::try_parse_from_with_config([
            "ethrex",
            "--config",
            file.path().to_str().unwrap(),
            "--network",
            "hoodi",
            "--datadir",
            "/tmp/cli-override",
            "--log.level",
            "warn",
            "--storage-backend",
            "ethrexdb",
            "--syncmode",
            "snap",
            "--history.chain",
            "off",
            "--p2p.port",
            "30399",
            "--p2p.discv4",
            "true",
            "--http.port",
            "8546",
            "--http.api",
            "eth,admin",
            "--metrics.profiling",
        ])
        .unwrap();
        let o = &cli.opts;

        assert_eq!(
            o.network,
            Some(Network::PublicNetwork(PublicNetwork::Hoodi))
        );
        assert_eq!(o.datadir, PathBuf::from("/tmp/cli-override"));
        assert_eq!(o.log_level, Level::WARN);
        assert_eq!(o.storage_backend, Some(StorageBackendArg::Ethrexdb));
        assert_eq!(o.syncmode, SyncMode::Snap);
        assert_eq!(o.history_chain, HistoryChain::Off);
        assert_eq!(o.p2p_port, "30399");
        assert!(o.discv4_enabled);
        // Unoverridden TOML values remain in effect:
        assert_eq!(o.http_addr, "0.0.0.0");
        assert_eq!(o.http_port, "8546");
        assert_eq!(o.http_api, vec![RpcNamespace::Eth, RpcNamespace::Admin]);
        // `metrics.enabled = true` from TOML satisfies CLI `--metrics.profiling`:
        assert!(o.metrics_enabled);
        assert_eq!(o.metrics_port, "9191");
        assert!(o.metrics_profiling);
    }

    #[test]
    fn toml_snap_version_applies_unless_set_on_the_cli() {
        for (raw, from_toml, cli_flag, from_cli) in [
            ("auto", SnapVersion::Auto, "2", SnapVersion::V2),
            ("1", SnapVersion::V1, "2", SnapVersion::V2),
            ("2", SnapVersion::V2, "auto", SnapVersion::Auto),
        ] {
            let file = write_temp_config(&format!("[sync]\nsnap_version = \"{raw}\"\n"));
            let path = file.path().to_str().unwrap();

            let (cli, _) = CLI::try_parse_from_with_config(["ethrex", "--config", path]).unwrap();
            assert_eq!(cli.opts.snap_version, from_toml, "snap_version = {raw:?}");

            let (cli, _) = CLI::try_parse_from_with_config([
                "ethrex",
                "--config",
                path,
                "--snap-version",
                cli_flag,
            ])
            .unwrap();
            assert_eq!(
                cli.opts.snap_version, from_cli,
                "--snap-version {cli_flag} over snap_version = {raw:?}"
            );
        }

        let bad = write_temp_config("[sync]\nsnap_version = \"snap2\"\n");
        let Err(err) =
            CLI::try_parse_from_with_config(["ethrex", "--config", bad.path().to_str().unwrap()])
        else {
            panic!("an unknown snap version must be rejected");
        };
        let msg = format!("{err:#}");
        assert!(msg.contains("sync.snap_version"), "{msg}");
    }

    #[test]
    fn toml_ws_enabled_allows_cli_ws_addr_and_port() {
        let toml = r#"
[rpc]
ws_enabled = true
"#;
        let file = write_temp_config(toml);
        let (cli, _) = CLI::try_parse_from_with_config([
            "ethrex",
            "--config",
            file.path().to_str().unwrap(),
            "--ws.addr",
            "0.0.0.0",
            "--ws.port",
            "8546",
        ])
        .unwrap();
        assert!(cli.opts.ws_enabled);
        assert_eq!(cli.opts.ws_addr.as_deref(), Some("0.0.0.0"));
        assert_eq!(cli.opts.ws_port.as_deref(), Some("8546"));
    }

    #[test]
    fn cross_field_validation_rejects_profiling_and_ws_without_enable() {
        // Without --config:
        assert!(CLI::try_parse_from_with_config(["ethrex", "--metrics.profiling"]).is_err());
        assert!(CLI::try_parse_from_with_config(["ethrex", "--ws.port", "8546"]).is_err());
        assert!(CLI::try_parse_from_with_config(["ethrex", "--ws.addr", "0.0.0.0"]).is_err());

        // Inside ethrex.toml:
        let bad_profiling = write_temp_config("[metrics]\nprofiling = true\n");
        assert!(
            CLI::try_parse_from_with_config([
                "ethrex",
                "--config",
                bad_profiling.path().to_str().unwrap()
            ])
            .is_err()
        );

        let bad_ws = write_temp_config("[rpc]\nws_port = 8546\n");
        assert!(
            CLI::try_parse_from_with_config([
                "ethrex",
                "--config",
                bad_ws.path().to_str().unwrap()
            ])
            .is_err()
        );
    }

    #[test]
    fn unknown_fields_fail_closed() {
        for bad_toml in [
            "[unknown_section]\nfoo = 1\n",
            "[node]\nnettwork = \"mainnet\"\n",
            "[storage]\ncache_size = 123\n",
            "[rpc]\nhttp_ports = 8545\n",
            "[metrics]\nprof = true\n",
            "[runtime]\nthreads = 4\n",
        ] {
            let err = EthrexConfig::from_toml_str(bad_toml).expect_err(&format!(
                "expected unknown field rejection for:\n{bad_toml}"
            ));
            let msg = format!("{err:#}");
            assert!(
                msg.contains("unknown field"),
                "expected 'unknown field' in error, got: {msg}"
            );
        }

        // Non-table top-level entries (including positional arrays for sections) must fail closed:
        for bad_top_level in [
            "unknown_top_level = 1\n",
            "runtime = [8, 4]\n",
            "node = [\"mainnet\"]\n",
        ] {
            let err = EthrexConfig::from_toml_str(bad_top_level).expect_err(&format!(
                "expected top-level table rejection for:\n{bad_top_level}"
            ));
            let msg = format!("{err:#}");
            assert!(
                msg.contains("expected a TOML table section"),
                "expected table section error, got: {msg}"
            );
        }
    }

    #[test]
    fn invalid_values_and_ranges_fail_closed() {
        for (label, bad_toml) in [
            ("empty network", "[node]\nnetwork = \"   \"\n"),
            ("empty datadir", "[node]\ndatadir = \"\"\n"),
            ("bad log_level", "[node]\nlog_level = \"verbose\"\n"),
            ("bad log_color", "[node]\nlog_color = \"rainbow\"\n"),
            (
                "gap threshold > 100",
                "[mempool]\ngap_admit_occupancy_threshold = 101\n",
            ),
            ("bad storage backend", "[storage]\nbackend = \"sqlite\"\n"),
            ("bad sync mode", "[sync]\nmode = \"warp\"\n"),
            ("bad snap version", "[sync]\nsnap_version = \"3\"\n"),
            ("bad history chain", "[sync]\nhistory_chain = \"ancient\"\n"),
            ("bad bootnode", "[p2p]\nbootnodes = [\"not-an-enode\"]\n"),
            (
                "zero tx broadcast interval",
                "[p2p]\ntx_broadcasting_interval_ms = 0\n",
            ),
            ("zero lookup interval", "[p2p]\nlookup_interval_ms = 0.0\n"),
            ("nan lookup interval", "[p2p]\nlookup_interval_ms = nan\n"),
            ("empty http_api", "[rpc]\nhttp_api = []\n"),
            (
                "engine in http_api",
                "[rpc]\nhttp_api = [\"eth\", \"engine\"]\n",
            ),
            ("unknown http_api", "[rpc]\nhttp_api = [\"bogus\"]\n"),
            (
                "zero log query work budget",
                "[rpc]\nlog_query_work_budget = 0\n",
            ),
            (
                "authrpc inflight below 128 MiB",
                "[rpc]\nauthrpc_max_inflight_body_size = 1048576\n",
            ),
            ("port overflow", "[rpc]\nhttp_port = 70000\n"),
            ("zero max_blobs", "[builder]\nmax_blobs = 0\n"),
            (
                "extra_data > 32 ASCII bytes",
                "[builder]\nextra_data = \"123456789012345678901234567890123\"\n",
            ),
            (
                "extra_data > 32 UTF-8 bytes",
                "[builder]\nextra_data = \"éééééééééééééééé!\"\n",
            ),
            (
                "mempool max_size overflow bound",
                "[mempool]\nmax_size = 999999999\n",
            ),
            ("zero rayon_threads", "[runtime]\nrayon_threads = 0\n"),
            (
                "excessive rayon_threads",
                "[runtime]\nrayon_threads = 99999\n",
            ),
            ("zero tokio_threads", "[runtime]\ntokio_threads = 0\n"),
            (
                "excessive tokio_threads",
                "[runtime]\ntokio_threads = 99999\n",
            ),
        ] {
            assert!(
                EthrexConfig::from_toml_str(bad_toml).is_err(),
                "expected validation failure for {label}"
            );
        }
    }

    #[test]
    fn missing_config_file_returns_clear_error() {
        let Err(err) = CLI::try_parse_from_with_config([
            "ethrex",
            "--config",
            "/nonexistent/path/ethrex.toml",
        ]) else {
            panic!("expected error for missing config file");
        };
        let msg = format!("{err:#}");
        assert!(msg.contains("failed to read config file"), "{msg}");
        assert!(msg.contains("/nonexistent/path/ethrex.toml"), "{msg}");
    }

    #[test]
    fn removedb_subcommand_inherits_config_datadir_unless_overridden() {
        let file = write_temp_config("[node]\ndatadir = \"/var/lib/ethrex-configured\"\n");

        let (cli, _) = CLI::try_parse_from_with_config([
            "ethrex",
            "--config",
            file.path().to_str().unwrap(),
            "removedb",
        ])
        .unwrap();
        match cli.command {
            Some(Subcommand::RemoveDB { datadir, .. }) => {
                assert_eq!(datadir, PathBuf::from("/var/lib/ethrex-configured"));
            }
            _ => panic!("expected RemoveDB subcommand"),
        }

        let (cli_override, _) = CLI::try_parse_from_with_config([
            "ethrex",
            "--config",
            file.path().to_str().unwrap(),
            "removedb",
            "--datadir",
            "/tmp/explicit-removedb",
        ])
        .unwrap();
        match cli_override.command {
            Some(Subcommand::RemoveDB { datadir, .. }) => {
                assert_eq!(datadir, PathBuf::from("/tmp/explicit-removedb"));
            }
            _ => panic!("expected RemoveDB subcommand"),
        }
    }

    #[test]
    fn env_vars_override_toml_while_cli_overrides_env_vars() {
        const CHILD_ENV: &str = "ETHREX_TEST_CONFIG_ENV_PRECEDENCE_CHILD";
        if std::env::var_os(CHILD_ENV).is_some() {
            let file = write_temp_config(
                r#"
[node]
network = "sepolia"

[rpc]
http_port = 9545

[metrics]
enabled = true
"#,
            );
            let cfg_path = file.path().to_str().unwrap();

            // Env vars override ethrex.toml:
            // ETHREX_HTTP_PORT=9999 overrides rpc.http_port=9545,
            // ETHREX_METRICS=false overrides metrics.enabled=true,
            // ETHREX_NETWORK=hoodi overrides node.network="sepolia".
            let (cli_env, _) =
                CLI::try_parse_from_with_config(["ethrex", "--config", cfg_path]).unwrap();
            assert_eq!(cli_env.opts.http_port, "9999");
            assert!(!cli_env.opts.metrics_enabled);
            assert_eq!(
                cli_env.opts.network,
                Some(Network::PublicNetwork(PublicNetwork::Hoodi))
            );

            // Explicit CLI flag overrides both env var and ethrex.toml:
            let (cli_flag, _) = CLI::try_parse_from_with_config([
                "ethrex",
                "--config",
                cfg_path,
                "--http.port",
                "8888",
                "--metrics",
            ])
            .unwrap();
            assert_eq!(cli_flag.opts.http_port, "8888");
            assert!(cli_flag.opts.metrics_enabled);
            return;
        }

        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .arg("--exact")
            .arg("config::tests::env_vars_override_toml_while_cli_overrides_env_vars")
            .arg("--nocapture")
            .env(CHILD_ENV, "1")
            .env("ETHREX_HTTP_PORT", "9999")
            .env("ETHREX_METRICS", "false")
            .env("ETHREX_NETWORK", "hoodi")
            .status()
            .expect("spawn child test process");
        assert!(
            status.success(),
            "child env precedence test failed with status {status}"
        );
    }

    #[test]
    fn effective_validation_rejects_oversized_extra_data_and_invalid_cli_intervals() {
        // 32 bytes exact is allowed:
        let exact_32 = "a".repeat(MAX_EXTRA_DATA_BYTES);
        assert!(
            CLI::try_parse_from_with_config(["ethrex", "--builder.extra-data", &exact_32]).is_ok()
        );

        // 33 ASCII bytes rejected on CLI:
        let too_long_ascii = "a".repeat(MAX_EXTRA_DATA_BYTES + 1);
        assert!(
            CLI::try_parse_from_with_config(["ethrex", "--builder.extra-data", &too_long_ascii])
                .is_err()
        );

        // 17 multibyte UTF-8 chars = 34 bytes > 32 bytes rejected on CLI:
        let too_long_utf8 = "é".repeat(17);
        assert!(
            CLI::try_parse_from_with_config(["ethrex", "--builder.extra-data", &too_long_utf8])
                .is_err()
        );

        // CLI overrides with invalid intervals are rejected even without --config:
        assert!(
            CLI::try_parse_from_with_config(["ethrex", "--p2p.tx-broadcasting-interval", "0"])
                .is_err()
        );
        assert!(CLI::try_parse_from_with_config(["ethrex", "--p2p.lookup-interval", "0"]).is_err());
        assert!(
            CLI::try_parse_from_with_config(["ethrex", "--p2p.lookup-interval", "NaN"]).is_err()
        );
        assert!(
            CLI::try_parse_from_with_config(["ethrex", "--p2p.lookup-interval", "inf"]).is_err()
        );
    }

    #[test]
    fn storage_ethrexdb_and_self_heal_sections_parse_and_validate() {
        let toml = r#"
[storage]
backend = "ethrexdb"

[storage.ethrexdb]
cache_bytes = 4294967296
workers = 8
io_backend = "posix"
direct_io = false
code_slab = true
code_slab_path = "/var/lib/ethrex-code/code.slab"
lidx = true
auto_sflt = false
sflt_path = "/var/lib/ethrex-sflt/custom.sflt"
pin_base_snapshot = true
flat_cache_mib = 1024
tight_stream = true
ira_arena = false

[storage.self_heal]
auto_reset_on_mismatch = true
auto_reset_on_corrupt = false
max_boot_failures = 5
data_epoch = "v2-2026"
"#;
        let file = write_temp_config(toml);
        let (cli, _) =
            CLI::try_parse_from_with_config(["ethrex", "--config", file.path().to_str().unwrap()])
                .unwrap();

        let edb = &cli.opts.ethrexdb_config;
        assert_eq!(edb.cache_bytes, Some(4_294_967_296));
        assert_eq!(edb.workers, Some(8));
        assert_eq!(
            edb.io_backend,
            Some(ethrex_storage::EthrexDbIoBackend::Posix)
        );
        assert_eq!(edb.direct_io, Some(false));
        assert_eq!(edb.code_slab, Some(true));
        assert_eq!(
            edb.code_slab_path,
            Some(PathBuf::from("/var/lib/ethrex-code/code.slab"))
        );
        assert_eq!(edb.lidx, Some(true));
        assert_eq!(edb.auto_sflt, Some(false));
        assert_eq!(
            edb.sflt_path,
            Some(PathBuf::from("/var/lib/ethrex-sflt/custom.sflt"))
        );
        assert_eq!(edb.pin_base_snapshot, Some(true));
        assert_eq!(edb.flat_cache_mib, Some(1024));
        assert_eq!(edb.tight_stream, Some(true));
        assert_eq!(edb.ira_arena, Some(false));

        let sh = &cli.opts.self_heal_config;
        assert_eq!(sh.auto_reset_on_mismatch, Some(true));
        assert_eq!(sh.auto_reset_on_corrupt, Some(false));
        assert_eq!(sh.max_boot_failures, Some(5));
        assert_eq!(sh.data_epoch.as_deref(), Some("v2-2026"));

        // Verify self_heal_config flows into resolve_l1_storage_policy_with_config when env absent:
        let tmp_dir = tempfile::tempdir().unwrap();
        let policy = crate::labs_self_heal::resolve_l1_storage_policy_with_config(
            tmp_dir.path(),
            false,
            Some("ethrexdb"),
            &SyncMode::Snap,
            false,
            sh,
        )
        .unwrap();
        assert!(policy.auto_reset_on_mismatch);
        assert!(!policy.auto_reset_on_corrupt);
        assert_eq!(policy.max_boot_failures, 5);
        assert_eq!(policy.data_epoch.as_deref(), Some("v2-2026"));
    }

    #[test]
    fn storage_ethrexdb_and_self_heal_invalid_values_and_arrays_fail_closed() {
        for (label, bad_toml) in [
            ("unknown ethrexdb key", "[storage.ethrexdb]\nunknown = 1\n"),
            (
                "unknown self_heal key",
                "[storage.self_heal]\nunknown = true\n",
            ),
            (
                "array-shaped storage.ethrexdb",
                "[storage]\nethrexdb = [1, 2]\n",
            ),
            (
                "array-shaped storage.self_heal",
                "[storage]\nself_heal = [true, false]\n",
            ),
            ("zero cache_bytes", "[storage.ethrexdb]\ncache_bytes = 0\n"),
            ("zero workers", "[storage.ethrexdb]\nworkers = 0\n"),
            ("excessive workers", "[storage.ethrexdb]\nworkers = 256\n"),
            (
                "bad io_backend",
                "[storage.ethrexdb]\nio_backend = \"async-magic\"\n",
            ),
            (
                "conflicting posix + direct_io",
                "[storage.ethrexdb]\nio_backend = \"posix\"\ndirect_io = true\n",
            ),
            (
                "conflicting uring-buffered + direct_io",
                "[storage.ethrexdb]\nio_backend = \"uring-buffered\"\ndirect_io = true\n",
            ),
            (
                "conflicting uring-direct + direct_io=false",
                "[storage.ethrexdb]\nio_backend = \"uring-direct\"\ndirect_io = false\n",
            ),
            (
                "empty code_slab_path",
                "[storage.ethrexdb]\ncode_slab_path = \"   \"\n",
            ),
            ("empty sflt_path", "[storage.ethrexdb]\nsflt_path = \"\"\n"),
            (
                "excessive flat_cache_mib",
                "[storage.ethrexdb]\nflat_cache_mib = 2000000\n",
            ),
            (
                "zero max_boot_failures",
                "[storage.self_heal]\nmax_boot_failures = 0\n",
            ),
            (
                "empty data_epoch",
                "[storage.self_heal]\ndata_epoch = \"   \"\n",
            ),
        ] {
            assert!(
                EthrexConfig::from_toml_str(bad_toml).is_err(),
                "expected validation failure for {label}"
            );
        }
    }

    #[test]
    fn self_heal_env_vars_override_toml_values() {
        const CHILD_ENV: &str = "ETHREX_TEST_SELF_HEAL_ENV_OVERRIDE_CHILD";
        if std::env::var_os(CHILD_ENV).is_some() {
            let sh = SelfHealConfig {
                auto_reset_on_mismatch: Some(true),
                auto_reset_on_corrupt: Some(true),
                max_boot_failures: Some(9),
                data_epoch: Some("from-toml".to_string()),
            };
            let tmp_dir = tempfile::tempdir().unwrap();
            let policy = crate::labs_self_heal::resolve_l1_storage_policy_with_config(
                tmp_dir.path(),
                false,
                Some("ethrexdb"),
                &SyncMode::Snap,
                false,
                &sh,
            )
            .unwrap();
            assert!(!policy.auto_reset_on_mismatch);
            assert!(!policy.auto_reset_on_corrupt);
            assert_eq!(policy.max_boot_failures, 2);
            assert_eq!(policy.data_epoch.as_deref(), Some("from-env"));
            return;
        }

        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .arg("--exact")
            .arg("config::tests::self_heal_env_vars_override_toml_values")
            .env(CHILD_ENV, "1")
            .env("ETHREX_AUTO_RESET_ON_MISMATCH", "0")
            .env("ETHREX_AUTO_RESET_ON_CORRUPT", "0")
            .env("ETHREX_MAX_BOOT_FAILURES", "2")
            .env("ETHREX_DATA_EPOCH", "from-env")
            .status()
            .expect("spawn child test process");
        assert!(
            status.success(),
            "child self-heal env override test failed with status {status}"
        );
    }

    #[cfg(not(feature = "dev"))]
    #[test]
    fn dev_mode_rejected_when_dev_feature_disabled() {
        let file = write_temp_config("[node]\ndev = true\n");
        assert!(
            CLI::try_parse_from_with_config(["ethrex", "--config", file.path().to_str().unwrap()])
                .is_err()
        );
        assert!(CLI::try_parse_from_with_config(["ethrex", "--dev"]).is_err());
    }

    #[cfg(feature = "partial")]
    #[test]
    fn partial_subcommand_validates_effective_options_and_rejects_config() {
        const CHILD_ENV: &str = "ETHREX_TEST_PSN_NESTED_OVERRIDE_CHILD";
        if std::env::var_os(CHILD_ENV).is_some() {
            // Nested CLI flag overrides an invalid root env var for `psn`.
            assert!(
                CLI::try_parse_from_with_config([
                    "ethrex",
                    "psn",
                    "--beacon.url",
                    "http://localhost:5052",
                    "--p2p.tx-broadcasting-interval",
                    "500",
                ])
                .is_ok()
            );
            return;
        }

        assert!(
            CLI::try_parse_from_with_config([
                "ethrex",
                "psn",
                "--beacon.url",
                "http://localhost:5052",
                "--ws.port",
                "8546",
            ])
            .is_err()
        );
        let file = write_temp_config("[node]\nnetwork = \"mainnet\"\n");
        assert!(
            CLI::try_parse_from_with_config([
                "ethrex",
                "--config",
                file.path().to_str().unwrap(),
                "psn",
                "--beacon.url",
                "http://localhost:5052",
            ])
            .is_err()
        );

        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .arg("--exact")
            .arg("config::tests::partial_subcommand_validates_effective_options_and_rejects_config")
            .env(CHILD_ENV, "1")
            .env("ETHREX_P2P_TX_BROADCASTING_INTERVAL", "0")
            .status()
            .expect("spawn child test process");
        assert!(
            status.success(),
            "child psn nested override test failed with status {status}"
        );
    }

    #[test]
    fn deprecated_env_report_empty_when_no_legacy_vars_set() {
        let report = inspect_deprecated_env_vars_with(|_| None);
        assert!(report.active.is_empty());
        assert!(report.migration_toml_snippet.is_none());
    }

    #[test]
    fn deprecated_env_report_generates_valid_round_tripping_toml_for_all_migrated_vars() {
        use std::collections::HashMap;
        let mut env: HashMap<&str, OsString> = HashMap::from([
            ("ETHREXDB_CACHE_BYTES", OsString::from("4294967296")),
            ("ETHREXDB_WORKERS", OsString::from("6")),
            ("ETHREXDB_IO_BACKEND", OsString::from("posix")),
            ("ETHREXDB_DIRECT_IO", OsString::from("0")),
            ("ETHREXDB_CODE_SLAB", OsString::from("1")),
            (
                "ETHREXDB_CODE_SLAB_PATH",
                // Leading/trailing whitespace is preserved by the backend and MUST NOT be trimmed!
                OsString::from(" /var/lib/ethrex code/\"slab\"\\code.slab "),
            ),
            ("ETHREXDB_LIDX", OsString::from("true")),
            ("ETHREXDB_AUTO_SFLT", OsString::from("no")),
            (
                "ETHREXDB_SFLT_PATH",
                OsString::from("/var/lib/ethrex/custom.sflt"),
            ),
            ("ETHREXDB_PIN_BASE_SNAPSHOT", OsString::from("false")),
            ("ETHREXDB_FLAT_CACHE_MIB", OsString::from("1024")),
            ("ETHREXDB_TIGHT_STREAM", OsString::from("on")),
            ("ETHREX_IRA_ARENA", OsString::from("1")),
            ("ETHREX_AUTO_RESET_ON_MISMATCH", OsString::from("false")),
            ("ETHREX_AUTO_RESET_ON_CORRUPT", OsString::from("1")),
            ("ETHREX_MAX_BOOT_FAILURES", OsString::from("5")),
            ("ETHREX_DATA_EPOCH", OsString::from("v2-mainnet")),
            ("ETHREX_ROCKSDB_STATISTICS", OsString::from("1")),
            // Non-deprecated standard CLI/operational vars must NOT appear in report:
            ("ETHREX_NETWORK", OsString::from("mainnet")),
            ("ETHREX_HTTP_PORT", OsString::from("8545")),
            ("RUST_LOG", OsString::from("info")),
            ("RAYON_NUM_THREADS", OsString::from("8")),
        ]);

        let report = inspect_deprecated_env_vars_with(|k| env.get(k).cloned());
        assert_eq!(report.active.len(), 18, "expected 17 migrated + 1 RocksDB");
        assert!(report.active.iter().all(|e| !matches!(
            e.env_var,
            "ETHREX_NETWORK" | "ETHREX_HTTP_PORT" | "RUST_LOG"
        )));

        let snippet = report
            .migration_toml_snippet
            .as_deref()
            .expect("expected migration TOML snippet");
        // Snippet MUST parse AND validate cleanly through `EthrexConfig::from_toml_str`!
        let parsed = EthrexConfig::from_toml_str(snippet)
            .unwrap_or_else(|e| panic!("snippet must parse cleanly:\n{snippet}\nerr: {e:#}"));
        parsed
            .validate()
            .unwrap_or_else(|e| panic!("snippet must validate cleanly:\n{snippet}\nerr: {e:#}"));
        assert_eq!(parsed.storage.ethrexdb.cache_bytes, Some(4_294_967_296));
        assert_eq!(parsed.storage.ethrexdb.workers, Some(6));
        assert_eq!(parsed.storage.ethrexdb.io_backend.as_deref(), Some("posix"));
        assert_eq!(parsed.storage.ethrexdb.direct_io, Some(false));
        assert_eq!(parsed.storage.ethrexdb.code_slab, Some(true));
        assert_eq!(
            parsed.storage.ethrexdb.code_slab_path,
            Some(PathBuf::from(" /var/lib/ethrex code/\"slab\"\\code.slab "))
        );
        assert_eq!(parsed.storage.ethrexdb.lidx, Some(true));
        assert_eq!(parsed.storage.ethrexdb.auto_sflt, Some(false));
        assert_eq!(
            parsed.storage.ethrexdb.sflt_path,
            Some(PathBuf::from("/var/lib/ethrex/custom.sflt"))
        );
        assert_eq!(parsed.storage.ethrexdb.pin_base_snapshot, Some(false));
        assert_eq!(parsed.storage.ethrexdb.flat_cache_mib, Some(1024));
        assert_eq!(parsed.storage.ethrexdb.tight_stream, Some(true));
        assert_eq!(parsed.storage.ethrexdb.ira_arena, Some(true));
        assert_eq!(parsed.storage.self_heal.auto_reset_on_mismatch, Some(false));
        assert_eq!(parsed.storage.self_heal.auto_reset_on_corrupt, Some(true));
        assert_eq!(parsed.storage.self_heal.max_boot_failures, Some(5));
        assert_eq!(
            parsed.storage.self_heal.data_epoch.as_deref(),
            Some("v2-mainnet")
        );

        // Conflicting `ETHREXDB_IO_BACKEND=posix` + `ETHREXDB_DIRECT_IO=1` must STILL produce a
        // valid snippet (on Linux via conflict comment; on non-Linux via Linux-only comment):
        env.insert("ETHREXDB_DIRECT_IO", OsString::from("1"));
        let conflict_report = inspect_deprecated_env_vars_with(|k| env.get(k).cloned());
        let conflict_snippet = conflict_report
            .migration_toml_snippet
            .as_deref()
            .expect("conflict snippet");
        #[cfg(target_os = "linux")]
        assert!(conflict_snippet.contains("# direct_io = true"));
        #[cfg(not(target_os = "linux"))]
        assert!(conflict_snippet.contains("# direct_io = <manual migration required"));
        let conflict_parsed = EthrexConfig::from_toml_str(conflict_snippet)
            .expect("conflict snippet must still parse");
        conflict_parsed
            .validate()
            .expect("conflict snippet must still validate");

        // Case-sensitive legacy bool (`ETHREXDB_PIN_BASE_SNAPSHOT=True`) MUST NOT silently flip
        // `false -> true`, and 300 consecutive quotes MUST NOT panic in overflow-checked builds:
        let many_quotes = "\"".repeat(300);
        let edge_report = inspect_deprecated_env_vars_with(|k| match k {
            "ETHREXDB_PIN_BASE_SNAPSHOT" => Some(OsString::from("True")),
            "ETHREXDB_AUTO_SFLT" => Some(OsString::from("YES")),
            "ETHREX_DATA_EPOCH" => Some(OsString::from(&many_quotes)),
            _ => None,
        });
        let edge_snippet = edge_report.migration_toml_snippet.as_deref().unwrap();
        assert!(edge_snippet.contains("# pin_base_snapshot = <manual migration required"));
        assert!(edge_snippet.contains("auto_sflt = true"));
        let edge_parsed = EthrexConfig::from_toml_str(edge_snippet).expect("300-quote snippet");
        edge_parsed.validate().expect("300-quote validate");
        assert_eq!(
            edge_parsed.storage.self_heal.data_epoch.as_deref(),
            Some(many_quotes.as_str())
        );

        // Legacy RocksDB vars alone produce no TOML snippet:
        let rocks_only = inspect_deprecated_env_vars_with(|k| {
            (k == "ETHREX_ROCKSDB_RIBBON_FILTER").then(|| OsString::from("1"))
        });
        assert_eq!(rocks_only.active.len(), 1);
        assert_eq!(
            rocks_only.active[0].category,
            DeprecatedEnvCategory::LegacyRocksDb
        );
        assert!(rocks_only.migration_toml_snippet.is_none());

        // Invalid / empty / newline-bearing values still produce syntactically valid commented TOML
        // (no comment-injection breakout):
        let bad_report = inspect_deprecated_env_vars_with(|k| match k {
            "ETHREXDB_WORKERS" => Some(OsString::from("999\n[node]\nnetwork = \"sepolia\"")),
            "ETHREX_DATA_EPOCH" => Some(OsString::from("   ")),
            "ETHREXDB_CACHE_BYTES" => Some(OsString::from("0")),
            _ => None,
        });
        assert_eq!(bad_report.active.len(), 3);
        let bad_snippet = bad_report.migration_toml_snippet.as_deref().unwrap();
        assert!(bad_snippet.contains("# workers = <manual migration required"));
        assert!(bad_snippet.contains("# cache_bytes = <manual migration required"));
        assert!(bad_snippet.contains("# data_epoch = <manual migration required"));
        let bad_parsed = EthrexConfig::from_toml_str(bad_snippet)
            .expect("commented invalid snippet must still be valid TOML");
        assert!(
            bad_parsed.node.network.is_none(),
            "newline inside invalid env var must never inject TOML sections"
        );
        bad_parsed
            .validate()
            .expect("commented invalid snippet must validate");

        // Verify registry uniqueness and once-per-process warning helper safety:
        let mut seen = std::collections::HashSet::new();
        for spec in DEPRECATED_ENV_VARS {
            assert!(
                seen.insert(spec.env_var),
                "duplicate deprecated env var {}",
                spec.env_var
            );
        }
        emit_deprecated_env_warnings(&report);
        emit_deprecated_env_warnings_once();
        emit_deprecated_env_warnings_once();
    }

    #[test]
    fn deprecated_env_io_backend_aliases_normalize_to_canonical_toml() {
        #[cfg(target_os = "linux")]
        {
            let r_direct = inspect_deprecated_env_vars_with(|k| {
                (k == "ETHREXDB_IO_BACKEND").then(|| OsString::from("direct"))
            });
            let s_direct = r_direct.migration_toml_snippet.as_deref().unwrap();
            assert!(s_direct.contains("io_backend = \"uring-direct\""));
            EthrexConfig::from_toml_str(s_direct)
                .unwrap()
                .validate()
                .unwrap();

            let r_buf = inspect_deprecated_env_vars_with(|k| {
                (k == "ETHREXDB_IO_BACKEND").then(|| OsString::from("buffered"))
            });
            let s_buf = r_buf.migration_toml_snippet.as_deref().unwrap();
            assert!(s_buf.contains("io_backend = \"uring-buffered\""));
            EthrexConfig::from_toml_str(s_buf)
                .unwrap()
                .validate()
                .unwrap();
        }
    }

    #[test]
    fn stream_section_parses_applies_cli_precedence_and_validates() {
        let toml = r#"
            [stream]
            enabled = true
            socket = "/tmp/toml-stream.sock"
            buffer_blocks = 512
            max_subscribers = 32
        "#;
        let file = write_temp_config(toml);

        // 1. TOML overrides defaults.
        let (cli, _) =
            CLI::try_parse_from_with_config(["ethrex", "--config", file.path().to_str().unwrap()])
                .expect("parse stream TOML");
        assert!(cli.opts.stream_enabled);
        assert_eq!(
            cli.opts.stream_socket.as_deref(),
            Some(Path::new("/tmp/toml-stream.sock"))
        );
        assert_eq!(cli.opts.stream_buffer_blocks, 512);
        assert_eq!(cli.opts.stream_max_subscribers, 32);

        // 2. Explicit CLI flags override TOML.
        let (cli_over, _) = CLI::try_parse_from_with_config([
            "ethrex",
            "--config",
            file.path().to_str().unwrap(),
            "--stream.socket",
            "/tmp/cli-stream.sock",
            "--stream.buffer-blocks",
            "128",
            "--stream.max-subscribers",
            "16",
        ])
        .expect("CLI overrides stream TOML");
        assert!(cli_over.opts.stream_enabled);
        assert_eq!(
            cli_over.opts.stream_socket.as_deref(),
            Some(Path::new("/tmp/cli-stream.sock"))
        );
        assert_eq!(cli_over.opts.stream_buffer_blocks, 128);
        assert_eq!(cli_over.opts.stream_max_subscribers, 16);

        // 3. Unknown field in [stream] fails closed.
        let bad_field = write_temp_config("[stream]\nunknown_key = true\n");
        assert!(EthrexConfig::from_file(bad_field.path()).is_err());

        // 4. Out-of-range buffer_blocks / max_subscribers / empty socket fail closed.
        let bad_buf = write_temp_config("[stream]\nbuffer_blocks = 0\n");
        assert!(EthrexConfig::from_file(bad_buf.path()).is_err());
        let bad_buf_hi = write_temp_config("[stream]\nbuffer_blocks = 99999\n");
        assert!(EthrexConfig::from_file(bad_buf_hi.path()).is_err());
        let bad_subs = write_temp_config("[stream]\nmax_subscribers = 0\n");
        assert!(EthrexConfig::from_file(bad_subs.path()).is_err());
        let bad_sock = write_temp_config("[stream]\nsocket = \"\"\n");
        assert!(EthrexConfig::from_file(bad_sock.path()).is_err());

        // 5. --datadir memory + --stream.enabled without --stream.socket fails closed.
        assert!(
            CLI::try_parse_from_with_config(["ethrex", "--datadir", "memory", "--stream.enabled",])
                .is_err()
        );

        // 6. Colliding --stream.socket and --ipcpath (including effective network-suffixed
        //    default & `./` alias) fails closed, while distinct base-dir ipcpath is allowed.
        assert!(
            CLI::try_parse_from_with_config([
                "ethrex",
                "--stream.enabled",
                "--stream.socket",
                "/tmp/same.sock",
                "--ipcpath",
                "/tmp/./same.sock",
            ])
            .is_err()
        );
        assert!(
            CLI::try_parse_from_with_config([
                "ethrex",
                "--network",
                "mainnet",
                "--datadir",
                "/tmp/my-ethrex",
                "--stream.enabled",
                "--ipcpath",
                "/tmp/my-ethrex/mainnet/./ethrex-stream.sock",
            ])
            .is_err()
        );
        assert!(
            CLI::try_parse_from_with_config([
                "ethrex",
                "--network",
                "mainnet",
                "--datadir",
                "/tmp/my-ethrex",
                "--stream.enabled",
                "--ipcpath",
                "/tmp/my-ethrex/ethrex-stream.sock",
            ])
            .is_ok()
        );
    }

    #[test]
    fn storage_backend_ethrexdb_pure_parses_from_toml_and_cli() {
        let mut file = tempfile::NamedTempFile::new().unwrap();
        std::io::Write::write_all(&mut file, b"[storage]\nbackend = \"ethrexdb-pure\"\n").unwrap();
        let (cli, _) =
            CLI::try_parse_from_with_config(["ethrex", "--config", file.path().to_str().unwrap()])
                .unwrap();
        assert_eq!(
            cli.opts.storage_backend,
            Some(StorageBackendArg::EthrexdbPure)
        );

        let (cli_override, _) = CLI::try_parse_from_with_config([
            "ethrex",
            "--config",
            file.path().to_str().unwrap(),
            "--storage-backend",
            "ethrexdb",
        ])
        .unwrap();
        assert_eq!(
            cli_override.opts.storage_backend,
            Some(StorageBackendArg::Ethrexdb)
        );

        let (cli_direct, _) =
            CLI::try_parse_from_with_config(["ethrex", "--storage-backend", "ethrexdb-pure"])
                .unwrap();
        assert_eq!(
            cli_direct.opts.storage_backend,
            Some(StorageBackendArg::EthrexdbPure)
        );

        // P0 #2 regression: standalone `removedb` without `--config` MUST inherit global
        // `--datadir` unless `removedb --datadir` is explicitly passed on the subcommand.
        let (cli_global_rm, _) = CLI::try_parse_from_with_config([
            "ethrex",
            "--datadir",
            "/tmp/global-removedb-target",
            "removedb",
            "--force",
        ])
        .unwrap();
        match cli_global_rm.command {
            Some(crate::cli::Subcommand::RemoveDB { datadir, force }) => {
                assert_eq!(datadir, PathBuf::from("/tmp/global-removedb-target"));
                assert!(force);
            }
            _ => panic!("expected RemoveDB subcommand"),
        }

        let (cli_sub_rm, _) = CLI::try_parse_from_with_config([
            "ethrex",
            "--datadir",
            "/tmp/global-removedb-ignored",
            "removedb",
            "--datadir",
            "/tmp/subcommand-removedb-override",
            "--force",
        ])
        .unwrap();
        match cli_sub_rm.command {
            Some(crate::cli::Subcommand::RemoveDB { datadir, .. }) => {
                assert_eq!(datadir, PathBuf::from("/tmp/subcommand-removedb-override"));
            }
            _ => panic!("expected RemoveDB subcommand"),
        }
    }

    #[test]
    fn auto_is_the_default_and_its_snapshot_source_comes_from_both() {
        let (cli, _) = CLI::try_parse_from_with_config(["ethrex"]).unwrap();
        assert_eq!(cli.opts.syncmode, SyncMode::Auto);
        assert_eq!(cli.opts.snapshot, Default::default());
        let file = write_temp_config(
            r#"[sync]
mode = "auto"
[sync.snapshot]
url = "https://file.example"
key = "file"
beacon_urls = ["https://one.example", "https://two.example"]
max_age_hours = 6
snap_sync_seconds = 900
trustless = true
"#,
        );
        let path = file.path().to_str().unwrap();
        let (cli, _) = CLI::try_parse_from_with_config(["ethrex", "--config", path]).unwrap();
        let found = cli.opts.snapshot;
        assert_eq!(found.url.as_deref(), Some("https://file.example"));
        assert_eq!(found.key.as_deref(), Some("file"));
        assert_eq!(found.beacon_urls.len(), 2);
        assert_eq!(found.max_age_hours, Some(6));
        assert_eq!(found.snap_sync_seconds, Some(900));
        assert_eq!(found.trustless, Some(true));
        let (cli, _) = CLI::try_parse_from_with_config([
            "ethrex",
            "--config",
            path,
            "--snapshot.url=https://flag.example",
            "--snapshot.key=flag",
            "--snapshot.beacon-url=https://three.example",
            "--snapshot.max-age=12",
            "--snapshot.snap-sync-seconds=1000",
            "--trustless=false",
        ])
        .unwrap();
        let found = cli.opts.snapshot;
        assert_eq!(found.url.as_deref(), Some("https://flag.example"));
        assert_eq!(found.key.as_deref(), Some("flag"));
        assert_eq!(found.beacon_urls, ["https://three.example"]);
        assert_eq!(found.max_age_hours, Some(12));
        assert_eq!(found.snap_sync_seconds, Some(1_000));
        assert_eq!(found.trustless, Some(false));
        let (cli, _) = CLI::try_parse_from_with_config(["ethrex", "--trustless"]).unwrap();
        assert_eq!(cli.opts.snapshot.trustless, Some(true));
        assert!(CLI::try_parse_from_with_config(["ethrex", "--snapshot.max-age=0"]).is_err());
        for wrong in ["max_age_hours = 0", "unknown = 1"] {
            let file = write_temp_config(&format!("[sync.snapshot]\n{wrong}\n"));
            let path = file.path().to_str().unwrap();
            assert!(CLI::try_parse_from_with_config(["ethrex", "--config", path]).is_err());
        }
    }

    #[test]
    fn witness_sync_mode_parses_via_toml_and_cli() {
        let file = write_temp_config("[sync]\nmode = \"witness\"\n");
        let (cli, _) =
            CLI::try_parse_from_with_config(["ethrex", "--config", file.path().to_str().unwrap()])
                .expect("parse witness mode from TOML");
        assert_eq!(cli.opts.syncmode, SyncMode::Witness);

        let (cli_flag, _) = CLI::try_parse_from_with_config(["ethrex", "--syncmode", "witness"])
            .expect("parse --syncmode witness");
        assert_eq!(cli_flag.opts.syncmode, SyncMode::Witness);

        // CLI overrides TOML cleanly.
        let (cli_override, _) = CLI::try_parse_from_with_config([
            "ethrex",
            "--config",
            file.path().to_str().unwrap(),
            "--syncmode",
            "full",
        ])
        .expect("CLI overrides witness mode");
        assert_eq!(cli_override.opts.syncmode, SyncMode::Full);
    }
}
