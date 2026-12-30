//! `ethrex fork`: zero-copy, cryptographically verified Ethereum fork & local dev simulator.
//!
//! Drop-in Anvil-compatible CLI flags plus Ethrex-native superpowers:
//! - `< 50 ms` zero-copy read-only (`O_RDONLY` + `LOCK_SH`) EthrexDB / RocksDB datadir mounts
//! - Cryptographically verified `--fork-url` (`eth_getProof` MPT verification + persistent NVMe cache)
//! - `2+ Ggas/s` LEVM execution, O(1) snapshot DAG, named Git-like branches, `anvil_dealERC20`,
//!   `ethrex_profileCall`, and parallel Rayon branch simulation
//! - Hardened security defaults (loopback-only, DNS-rebinding guard, strict CORS, SSRF protection)

use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;

use clap::{ArgAction, Parser};
use ethrex_common::U256;
use ethrex_fork::{
    DEFAULT_DERIVATION_PATH_PREFIX, DEFAULT_MNEMONIC, ForkConfig, ForkEngine, SecurityConfig,
    format_startup_banner, start_rpc_server,
};

#[derive(Parser, Debug, Clone)]
#[command(
    name = "fork",
    about = "Zero-copy, cryptographically verified Ethereum fork & local simulator (drop-in Anvil replacement)"
)]
pub struct ForkCommand {
    /// Port number to listen on.
    #[arg(short = 'p', long = "port", default_value_t = 8545)]
    pub port: u16,

    /// Host IP address to bind to (defaults to loopback 127.0.0.1; non-loopback requires --auth-token).
    #[arg(long = "host", default_value = "127.0.0.1")]
    pub host: IpAddr,

    /// Mount an existing EthrexDB or RocksDB datadir strictly read-only (`O_RDONLY` + `LOCK_SH`, zero bytes copied).
    #[arg(long = "datadir", value_name = "PATH")]
    pub datadir: Option<PathBuf>,

    /// Fetch state over a remote Ethereum JSON-RPC endpoint instead of starting from an empty genesis.
    #[arg(short = 'f', long = "fork-url", alias = "rpc-url", value_name = "URL")]
    pub fork_url: Option<String>,

    /// Pin the fork to a specific historical block number.
    #[arg(long = "fork-block-number", value_name = "BLOCK")]
    pub fork_block_number: Option<u64>,

    /// Disable cryptographic `eth_getProof` MPT verification on `--fork-url` (unsafe; for broken upstream RPCs only).
    #[arg(long = "no-verify-rpc", action = ArgAction::SetTrue)]
    pub no_verify_rpc: bool,

    /// Persistent cache directory for verified RPC fork data.
    #[arg(long = "cache-dir", value_name = "DIR")]
    pub cache_dir: Option<PathBuf>,

    /// Disable persistent on-disk caching for remote RPC forks.
    #[arg(long = "no-storage-caching", action = ArgAction::SetTrue)]
    pub no_storage_caching: bool,

    /// EVM hardfork to activate (london, paris, shanghai, cancun, prague, osaka, amsterdam, latest).
    #[arg(long = "hardfork", default_value = "osaka")]
    pub hardfork: String,

    /// Chain ID override (defaults to 31337 in genesis mode, or inherited from datadir/RPC).
    #[arg(long = "chain-id")]
    pub chain_id: Option<u64>,

    /// Block gas limit.
    #[arg(long = "gas-limit", default_value_t = 30_000_000)]
    pub gas_limit: u64,

    /// Base fee per gas in wei.
    #[arg(
        long = "block-base-fee-per-gas",
        alias = "base-fee",
        default_value_t = 1_000_000_000
    )]
    pub base_fee: u64,

    /// Interval mining period in seconds (disables automine when set).
    #[arg(short = 'b', long = "block-time", value_name = "SECS")]
    pub block_time: Option<u64>,

    /// Disable automining on startup (mine explicitly with `evm_mine` / `anvil_mine`).
    #[arg(long = "no-mining", action = ArgAction::SetTrue)]
    pub no_mining: bool,

    /// Number of deterministic pre-funded dev accounts to generate.
    #[arg(short = 'a', long = "accounts", default_value_t = 10)]
    pub accounts: usize,

    /// Initial balance of each dev account in ETH.
    #[arg(long = "balance", default_value_t = 10_000)]
    pub balance_eth: u64,

    /// BIP-39 mnemonic phrase for deterministic dev accounts (defaults to Hardhat/Anvil mnemonic).
    #[arg(short = 'm', long = "mnemonic", env = "ETHREX_FORK_MNEMONIC", default_value = DEFAULT_MNEMONIC)]
    pub mnemonic: String,

    /// BIP-32 derivation path prefix.
    #[arg(long = "derivation-path", default_value = DEFAULT_DERIVATION_PATH_PREFIX)]
    pub derivation_path: String,

    /// Disable real inline Merkle stateRoot updates on EthrexDB branches (max raw speed mode).
    #[arg(long = "no-state-root", action = ArgAction::SetTrue)]
    pub no_state_root: bool,

    /// Suppress the startup banner.
    #[arg(long = "silent", action = ArgAction::SetTrue)]
    pub silent: bool,

    /// Also serve JSON-RPC over a local Unix Domain Socket IPC file (mode 0600, sub-50us RTT).
    #[arg(long = "ipc", value_name = "PATH")]
    pub ipc: Option<PathBuf>,

    /// Bearer token required in `Authorization: Bearer <TOKEN>` (prefer env `ETHREX_FORK_AUTH_TOKEN` or `--auth-token-file` over CLI args).
    #[arg(
        long = "auth-token",
        env = "ETHREX_FORK_AUTH_TOKEN",
        value_name = "SECRET",
        help_heading = "Security"
    )]
    pub auth_token: Option<String>,

    /// Read the Bearer auth token from a mode-0600 secret file (keeps token out of process argv).
    #[arg(
        long = "auth-token-file",
        value_name = "FILE",
        help_heading = "Security"
    )]
    pub auth_token_file: Option<PathBuf>,

    /// Explicitly allow unauthenticated non-loopback binds (NOT recommended on untrusted networks).
    #[arg(long = "insecure-allow-remote", action = ArgAction::SetTrue, help_heading = "Security")]
    pub insecure_allow_remote: bool,

    /// Additional allowed HTTP `Host` header values (DNS-rebinding protection allowlist).
    #[arg(long = "allow-host", value_name = "HOST", help_heading = "Security")]
    pub allow_hosts: Vec<String>,

    /// Allowed browser `Origin` headers for CORS (empty = strict reject all cross-origin browser requests).
    #[arg(
        long = "cors-origin",
        alias = "allow-origin",
        value_name = "ORIGIN",
        help_heading = "Security"
    )]
    pub cors_origins: Vec<String>,

    /// Permit `anvil_reset` / `hardhat_reset` to switch to a different public upstream RPC URL at runtime.
    #[arg(long = "allow-dynamic-fork-url", action = ArgAction::SetTrue, help_heading = "Security")]
    pub allow_dynamic_fork_url: bool,
}

impl ForkCommand {
    pub async fn run(self) -> eyre::Result<()> {
        let bind_addr = SocketAddr::new(self.host, self.port);
        let cache_dir = if self.no_storage_caching {
            None
        } else {
            self.cache_dir.or_else(|| ForkConfig::default().cache_dir)
        };

        let auth_token = if let Some(ref token_file) = self.auth_token_file {
            let raw = std::fs::read_to_string(token_file)?;
            let trimmed = raw.trim().to_string();
            if trimmed.is_empty() {
                eyre::bail!("--auth-token-file {} is empty", token_file.display());
            }
            Some(trimmed)
        } else {
            self.auth_token
        };
        let security = SecurityConfig {
            bind_addr,
            auth_token,
            allow_unauthenticated_remote: self.insecure_allow_remote,
            allowed_hosts: self.allow_hosts,
            allowed_cors_origins: self.cors_origins,
            allow_dynamic_fork_url: self.allow_dynamic_fork_url,
            initial_fork_url: self.fork_url.clone(),
            ..Default::default()
        };

        let cfg = ForkConfig {
            datadir: self.datadir,
            fork_url: self.fork_url,
            fork_block_number: self.fork_block_number,
            verify_rpc: !self.no_verify_rpc,
            cache_dir,
            hardfork: self.hardfork,
            chain_id: self.chain_id,
            gas_limit: self.gas_limit,
            base_fee: self.base_fee,
            block_time_secs: self.block_time,
            no_mining: self.no_mining,
            num_accounts: self.accounts,
            initial_balance: U256::from(self.balance_eth) * U256::exp10(18),
            mnemonic: self.mnemonic,
            derivation_path: self.derivation_path,
            compute_state_root: !self.no_state_root,
            silent: self.silent,
            ipc_path: self.ipc,
            security,
        };

        let engine = ForkEngine::new(cfg)?;
        let handle = start_rpc_server(engine).await?;

        if !self.silent {
            print!(
                "{}",
                format_startup_banner(&handle.engine, handle.local_addr)
            );
            use std::io::Write;
            let _ = std::io::stdout().flush();
        }

        wait_for_shutdown_signal().await;
        handle.shutdown();
        Ok(())
    }
}

async fn wait_for_shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let mut sigterm = signal(SignalKind::terminate()).ok();
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = async {
                if let Some(ref mut s) = sigterm {
                    let _ = s.recv().await;
                } else {
                    std::future::pending::<()>().await;
                }
            } => {}
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}
