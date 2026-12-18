//! Dedicated, isolated in-process JSON-RPC server for `ethrex fork` (Stage 1).
//!
//! Serves Anvil/Hardhat-compatible fork cheatcodes (`evm_*`, `anvil_*`, `hardhat_*`) alongside
//! standard Ethereum read and transaction RPCs (`eth_*`, `net_version`, `web3_clientVersion`),
//! routed strictly through an isolated [`ForkSession`] with zero mutation of the canonical node.

pub mod session;
#[cfg(test)]
mod tests;

use std::net::SocketAddr;
use std::sync::Arc;

use axum::{
    Json, Router,
    extract::{DefaultBodyLimit, State},
    http::StatusCode,
    response::IntoResponse,
    routing::post,
};
use bytes::Bytes;
use ethrex_blockchain::Blockchain;
use ethrex_common::{Address, H256, U256, types::GenericTransaction};
use ethrex_storage::Store;
use serde::Deserialize;
use serde_json::{Value, value::RawValue};
use tokio::net::TcpListener;
use tokio::sync::Mutex as TokioMutex;
use tokio_util::sync::CancellationToken;
use tower_http::cors::CorsLayer;
use tracing::{info, warn};

use crate::{
    eth::logs::LogsFilter,
    rpc::{
        RpcHandler, RpcRequestWrapper, RpcRole, RpcStartupError, bind_listener, rpc_response,
        shutdown_signal, validate_batch,
    },
    server::{self, HttpServerConfig},
    types::{
        block_identifier::{BlockIdentifier, BlockIdentifierOrHash},
        block_override::BlockOverrideSet,
        state_override::StateOverrideSet,
    },
    utils::{RpcErr, RpcErrorMetadata, RpcErrorResponse, RpcRequest, RpcRequestId},
};

pub use session::{
    DEFAULT_BLOCK_TIME_SECS, ForkSession, ForkSessionConfig, MAX_FORK_SNAPSHOTS, MAX_MINE_BLOCKS,
};

/// Maximum JSON-RPC HTTP request body size accepted by the fork listener (2 MiB, matching public
/// HTTP/WS RPC).
pub const FORK_MAX_BODY_SIZE: usize = 2 * 1024 * 1024;

/// Shared state for the dedicated fork JSON-RPC server.
#[derive(Clone)]
pub struct ForkRpcState {
    session: Arc<TokioMutex<ForkSession>>,
}

impl ForkRpcState {
    /// Creates a new isolated fork RPC state pinned to the node's canonical store.
    pub fn new(
        storage: Store,
        blockchain: Arc<Blockchain>,
        config: ForkSessionConfig,
    ) -> Result<Self, RpcErr> {
        let session = ForkSession::new(storage, blockchain, config)?;
        Ok(Self {
            session: Arc::new(TokioMutex::new(session)),
        })
    }

    /// Access the underlying locked [`ForkSession`] (primarily for tests & diagnostics).
    pub fn session(&self) -> &Arc<TokioMutex<ForkSession>> {
        &self.session
    }

    /// Dispatch a single JSON-RPC request directly against this fork session without HTTP framing.
    pub async fn dispatch_request(&self, req: RpcRequest) -> Result<Value, RpcErr> {
        let session = Arc::clone(&self.session).lock_owned().await;
        tokio::task::spawn_blocking(move || {
            let mut guard = session;
            dispatch_fork_method(&mut guard, &req.method, &req.params)
        })
        .await
        .map_err(|e| RpcErr::Internal(format!("fork execution task failed: {e}")))?
    }
}

/// A bound fork JSON-RPC HTTP server ready to serve until `cancel_token` fires.
pub struct BoundForkServer {
    listener: TcpListener,
    addr: SocketAddr,
    router: Router,
    cancel_token: CancellationToken,
    state: ForkRpcState,
}

impl BoundForkServer {
    /// Socket address the fork HTTP server is bound to.
    pub fn local_addr(&self) -> SocketAddr {
        self.addr
    }

    /// Underlying [`ForkRpcState`].
    pub fn state(&self) -> &ForkRpcState {
        &self.state
    }

    /// Serve fork JSON-RPC HTTP traffic until graceful shutdown.
    pub async fn serve(self) -> Result<(), RpcErr> {
        server::serve(
            self.listener,
            self.router,
            HttpServerConfig::default(),
            shutdown_signal(self.cancel_token),
        )
        .await
        .map_err(|e| RpcErr::Internal(e.to_string()))
    }
}

/// Bind a dedicated fork JSON-RPC HTTP listener at `addr`.
pub async fn bind_fork_server(
    addr: SocketAddr,
    storage: Store,
    blockchain: Arc<Blockchain>,
    config: ForkSessionConfig,
    cancel_token: CancellationToken,
) -> Result<BoundForkServer, RpcStartupError> {
    let listener = bind_listener(RpcRole::Fork, addr).await?;
    bind_fork_server_with_listener(listener, storage, blockchain, config, cancel_token).await
}

/// Build a [`BoundForkServer`] using an already-bound [`TcpListener`] reserved during startup
/// preflight.
pub async fn bind_fork_server_with_listener(
    listener: TcpListener,
    storage: Store,
    blockchain: Arc<Blockchain>,
    config: ForkSessionConfig,
    cancel_token: CancellationToken,
) -> Result<BoundForkServer, RpcStartupError> {
    let addr = listener.local_addr().map_err(|source| RpcStartupError {
        role: RpcRole::Fork,
        addr: SocketAddr::from(([127, 0, 0, 1], 0)),
        source,
        hint: format!("Change {} to a free port.", RpcRole::Fork.flags()),
    })?;
    if !addr.ip().is_loopback() {
        warn!(
            addr = %addr,
            "Fork-RPC server is bound to a non-loopback address; fork cheatcodes (anvil_*/hardhat_*/evm_*) are unauthenticated"
        );
    }
    let state = tokio::task::spawn_blocking(move || ForkRpcState::new(storage, blockchain, config))
        .await
        .map_err(|err| RpcStartupError {
            role: RpcRole::Fork,
            addr,
            source: std::io::Error::other(format!("fork initialization task failed: {err}")),
            hint: "Retry starting the node with --fork.enabled.".to_string(),
        })?
        .map_err(|err| RpcStartupError {
            role: RpcRole::Fork,
            addr,
            source: std::io::Error::other(err.to_string()),
            hint: "Ensure the node store is initialized with at least genesis state before enabling --fork.enabled.".to_string(),
        })?;
    let router = fork_router(state.clone());
    info!(
        addr = %addr,
        "Fork-RPC server listening (isolated in-process sandbox; zero canonical mutation)"
    );
    Ok(BoundForkServer {
        listener,
        addr,
        router,
        cancel_token,
        state,
    })
}

/// Construct the axum HTTP [`Router`] serving fork JSON-RPC requests at `/`.
pub fn fork_router(state: ForkRpcState) -> Router {
    Router::new()
        .route("/", post(handle_fork_http_request))
        .layer(DefaultBodyLimit::max(FORK_MAX_BODY_SIZE))
        .layer(CorsLayer::permissive())
        .with_state(state)
}

async fn handle_fork_http_request(
    State(state): State<ForkRpcState>,
    body: String,
) -> impl IntoResponse {
    let req_wrapper: RpcRequestWrapper = match serde_json::from_str(&body) {
        Ok(wrapper) => wrapper,
        Err(err) => {
            let resp = RpcErrorResponse {
                id: RpcRequestId::Number(0),
                jsonrpc: "2.0".to_string(),
                error: RpcErrorMetadata {
                    code: -32700,
                    message: format!("Parse error: {err}"),
                    data: None,
                },
            };
            return (
                StatusCode::OK,
                Json(serde_json::to_value(resp).unwrap_or(Value::Null)),
            );
        }
    };

    if let Some(err_resp) = validate_batch(&req_wrapper) {
        return (StatusCode::OK, Json(err_resp));
    }

    match req_wrapper {
        RpcRequestWrapper::Single(req) => {
            let id = req.id.clone();
            let result = state.dispatch_request(req).await;
            let body = rpc_response(id, result).unwrap_or(Value::Null);
            (StatusCode::OK, Json(body))
        }
        RpcRequestWrapper::Multiple(reqs) => {
            let mut responses = Vec::with_capacity(reqs.len());
            for req in reqs {
                let id = req.id.clone();
                let result = state.dispatch_request(req).await;
                responses.push(rpc_response(id, result).unwrap_or(Value::Null));
            }
            (StatusCode::OK, Json(Value::Array(responses)))
        }
    }
}

/// Dispatch one JSON-RPC method synchronously against a locked [`ForkSession`].
pub fn dispatch_fork_method(
    session: &mut ForkSession,
    method: &str,
    params: &Option<Vec<Box<RawValue>>>,
) -> Result<Value, RpcErr> {
    match method {
        // -----------------------------------------------------------------
        // Anvil / Hardhat / Ganache Cheatcodes
        // -----------------------------------------------------------------
        "evm_snapshot" => {
            ensure_max_params(params, 0)?;
            let id = session.snapshot()?;
            Ok(Value::String(format!("{id:#x}")))
        }
        "evm_revert" => {
            let p = require_exact_params(params, 1)?;
            let id = parse_u256_quantity(&p[0])?;
            Ok(Value::Bool(session.revert(id)))
        }
        "evm_mine" => {
            let (blocks, interval, explicit_ts) = parse_evm_mine_params(params, false)?;
            session.mine_blocks(blocks, interval, explicit_ts)?;
            Ok(Value::String("0x0".to_string()))
        }
        "anvil_mine" | "hardhat_mine" => {
            let (blocks, interval, explicit_ts) = parse_evm_mine_params(params, true)?;
            session.mine_blocks(blocks, interval, explicit_ts)?;
            Ok(Value::Null)
        }
        "evm_increaseTime" => {
            let p = require_exact_params(params, 1)?;
            let seconds = parse_u64_quantity(&p[0])?;
            let total_offset = session.increase_time(seconds)?;
            Ok(Value::String(format!("{total_offset:#x}")))
        }
        "evm_setNextBlockTimestamp" => {
            let p = require_exact_params(params, 1)?;
            let ts = parse_u64_quantity(&p[0])?;
            session.set_next_block_timestamp(ts)?;
            Ok(Value::Null)
        }
        "anvil_impersonateAccount" | "hardhat_impersonateAccount" => {
            let p = require_exact_params(params, 1)?;
            let addr: Address = serde_json::from_str(p[0].get())?;
            session.impersonate_account(addr)?;
            Ok(Value::Null)
        }
        "anvil_stopImpersonatingAccount" | "hardhat_stopImpersonatingAccount" => {
            let p = require_exact_params(params, 1)?;
            let addr: Address = serde_json::from_str(p[0].get())?;
            session.stop_impersonating_account(addr)?;
            Ok(Value::Null)
        }
        "anvil_autoImpersonateAccount" => {
            let p = require_exact_params(params, 1)?;
            let enabled: bool = serde_json::from_str(p[0].get())?;
            session.set_auto_impersonate(enabled);
            Ok(Value::Null)
        }
        "anvil_setBalance" | "hardhat_setBalance" => {
            let p = require_exact_params(params, 2)?;
            let addr: Address = serde_json::from_str(p[0].get())?;
            let balance = parse_u256_quantity(&p[1])?;
            session.set_balance(addr, balance)?;
            Ok(Value::Null)
        }
        "anvil_setNonce" | "hardhat_setNonce" => {
            let p = require_exact_params(params, 2)?;
            let addr: Address = serde_json::from_str(p[0].get())?;
            let nonce = parse_u64_quantity(&p[1])?;
            session.set_nonce(addr, nonce)?;
            Ok(Value::Null)
        }
        "anvil_setCode" | "hardhat_setCode" => {
            let p = require_exact_params(params, 2)?;
            let addr: Address = serde_json::from_str(p[0].get())?;
            let bytecode = parse_hex_bytes(&p[1])?;
            session.set_code(addr, bytecode)?;
            Ok(Value::Null)
        }
        "anvil_setStorageAt" | "hardhat_setStorageAt" => {
            let p = require_exact_params(params, 3)?;
            let addr: Address = serde_json::from_str(p[0].get())?;
            let slot = parse_storage_slot(&p[1])?;
            let value = parse_u256_quantity(&p[2])?;
            session.set_storage_at(addr, slot, value)?;
            Ok(Value::Null)
        }
        "anvil_reset" | "hardhat_reset" => {
            let target_block = parse_reset_block_number(params)?;
            session.reset(target_block)?;
            Ok(Value::Null)
        }

        // -----------------------------------------------------------------
        // Standard Ethereum Read & Transaction RPCs
        // -----------------------------------------------------------------
        "eth_chainId" => {
            ensure_max_params(params, 0)?;
            Ok(Value::String(format!("{:#x}", session.chain_id())))
        }
        "net_version" => {
            ensure_max_params(params, 0)?;
            Ok(Value::String(session.chain_id().to_string()))
        }
        "web3_clientVersion" => {
            ensure_max_params(params, 0)?;
            Ok(Value::String(session.client_version().to_string()))
        }
        "eth_blockNumber" => {
            ensure_max_params(params, 0)?;
            Ok(Value::String(format!("{:#x}", session.block_number())))
        }
        "eth_gasPrice" => {
            ensure_max_params(params, 0)?;
            Ok(Value::String(format!("{:#x}", session.gas_price())))
        }
        "eth_maxPriorityFeePerGas" => {
            ensure_max_params(params, 0)?;
            Ok(Value::String(format!(
                "{:#x}",
                session.max_priority_fee_per_gas()
            )))
        }
        "eth_getBalance" => {
            let p = require_param_range(params, 1, 2)?;
            let addr: Address = serde_json::from_str(p[0].get())?;
            let block = parse_optional_block_id_or_hash(p.get(1).map(Box::as_ref), 1)?;
            let balance = session.get_balance(addr, &block)?;
            Ok(Value::String(format!("{balance:#x}")))
        }
        "eth_getTransactionCount" => {
            let p = require_param_range(params, 1, 2)?;
            let addr: Address = serde_json::from_str(p[0].get())?;
            let block = parse_optional_block_id_or_hash(p.get(1).map(Box::as_ref), 1)?;
            let nonce = session.get_transaction_count(addr, &block)?;
            Ok(Value::String(format!("{nonce:#x}")))
        }
        "eth_getCode" => {
            let p = require_param_range(params, 1, 2)?;
            let addr: Address = serde_json::from_str(p[0].get())?;
            let block = parse_optional_block_id_or_hash(p.get(1).map(Box::as_ref), 1)?;
            let code = session.get_code(addr, &block)?;
            Ok(Value::String(format!("0x{}", hex::encode(&code))))
        }
        "eth_getStorageAt" => {
            let p = require_param_range(params, 2, 3)?;
            let addr: Address = serde_json::from_str(p[0].get())?;
            let slot = parse_storage_slot(&p[1])?;
            let block = parse_optional_block_id_or_hash(p.get(2).map(Box::as_ref), 2)?;
            let value = session.get_storage_at(addr, slot, &block)?;
            Ok(serde_json::to_value(value)?)
        }
        "eth_call" => {
            let p = require_param_range(params, 1, 4)?;
            let tx: GenericTransaction = serde_json::from_str(p[0].get())?;
            let block = parse_optional_block_id_or_hash(p.get(1).map(Box::as_ref), 1)?;
            let state_overrides: Option<StateOverrideSet> = match p.get(2) {
                Some(raw) if raw.get() != "null" => Some(serde_json::from_str(raw.get())?),
                _ => None,
            };
            let block_overrides: Option<BlockOverrideSet> = match p.get(3) {
                Some(raw) if raw.get() != "null" => Some(serde_json::from_str(raw.get())?),
                _ => None,
            };
            let output = session.call(tx, &block, state_overrides, block_overrides)?;
            Ok(Value::String(format!("0x{}", hex::encode(&output))))
        }
        "eth_estimateGas" => {
            let p = require_param_range(params, 1, 4)?;
            let tx: GenericTransaction = serde_json::from_str(p[0].get())?;
            let block = parse_optional_block_id_or_hash(p.get(1).map(Box::as_ref), 1)?;
            let state_overrides: Option<StateOverrideSet> = match p.get(2) {
                Some(raw) if raw.get() != "null" => Some(serde_json::from_str(raw.get())?),
                _ => None,
            };
            let block_overrides: Option<BlockOverrideSet> = match p.get(3) {
                Some(raw) if raw.get() != "null" => Some(serde_json::from_str(raw.get())?),
                _ => None,
            };
            let gas = session.estimate_gas(tx, &block, state_overrides, block_overrides)?;
            Ok(Value::String(format!("{gas:#x}")))
        }
        "eth_sendTransaction" => {
            let p = require_exact_params(params, 1)?;
            let tx: GenericTransaction = serde_json::from_str(p[0].get())?;
            let hash = session.send_transaction(tx)?;
            Ok(serde_json::to_value(hash)?)
        }
        "eth_sendRawTransaction" => {
            let p = require_exact_params(params, 1)?;
            let raw = parse_hex_bytes(&p[0])?;
            let hash = session.send_raw_transaction(&raw)?;
            Ok(serde_json::to_value(hash)?)
        }
        "eth_getTransactionReceipt" => {
            let p = require_exact_params(params, 1)?;
            let hash: H256 = serde_json::from_str(p[0].get())?;
            match session.get_transaction_receipt(hash)? {
                Some(receipt) => Ok(serde_json::to_value(receipt)?),
                None => Ok(Value::Null),
            }
        }
        "eth_getTransactionByHash" => {
            let p = require_exact_params(params, 1)?;
            let hash: H256 = serde_json::from_str(p[0].get())?;
            match session.get_transaction_by_hash(hash)? {
                Some(tx) => Ok(serde_json::to_value(tx)?),
                None => Ok(Value::Null),
            }
        }
        "eth_getBlockByNumber" => {
            let p = require_exact_params(params, 2)?;
            let block_id = BlockIdentifier::parse_param(&p[0], 0)?;
            let hydrated: bool = serde_json::from_str(p[1].get())?;
            match session.get_block_by_number(&block_id, hydrated)? {
                Some(block) => Ok(serde_json::to_value(block)?),
                None => Ok(Value::Null),
            }
        }
        "eth_getBlockByHash" => {
            let p = require_exact_params(params, 2)?;
            let hash: H256 = serde_json::from_str(p[0].get())?;
            let hydrated: bool = serde_json::from_str(p[1].get())?;
            match session.get_block_by_hash(hash, hydrated)? {
                Some(block) => Ok(serde_json::to_value(block)?),
                None => Ok(Value::Null),
            }
        }
        "eth_getBlockReceipts" => {
            let p = require_exact_params(params, 1)?;
            let block = BlockIdentifierOrHash::parse_param(&p[0], 0)?;
            match session.get_block_receipts(&block)? {
                Some(receipts) => Ok(serde_json::to_value(receipts)?),
                None => Ok(Value::Null),
            }
        }
        "eth_getLogs" => {
            let filter = LogsFilter::parse(params)?;
            let logs = session.get_logs(&filter)?;
            Ok(serde_json::to_value(logs)?)
        }
        other => Err(RpcErr::MethodNotFound(other.to_string())),
    }
}

// -----------------------------------------------------------------------------
// Parameter Parsing Helpers (Anvil / Hardhat / Standard Ethereum Compatible)
// -----------------------------------------------------------------------------

fn ensure_max_params(params: &Option<Vec<Box<RawValue>>>, max: usize) -> Result<(), RpcErr> {
    let len = params.as_ref().map_or(0, Vec::len);
    if len > max {
        return Err(RpcErr::BadParams(format!(
            "Expected at most {max} params, got {len}"
        )));
    }
    Ok(())
}

fn require_exact_params(
    params: &Option<Vec<Box<RawValue>>>,
    expected: usize,
) -> Result<&[Box<RawValue>], RpcErr> {
    let slice = params.as_deref().unwrap_or(&[]);
    if slice.len() != expected {
        return Err(RpcErr::BadParams(format!(
            "Expected {expected} param(s), got {}",
            slice.len()
        )));
    }
    Ok(slice)
}

fn require_param_range(
    params: &Option<Vec<Box<RawValue>>>,
    min: usize,
    max: usize,
) -> Result<&[Box<RawValue>], RpcErr> {
    let slice = params.as_deref().unwrap_or(&[]);
    if slice.len() < min || slice.len() > max {
        return Err(RpcErr::BadParams(format!(
            "Expected between {min} and {max} params, got {}",
            slice.len()
        )));
    }
    Ok(slice)
}

fn parse_optional_block_id_or_hash(
    param: Option<&RawValue>,
    index: u64,
) -> Result<BlockIdentifierOrHash, RpcErr> {
    match param {
        Some(raw) if raw.get() != "null" => BlockIdentifierOrHash::parse_param(raw, index),
        _ => Ok(BlockIdentifierOrHash::Identifier(BlockIdentifier::default())),
    }
}

/// Accepts either a JSON hex quantity string (`"0x..."`) or a non-negative JSON integer.
fn parse_u64_quantity(raw: &RawValue) -> Result<u64, RpcErr> {
    let val: Value = serde_json::from_str(raw.get())?;
    parse_u64_value(&val)
}

fn parse_u64_value(val: &Value) -> Result<u64, RpcErr> {
    match val {
        Value::Number(num) => num
            .as_u64()
            .ok_or_else(|| RpcErr::BadParams(format!("expected non-negative u64, got {num}"))),
        Value::String(s) => {
            if let Some(hex_digits) = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) {
                if hex_digits.is_empty() {
                    return Err(RpcErr::BadHexFormat(0));
                }
                u64::from_str_radix(hex_digits, 16)
                    .map_err(|e| RpcErr::BadParams(format!("invalid hex u64 {s:?}: {e}")))
            } else {
                s.parse::<u64>()
                    .map_err(|e| RpcErr::BadParams(format!("invalid u64 {s:?}: {e}")))
            }
        }
        other => Err(RpcErr::BadParams(format!(
            "expected hex string or integer, got {other}"
        ))),
    }
}

/// Accepts either a JSON hex quantity string (`"0x..."`) or a non-negative JSON integer.
fn parse_u256_quantity(raw: &RawValue) -> Result<U256, RpcErr> {
    let val: Value = serde_json::from_str(raw.get())?;
    match val {
        Value::Number(num) => num
            .as_u64()
            .map(U256::from)
            .ok_or_else(|| RpcErr::BadParams(format!("expected non-negative integer, got {num}"))),
        Value::String(s) => {
            if let Some(hex_digits) = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) {
                if hex_digits.is_empty() {
                    return Err(RpcErr::BadHexFormat(0));
                }
                U256::from_str_radix(hex_digits, 16)
                    .map_err(|e| RpcErr::BadParams(format!("invalid hex U256 {s:?}: {e}")))
            } else {
                U256::from_dec_str(&s)
                    .map_err(|e| RpcErr::BadParams(format!("invalid decimal U256 {s:?}: {e}")))
            }
        }
        other => Err(RpcErr::BadParams(format!(
            "expected hex string or integer, got {other}"
        ))),
    }
}

/// Parses a 32-byte storage slot key, accepting both full 32-byte `H256` hex strings and short
/// hex quantities (`"0x0"`, `"0x1"`, etc. left-padded to 32 bytes) for Anvil/Hardhat parity.
fn parse_storage_slot(raw: &RawValue) -> Result<H256, RpcErr> {
    let u = parse_u256_quantity(raw)?;
    Ok(H256::from(u.to_big_endian()))
}

fn parse_hex_bytes(raw: &RawValue) -> Result<Bytes, RpcErr> {
    let s: String = serde_json::from_str(raw.get())?;
    let hex_str = s
        .strip_prefix("0x")
        .or_else(|| s.strip_prefix("0X"))
        .ok_or_else(|| RpcErr::BadParams(format!("expected 0x-prefixed hex bytes, got {s:?}")))?;
    if hex_str.is_empty() {
        return Ok(Bytes::new());
    }
    let decoded =
        hex::decode(hex_str).map_err(|e| RpcErr::BadParams(format!("invalid hex bytes: {e}")))?;
    Ok(Bytes::from(decoded))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct MineOptions {
    #[serde(default)]
    blocks: Option<Value>,
    #[serde(default)]
    interval: Option<Value>,
}

fn parse_evm_mine_params(
    params: &Option<Vec<Box<RawValue>>>,
    is_anvil_or_hardhat: bool,
) -> Result<(u64, Option<u64>, Option<u64>), RpcErr> {
    let slice = params.as_deref().unwrap_or(&[]);
    if slice.is_empty() {
        return Ok((1, None, None));
    }
    if slice.len() == 1 {
        let val: Value = serde_json::from_str(slice[0].get())?;
        return match val {
            Value::Null => Ok((1, None, None)),
            Value::Object(_) => {
                let opts: MineOptions = serde_json::from_value(val)
                    .map_err(|e| RpcErr::BadParams(format!("invalid mine options: {e}")))?;
                let blocks = match opts.blocks {
                    Some(v) if !v.is_null() => parse_u64_value(&v)?,
                    _ => 1,
                };
                let interval = match opts.interval {
                    Some(v) if !v.is_null() => Some(parse_u64_value(&v)?),
                    _ => None,
                };
                Ok((blocks, interval, None))
            }
            scalar => {
                let n = parse_u64_value(&scalar)?;
                if is_anvil_or_hardhat {
                    Ok((n, None, None))
                } else {
                    Ok((1, None, Some(n)))
                }
            }
        };
    }
    if slice.len() == 2 && is_anvil_or_hardhat {
        let blocks = if slice[0].get() == "null" {
            1
        } else {
            parse_u64_quantity(&slice[0])?
        };
        let interval = if slice[1].get() == "null" {
            None
        } else {
            Some(parse_u64_quantity(&slice[1])?)
        };
        return Ok((blocks, interval, None));
    }
    Err(RpcErr::BadParams(format!(
        "unexpected parameter count ({}) for mine method",
        slice.len()
    )))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ResetForkingParams {
    #[serde(default)]
    json_rpc_url: Option<String>,
    #[serde(default)]
    block_number: Option<Value>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ResetParamsObj {
    #[serde(default)]
    forking: Option<ResetForkingParams>,
    #[serde(default)]
    block_number: Option<Value>,
}

fn parse_reset_block_number(params: &Option<Vec<Box<RawValue>>>) -> Result<Option<u64>, RpcErr> {
    let slice = params.as_deref().unwrap_or(&[]);
    if slice.is_empty() {
        return Ok(None);
    }
    if slice.len() > 1 {
        return Err(RpcErr::BadParams(format!(
            "Expected at most 1 param for reset, got {}",
            slice.len()
        )));
    }
    let val: Value = serde_json::from_str(slice[0].get())?;
    match val {
        Value::Null => Ok(None),
        Value::Number(_) | Value::String(_) => Ok(Some(parse_u64_value(&val)?)),
        Value::Object(_) => {
            let parsed: ResetParamsObj = serde_json::from_value(val)
                .map_err(|e| RpcErr::BadParams(format!("invalid reset params: {e}")))?;
            if let Some(forking) = parsed.forking {
                if let Some(url) = forking.json_rpc_url
                    && !url.trim().is_empty()
                {
                    return Err(RpcErr::InvalidParams(
                        "remote jsonRpcUrl forking is not supported in local in-process fork mode; omit jsonRpcUrl to reset against the local node's canonical state".to_string(),
                    ));
                }
                if let Some(bn) = forking.block_number
                    && !bn.is_null()
                {
                    return Ok(Some(parse_u64_value(&bn)?));
                }
            }
            if let Some(bn) = parsed.block_number
                && !bn.is_null()
            {
                return Ok(Some(parse_u64_value(&bn)?));
            }
            Ok(None)
        }
        other => Err(RpcErr::BadParams(format!(
            "invalid reset param: expected null, block number, or config object, got {other}"
        ))),
    }
}
