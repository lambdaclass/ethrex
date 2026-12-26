#![forbid(unsafe_code)]
#![deny(clippy::unwrap_used)]

//! `ethrex-verified-rpc` CLI — Zero-trust cryptographically verified Ethereum RPC & local proxy.

use std::net::SocketAddr;
use std::process::ExitCode;
use std::time::Duration;

use clap::{Parser, Subcommand};
use ethrex_common::{
    U256,
    types::{GenericTransaction, TxKind},
};
use ethrex_verified_rpc::{
    VerifiedRpcClient, VerifiedRpcConfig, VerifiedRpcError, chain_config_for_hardfork,
    parse_hex_address, parse_hex_bytes, parse_hex_h256, parse_hex_slot_key, parse_hex_u256,
    start_verified_proxy,
};
use serde_json::json;

#[derive(Debug, Parser)]
#[command(
    name = "ethrex-verified-rpc",
    about = "Zero-trust cryptographically verified Ethereum RPC client, local LEVM eth_call verifier, and read-only proxy"
)]
struct Cli {
    /// Upstream untrusted Ethereum JSON-RPC HTTP(S) endpoint URL.
    #[arg(long)]
    rpc: String,

    /// Trusted Ethereum block hash (0x-prefixed 32-byte hex). Fetches header and verifies keccak256(rlp(header)).
    #[arg(long, conflicts_with_all = ["block_number", "state_root"])]
    block_hash: Option<String>,

    /// Trusted block number (requires --state-root; supports state reads balance/nonce/storage/code).
    #[arg(long, requires = "state_root")]
    block_number: Option<u64>,

    /// Trusted block stateRoot (0x-prefixed 32-byte hex; requires --block-number; supports state reads only).
    #[arg(long, requires = "block_number")]
    state_root: Option<String>,

    /// Chain ID used for local LEVM execution (default: 1 for Ethereum Mainnet).
    #[arg(long, default_value_t = 1)]
    chain_id: u64,

    /// Hardfork / network ruleset for local LEVM execution (mainnet, paris, shanghai, cancun, prague, osaka, amsterdam).
    #[arg(long, default_value = "mainnet")]
    hardfork: String,

    /// Upstream HTTP RPC timeout in seconds.
    #[arg(long, default_value_t = 15)]
    timeout_secs: u64,

    /// Emit machine-readable JSON output including cryptographic ProofSummary metrics.
    #[arg(long, default_value_t = false)]
    json: bool,

    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Cryptographically verify an account's ETH balance (wei).
    Balance {
        /// Account address (0x-prefixed 20-byte hex).
        address: String,
    },
    /// Cryptographically verify an account's nonce.
    Nonce {
        /// Account address (0x-prefixed 20-byte hex).
        address: String,
    },
    /// Cryptographically verify a contract storage slot value.
    Storage {
        /// Contract address (0x-prefixed 20-byte hex).
        address: String,
        /// Storage slot key (0x-prefixed hex, 1..=64 hex chars).
        slot: String,
    },
    /// Cryptographically verify a contract's bytecode against keccak256(code) == account.code_hash.
    Code {
        /// Contract address (0x-prefixed 20-byte hex).
        address: String,
    },
    /// Execute eth_call locally inside pure-Rust LEVM with on-demand MPT & bytecode verification.
    Call {
        /// Target contract address (0x-prefixed 20-byte hex).
        #[arg(long)]
        to: String,
        /// Optional caller address (default: 0x0000...0000).
        #[arg(long)]
        from: Option<String>,
        /// Optional calldata hex (0x-prefixed).
        #[arg(long, default_value = "0x")]
        data: String,
        /// Optional ETH value in wei (decimal or 0x-prefixed hex).
        #[arg(long)]
        value: Option<String>,
        /// Optional gas limit for local LEVM execution.
        #[arg(long)]
        gas: Option<u64>,
    },
    /// Start a local read-only verified JSON-RPC proxy pinned to the trusted block.
    Proxy {
        /// Local bind address (default: 127.0.0.1:8545).
        #[arg(long, default_value = "127.0.0.1:8545")]
        bind: SocketAddr,
    },
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    match run(cli) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("error: {err}");
            ExitCode::FAILURE
        }
    }
}

fn run(cli: Cli) -> Result<(), VerifiedRpcError> {
    let chain_config = chain_config_for_hardfork(cli.chain_id, &cli.hardfork)?;
    let cfg = VerifiedRpcConfig {
        chain_config,
        timeout: Duration::from_secs(cli.timeout_secs.max(1)),
    };

    let client = if let Some(ref hash_hex) = cli.block_hash {
        let trusted_hash = parse_hex_h256(hash_hex)?;
        VerifiedRpcClient::from_trusted_block_hash(&cli.rpc, trusted_hash, cfg)?
    } else if let (Some(num), Some(root_hex)) = (cli.block_number, &cli.state_root) {
        let trusted_root = parse_hex_h256(root_hex)?;
        VerifiedRpcClient::from_trusted_block_number_and_state_root(
            &cli.rpc,
            num,
            trusted_root,
            cfg,
        )?
    } else {
        return Err(VerifiedRpcError::InvalidInput(
            "must specify either --block-hash <H256> or both --block-number <N> and --state-root <H256>".into(),
        ));
    };

    match cli.command {
        Command::Balance { address } => {
            let addr = parse_hex_address(&address)?;
            let balance = client.verified_get_balance(addr)?;
            let summary = client.proof_summary();
            if cli.json {
                print_json(&anchor_json(
                    &client,
                    json!({
                        "address": format!("{addr:#x}"),
                        "balanceWei": balance.to_string(),
                        "balanceHex": format!("{balance:#x}"),
                        "proofSummary": summary,
                    }),
                ));
            } else {
                println!("{balance}");
            }
        }
        Command::Nonce { address } => {
            let addr = parse_hex_address(&address)?;
            let nonce = client.verified_get_nonce(addr)?;
            let summary = client.proof_summary();
            if cli.json {
                print_json(&anchor_json(
                    &client,
                    json!({
                        "address": format!("{addr:#x}"),
                        "nonce": nonce,
                        "proofSummary": summary,
                    }),
                ));
            } else {
                println!("{nonce}");
            }
        }
        Command::Storage { address, slot } => {
            let addr = parse_hex_address(&address)?;
            let slot_h256 = parse_hex_slot_key(&slot)?;
            let value = client.verified_get_storage_at(addr, slot_h256)?;
            let buf = value.to_big_endian();
            let value_hex = format!("0x{}", hex::encode(buf));
            let summary = client.proof_summary();
            if cli.json {
                print_json(&anchor_json(
                    &client,
                    json!({
                        "address": format!("{addr:#x}"),
                        "slot": format!("{slot_h256:#x}"),
                        "value": value_hex,
                        "proofSummary": summary,
                    }),
                ));
            } else {
                println!("{value_hex}");
            }
        }
        Command::Code { address } => {
            let addr = parse_hex_address(&address)?;
            let code = client.verified_get_code(addr)?;
            let code_hex = format!("0x{}", hex::encode(&code));
            let summary = client.proof_summary();
            if cli.json {
                print_json(&anchor_json(
                    &client,
                    json!({
                        "address": format!("{addr:#x}"),
                        "codeBytes": code.len(),
                        "code": code_hex,
                        "proofSummary": summary,
                    }),
                ));
            } else {
                println!("{code_hex}");
            }
        }
        Command::Call {
            to,
            from,
            data,
            value,
            gas,
        } => {
            let to_addr = parse_hex_address(&to)?;
            let mut tx = GenericTransaction {
                to: TxKind::Call(to_addr),
                input: parse_hex_bytes(&data)?,
                gas,
                ..Default::default()
            };
            if let Some(ref f) = from {
                tx.from = parse_hex_address(f)?;
            }
            if let Some(ref v) = value {
                tx.value = parse_wei_value(v)?;
            }
            let res = client.verified_call(tx)?;
            let output_hex = format!("0x{}", hex::encode(&res.output));
            if cli.json {
                print_json(&json!({
                    "blockNumber": client.block_number(),
                    "blockHash": format!("{:#x}", client.block_hash()),
                    "output": output_hex,
                    "gasUsed": res.gas_used,
                    "proofSummary": res.proof_summary,
                }));
            } else {
                println!("{output_hex}");
            }
        }
        Command::Proxy { bind } => {
            let rt = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .map_err(|e| VerifiedRpcError::Proxy(format!("build tokio runtime: {e}")))?;
            rt.block_on(async move {
                let mut handle = start_verified_proxy(client.clone(), bind).await?;
                eprintln!(
                    "ethrex-verified-rpc proxy listening on http://{} (pinned block #{} hash={:#x} stateRoot={:#x} upstream={})",
                    handle.local_addr,
                    client.block_number(),
                    client.block_hash(),
                    client.state_root(),
                    client.redacted_rpc_url(),
                );
                let _ = tokio::signal::ctrl_c().await;
                handle.shutdown();
                Ok::<(), VerifiedRpcError>(())
            })?;
        }
    }

    Ok(())
}

fn parse_wei_value(s: &str) -> Result<U256, VerifiedRpcError> {
    if s.starts_with("0x") {
        parse_hex_u256(s)
    } else {
        U256::from_dec_str(s)
            .map_err(|e| VerifiedRpcError::InvalidInput(format!("invalid wei value '{s}': {e}")))
    }
}

/// Attach verified anchor metadata to CLI JSON outputs, omitting `blockHash` when only
/// `stateRoot` was authenticated so consumers never mistake an unauthenticated hash for a trusted one.
fn anchor_json(client: &VerifiedRpcClient, mut payload: serde_json::Value) -> serde_json::Value {
    if let Some(map) = payload.as_object_mut() {
        map.insert("blockNumber".to_string(), json!(client.block_number()));
        map.insert(
            "stateRoot".to_string(),
            json!(format!("{:#x}", client.state_root())),
        );
        map.insert(
            "headerAuthenticated".to_string(),
            json!(client.is_header_authenticated()),
        );
        if client.is_header_authenticated() {
            map.insert(
                "blockHash".to_string(),
                json!(format!("{:#x}", client.block_hash())),
            );
        }
    }
    payload
}

fn print_json(val: &serde_json::Value) {
    if let Ok(s) = serde_json::to_string_pretty(val) {
        println!("{s}");
    }
}
