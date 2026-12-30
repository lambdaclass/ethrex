use std::net::IpAddr;
use std::path::PathBuf;
use std::time::Duration;

use clap::{Parser, ValueEnum};
use ethrex_rpc::DEFAULT_RPC_GAS_CAP;

/// Default head-refresh polling interval in milliseconds.
pub const DEFAULT_REFRESH_MS: u64 = 500;

/// On-disk storage backend selector for a read-only RPC replica.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, ValueEnum)]
pub enum StorageBackendChoice {
    /// Auto-detect EthrexDB (`ethrexdb.dat`) vs RocksDB (`CURRENT`) strictly read-only.
    #[default]
    Auto,
    /// Require an EthrexDB (`ethrexdb.dat`) datadir and fail closed on mismatch.
    #[value(name = "ethrexdb")]
    EthrexDb,
    /// Require a plain RocksDB (`CURRENT`, no EthrexDB state) datadir and fail closed on mismatch.
    #[value(name = "rocksdb")]
    RocksDb,
}

impl StorageBackendChoice {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::EthrexDb => "ethrexdb",
            Self::RocksDb => "rocksdb",
        }
    }
}

/// Command-line options for the standalone `ethrex-rpc-replica` binary.
#[derive(Debug, Clone, Parser)]
#[command(
    name = "ethrex-rpc-replica",
    version,
    about = "Read-only horizontal JSON-RPC replica sharing an on-disk EthrexDB or RocksDB datadir"
)]
pub struct CliOptions {
    /// Path to an existing Ethrex datadir to mount strictly read-only (`LOCK_SH`).
    #[arg(long = "datadir", value_name = "PATH")]
    pub datadir: PathBuf,

    /// Listening IP address for the read-only HTTP JSON-RPC server.
    #[arg(
        long = "http.addr",
        value_name = "ADDRESS",
        default_value = "127.0.0.1"
    )]
    pub http_addr: IpAddr,

    /// Listening TCP port for the read-only HTTP JSON-RPC server.
    #[arg(long = "http.port", value_name = "PORT", default_value_t = 8545)]
    pub http_port: u16,

    /// Storage backend layout to enforce when opening the shared datadir read-only.
    #[arg(
        long = "storage-backend",
        value_enum,
        value_name = "BACKEND",
        default_value_t = StorageBackendChoice::Auto
    )]
    pub storage_backend: StorageBackendChoice,

    /// Interval in milliseconds to poll the shared datadir for newer durable committed heads
    /// and atomically swap the read-only snapshot (`0` disables periodic refresh).
    #[arg(
        long = "refresh-ms",
        value_name = "MS",
        default_value_t = DEFAULT_REFRESH_MS
    )]
    pub refresh_ms: u64,

    /// Maximum gas allowed in simulation RPCs (`eth_call`, `eth_estimateGas`,
    /// `eth_createAccessList`). `0` disables the cap.
    #[arg(
        long = "rpc-gas-cap",
        value_name = "GAS",
        default_value_t = DEFAULT_RPC_GAS_CAP
    )]
    pub rpc_gas_cap: u64,

    /// Tracing log level (`error`, `warn`, `info`, `debug`, `trace`).
    #[arg(long = "log.level", value_name = "LEVEL", default_value = "info")]
    pub log_level: String,
}

/// Runtime configuration for [`crate::BoundRpcReplica`].
#[derive(Debug, Clone)]
pub struct ReplicaConfig {
    pub datadir: PathBuf,
    pub http_addr: IpAddr,
    pub http_port: u16,
    pub storage_backend: StorageBackendChoice,
    pub refresh_interval: Duration,
    pub rpc_gas_cap: u64,
}

impl From<CliOptions> for ReplicaConfig {
    fn from(opts: CliOptions) -> Self {
        Self {
            datadir: opts.datadir,
            http_addr: opts.http_addr,
            http_port: opts.http_port,
            storage_backend: opts.storage_backend,
            refresh_interval: Duration::from_millis(opts.refresh_ms),
            rpc_gas_cap: opts.rpc_gas_cap,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv4Addr;

    #[test]
    fn cli_defaults_match_contract() {
        let parsed = CliOptions::try_parse_from(["ethrex-rpc-replica", "--datadir", "/tmp/db"])
            .expect("parse minimal CLI options");
        assert_eq!(parsed.datadir, PathBuf::from("/tmp/db"));
        assert_eq!(parsed.http_addr, IpAddr::V4(Ipv4Addr::LOCALHOST));
        assert_eq!(parsed.http_port, 8545);
        assert_eq!(parsed.storage_backend, StorageBackendChoice::Auto);
        assert_eq!(parsed.refresh_ms, DEFAULT_REFRESH_MS);
        assert_eq!(parsed.rpc_gas_cap, DEFAULT_RPC_GAS_CAP);
        assert_eq!(parsed.log_level, "info");
    }

    #[test]
    fn cli_accepts_explicit_overrides() {
        let parsed = CliOptions::try_parse_from([
            "ethrex-rpc-replica",
            "--datadir",
            "/mnt/nvme/mainnet",
            "--http.addr",
            "0.0.0.0",
            "--http.port",
            "9545",
            "--storage-backend",
            "ethrexdb",
            "--refresh-ms",
            "250",
            "--rpc-gas-cap",
            "25000000",
            "--log.level",
            "debug",
        ])
        .expect("parse full CLI options");
        assert_eq!(parsed.http_addr, IpAddr::V4(Ipv4Addr::UNSPECIFIED));
        assert_eq!(parsed.http_port, 9545);
        assert_eq!(parsed.storage_backend, StorageBackendChoice::EthrexDb);
        assert_eq!(parsed.refresh_ms, 250);
        assert_eq!(parsed.rpc_gas_cap, 25_000_000);
        assert_eq!(parsed.log_level, "debug");
    }

    #[test]
    fn cli_rejects_unknown_backend() {
        let err = CliOptions::try_parse_from([
            "ethrex-rpc-replica",
            "--datadir",
            "/tmp/db",
            "--storage-backend",
            "memory",
        ]);
        assert!(err.is_err());
    }
}
