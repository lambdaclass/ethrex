#![forbid(unsafe_code)]
#![deny(clippy::unwrap_used)]

//! Optional read-only local verified JSON-RPC proxy pinned to a trusted, authenticated block header.
//!
//! Every served `eth_getBalance`, `eth_getTransactionCount`, `eth_getStorageAt`, `eth_getCode`,
//! and `eth_call` response is cryptographically verified locally against the pinned block's
//! `state_root` before being returned to the caller.

use std::net::SocketAddr;
use std::sync::Arc;

use axum::{
    Router,
    body::Bytes,
    extract::{DefaultBodyLimit, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::post,
};
use ethrex_common::{
    constants::{DEFAULT_OMMERS_HASH, EMPTY_TRIE_HASH},
    types::{Block, BlockBody, GenericTransaction},
};
use ethrex_rlp::encode::RLPEncode;
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio::sync::{Semaphore, oneshot};

use crate::client::VerifiedRpcClient;
use crate::error::VerifiedRpcError;
use crate::verify::{parse_hex_address, parse_hex_h256, parse_hex_slot_key, parse_hex_u64};

/// Maximum HTTP request body accepted by the local verified JSON-RPC proxy (1 MiB).
const MAX_PROXY_BODY_BYTES: usize = 1024 * 1024;
/// Maximum JSON-RPC requests accepted inside a single batch array.
const MAX_PROXY_BATCH_SIZE: usize = 64;
/// Maximum concurrent blocking verifications / local LEVM calls served by the proxy.
const MAX_CONCURRENT_PROXY_REQUESTS: usize = 16;

/// Running handle for the local verified JSON-RPC proxy server.
pub struct VerifiedProxyHandle {
    pub local_addr: SocketAddr,
    shutdown_tx: Option<oneshot::Sender<()>>,
}

impl VerifiedProxyHandle {
    /// Gracefully stop the local verified proxy server.
    pub fn shutdown(&mut self) {
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(());
        }
    }
}

impl Drop for VerifiedProxyHandle {
    fn drop(&mut self) {
        self.shutdown();
    }
}

#[derive(Clone)]
struct ProxyState {
    client: VerifiedRpcClient,
    concurrency: Arc<Semaphore>,
}

/// Start a read-only local verified JSON-RPC HTTP proxy on `bind_addr` (e.g. `127.0.0.1:8545`).
///
/// Requires an authenticated block header (`from_trusted_header` or `from_trusted_block_hash`);
/// state-root-only clients fail closed with [`VerifiedRpcError::HeaderMismatch`].
pub async fn start_verified_proxy(
    client: VerifiedRpcClient,
    bind_addr: SocketAddr,
) -> Result<VerifiedProxyHandle, VerifiedRpcError> {
    if !client.is_header_authenticated() {
        return Err(VerifiedRpcError::HeaderMismatch(
            "verified proxy requires an authenticated block header (--block-hash); state-root-only clients cannot serve eth_call or header responses".into(),
        ));
    }

    let listener = TcpListener::bind(bind_addr)
        .await
        .map_err(|e| VerifiedRpcError::Proxy(format!("bind proxy on {bind_addr}: {e}")))?;
    let local_addr = listener
        .local_addr()
        .map_err(|e| VerifiedRpcError::Proxy(format!("read proxy local_addr: {e}")))?;

    let state = ProxyState {
        client,
        concurrency: Arc::new(Semaphore::new(MAX_CONCURRENT_PROXY_REQUESTS)),
    };

    let app = Router::new()
        .route("/", post(handle_rpc))
        .layer(DefaultBodyLimit::max(MAX_PROXY_BODY_BYTES))
        .with_state(state);

    let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app)
            .with_graceful_shutdown(async move {
                let _ = shutdown_rx.await;
            })
            .await;
    });

    Ok(VerifiedProxyHandle {
        local_addr,
        shutdown_tx: Some(shutdown_tx),
    })
}

async fn handle_rpc(State(state): State<ProxyState>, body: Bytes) -> Response {
    let payload: Value = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(e) => {
            return axum::Json(json_rpc_err(
                Value::Null,
                -32700,
                &format!("parse error: {e}"),
            ))
            .into_response();
        }
    };

    match payload {
        Value::Array(items) => {
            if items.is_empty() {
                return axum::Json(json_rpc_err(Value::Null, -32600, "empty batch request"))
                    .into_response();
            }
            if items.len() > MAX_PROXY_BATCH_SIZE {
                return axum::Json(json_rpc_err(
                    Value::Null,
                    -32600,
                    &format!("batch size exceeds limit {MAX_PROXY_BATCH_SIZE}"),
                ))
                .into_response();
            }
            let mut responses = Vec::with_capacity(items.len());
            for item in items {
                if let Some(resp) = dispatch_single(&state, item).await {
                    responses.push(resp);
                }
            }
            if responses.is_empty() {
                StatusCode::NO_CONTENT.into_response()
            } else {
                axum::Json(Value::Array(responses)).into_response()
            }
        }
        other => match dispatch_single(&state, other).await {
            Some(resp) => axum::Json(resp).into_response(),
            None => StatusCode::NO_CONTENT.into_response(),
        },
    }
}

/// Dispatch one JSON-RPC 2.0 request. Returns `None` for notifications (requests without `"id"`).
async fn dispatch_single(state: &ProxyState, req: Value) -> Option<Value> {
    let Some(obj) = req.as_object() else {
        return Some(json_rpc_err(
            Value::Null,
            -32600,
            "request must be JSON object",
        ));
    };

    let id_opt = obj.get("id");
    if let Some(id_val) = id_opt
        && !matches!(id_val, Value::Null | Value::Number(_) | Value::String(_))
    {
        return Some(json_rpc_err(
            Value::Null,
            -32600,
            "JSON-RPC id must be string, number, or null",
        ));
    }

    let is_notification = id_opt.is_none();
    let id = id_opt.cloned().unwrap_or(Value::Null);

    // Per JSON-RPC 2.0, malformed request objects (e.g. `{}`) MUST return `-32600` even when
    // `"id"` is omitted; notification suppression applies only to structurally valid requests.
    if obj.get("jsonrpc").and_then(|v| v.as_str()) != Some("2.0") {
        return Some(json_rpc_err(id, -32600, "jsonrpc must be \"2.0\""));
    }

    let Some(method) = obj.get("method").and_then(|m| m.as_str()) else {
        return Some(json_rpc_err(id, -32600, "missing JSON-RPC method"));
    };

    let params = match obj.get("params") {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(arr)) => arr.clone(),
        Some(Value::Object(_)) => {
            // Named parameters are structurally valid JSON-RPC 2.0 (so notifications receive no
            // response), while Ethereum JSON-RPC methods require positional array parameters.
            return (!is_notification)
                .then(|| json_rpc_err(id, -32602, "params must be JSON array"));
        }
        Some(_) => {
            return Some(json_rpc_err(
                id,
                -32600,
                "params must be JSON array or object",
            ));
        }
    };

    let Ok(permit) = Arc::clone(&state.concurrency).acquire_owned().await else {
        return (!is_notification).then(|| json_rpc_err(id, -32603, "proxy shutting down"));
    };

    let client = state.client.clone();
    let method_owned = method.to_string();
    // Run synchronous VerifiedRpcClient (reqwest::blocking + LEVM) strictly off Tokio workers.
    let res = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        dispatch_blocking(&client, &method_owned, &params)
    })
    .await;

    if is_notification {
        return None;
    }

    let response = match res {
        Ok(Ok(val)) => json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": val,
        }),
        Ok(Err((code, msg, data))) => {
            let mut err_obj = json!({
                "code": code,
                "message": msg,
            });
            if let Some(d) = data
                && let Some(map) = err_obj.as_object_mut()
            {
                map.insert("data".to_string(), d);
            }
            json!({
                "jsonrpc": "2.0",
                "id": id,
                "error": err_obj,
            })
        }
        Err(join_err) => json_rpc_err(id, -32603, &format!("worker join error: {join_err}")),
    };
    Some(response)
}

type RpcDispatchResult = Result<Value, (i64, String, Option<Value>)>;

enum BlockTagStatus {
    Matches,
    DifferentBlock(String),
    Malformed(String),
}

fn require_param_range(
    params: &[Value],
    min: usize,
    max: usize,
    method: &str,
) -> Result<(), (i64, String, Option<Value>)> {
    if params.len() < min || params.len() > max {
        return Err((
            -32602,
            format!(
                "{method} expects {min}..={max} parameters, got {}",
                params.len()
            ),
            None,
        ));
    }
    Ok(())
}

fn dispatch_blocking(
    client: &VerifiedRpcClient,
    method: &str,
    params: &[Value],
) -> RpcDispatchResult {
    match method {
        "eth_chainId" => {
            require_param_range(params, 0, 0, method)?;
            Ok(json!(format!("0x{:x}", client.chain_config().chain_id)))
        }
        "eth_blockNumber" => {
            require_param_range(params, 0, 0, method)?;
            Ok(json!(format!("0x{:x}", client.block_number())))
        }
        "ethrex_verifiedProofSummary" => {
            require_param_range(params, 0, 0, method)?;
            serde_json::to_value(client.proof_summary())
                .map_err(|e| (-32603, format!("serialize proof summary: {e}"), None))
        }
        "eth_getBalance" => {
            require_param_range(params, 1, 2, method)?;
            let addr = parse_param_address(params, 0)?;
            require_pinned_block_tag(client, params.get(1))?;
            let balance = client
                .verified_get_balance(addr)
                .map_err(map_verified_err)?;
            Ok(json!(format!("{balance:#x}")))
        }
        "eth_getTransactionCount" => {
            require_param_range(params, 1, 2, method)?;
            let addr = parse_param_address(params, 0)?;
            require_pinned_block_tag(client, params.get(1))?;
            let nonce = client.verified_get_nonce(addr).map_err(map_verified_err)?;
            Ok(json!(format!("0x{nonce:x}")))
        }
        "eth_getStorageAt" => {
            require_param_range(params, 2, 3, method)?;
            let addr = parse_param_address(params, 0)?;
            let slot_str = params
                .get(1)
                .and_then(|v| v.as_str())
                .ok_or_else(|| (-32602, "missing storage slot parameter".to_string(), None))?;
            let slot = parse_hex_slot_key(slot_str).map_err(map_param_err)?;
            require_pinned_block_tag(client, params.get(2))?;
            let val = client
                .verified_get_storage_at(addr, slot)
                .map_err(map_verified_err)?;
            let buf = val.to_big_endian();
            Ok(json!(format!("0x{}", hex::encode(buf))))
        }
        "eth_getCode" => {
            require_param_range(params, 1, 2, method)?;
            let addr = parse_param_address(params, 0)?;
            require_pinned_block_tag(client, params.get(1))?;
            let code = client.verified_get_code(addr).map_err(map_verified_err)?;
            Ok(json!(format!("0x{}", hex::encode(&code))))
        }
        "eth_call" => {
            require_param_range(params, 1, 4, method)?;
            let tx_val = params
                .first()
                .ok_or_else(|| (-32602, "missing call object".to_string(), None))?;
            if let Some(overrides) = params.get(2)
                && !overrides.is_null()
            {
                return Err((
                    -32602,
                    "state overrides are not supported by verified proxy".to_string(),
                    None,
                ));
            }
            if let Some(block_overrides) = params.get(3)
                && !block_overrides.is_null()
            {
                return Err((
                    -32602,
                    "block overrides are not supported by verified proxy".to_string(),
                    None,
                ));
            }
            require_pinned_block_tag(client, params.get(1))?;
            let tx = parse_call_object(tx_val).map_err(map_param_err)?;
            let res = client.verified_call(tx).map_err(map_verified_err)?;
            Ok(json!(format!("0x{}", hex::encode(&res.output))))
        }
        "eth_getBlockByHash" => {
            require_param_range(params, 1, 2, method)?;
            let hash_str = params
                .first()
                .and_then(|v| v.as_str())
                .ok_or_else(|| (-32602, "missing blockHash parameter".to_string(), None))?;
            let hash = parse_hex_h256(hash_str).map_err(map_param_err)?;
            let full_txs = parse_optional_bool(params.get(1), "fullTransactions")?;
            if full_txs {
                return Err((
                    -32602,
                    "full transaction objects are not supported by header-only verified proxy"
                        .to_string(),
                    None,
                ));
            }
            if hash == client.block_hash() {
                format_verified_header_if_empty_body(client)
            } else {
                Ok(Value::Null)
            }
        }
        "eth_getBlockByNumber" => {
            require_param_range(params, 1, 2, method)?;
            let full_txs = parse_optional_bool(params.get(1), "fullTransactions")?;
            if full_txs {
                return Err((
                    -32602,
                    "full transaction objects are not supported by header-only verified proxy"
                        .to_string(),
                    None,
                ));
            }
            match check_pinned_block_tag(client, params.first(), false, false) {
                BlockTagStatus::Matches => format_verified_header_if_empty_body(client),
                BlockTagStatus::DifferentBlock(_) => Ok(Value::Null),
                BlockTagStatus::Malformed(msg) => Err((-32602, msg, None)),
            }
        }
        other => Err((
            -32601,
            format!("method '{other}' is not supported by read-only verified proxy"),
            None,
        )),
    }
}

fn parse_optional_bool(
    val: Option<&Value>,
    name: &str,
) -> Result<bool, (i64, String, Option<Value>)> {
    match val {
        None | Some(Value::Null) => Ok(false),
        Some(Value::Bool(b)) => Ok(*b),
        Some(_) => Err((-32602, format!("parameter '{name}' must be boolean"), None)),
    }
}

fn require_pinned_block_tag(
    client: &VerifiedRpcClient,
    tag: Option<&Value>,
) -> Result<(), (i64, String, Option<Value>)> {
    match check_pinned_block_tag(client, tag, true, true) {
        BlockTagStatus::Matches => Ok(()),
        BlockTagStatus::DifferentBlock(msg) | BlockTagStatus::Malformed(msg) => {
            Err((-32602, msg, None))
        }
    }
}

fn check_pinned_block_tag(
    client: &VerifiedRpcClient,
    tag: Option<&Value>,
    allow_missing_or_null: bool,
    allow_hash_or_eip1898: bool,
) -> BlockTagStatus {
    let Some(val) = tag else {
        return if allow_missing_or_null {
            BlockTagStatus::Matches
        } else {
            BlockTagStatus::Malformed("missing block identifier parameter".into())
        };
    };
    if val.is_null() {
        return if allow_missing_or_null {
            BlockTagStatus::Matches
        } else {
            BlockTagStatus::Malformed("block identifier cannot be null".into())
        };
    }
    if let Some(s) = val.as_str() {
        match s {
            "latest" => return BlockTagStatus::Matches,
            "earliest" => {
                return if client.block_number() == 0 {
                    BlockTagStatus::Matches
                } else {
                    BlockTagStatus::DifferentBlock(format!(
                        "block tag 'earliest' (#0) does not match pinned trusted block #{}",
                        client.block_number()
                    ))
                };
            }
            "safe" | "finalized" | "pending" => {
                return BlockTagStatus::Malformed(format!(
                    "block tag '{s}' is not supported because finality/pending status is not verified by a single pinned header"
                ));
            }
            _ => {
                let Some(trimmed) = s.strip_prefix("0x") else {
                    return BlockTagStatus::Malformed(format!(
                        "invalid block tag '{s}': expected 'latest', hex block number, or 32-byte block hash"
                    ));
                };
                if trimmed.len() == 64 {
                    if !allow_hash_or_eip1898 {
                        return BlockTagStatus::Malformed(
                            "expected block number or tag, not 32-byte block hash".into(),
                        );
                    }
                    return match parse_hex_h256(s) {
                        Ok(h) if h == client.block_hash() => BlockTagStatus::Matches,
                        Ok(h) => BlockTagStatus::DifferentBlock(format!(
                            "block tag {h:#x} does not match pinned trusted block {:#x}",
                            client.block_hash()
                        )),
                        Err(e) => BlockTagStatus::Malformed(e.to_string()),
                    };
                }
                return match parse_hex_u64(s) {
                    Ok(n) if n == client.block_number() => BlockTagStatus::Matches,
                    Ok(n) => BlockTagStatus::DifferentBlock(format!(
                        "block tag #{n} does not match pinned trusted block #{}",
                        client.block_number()
                    )),
                    Err(e) => BlockTagStatus::Malformed(e.to_string()),
                };
            }
        }
    }
    if let Some(obj) = val.as_object() {
        if !allow_hash_or_eip1898 {
            return BlockTagStatus::Malformed(
                "expected block number or tag, not EIP-1898 object".into(),
            );
        }
        let has_hash = obj.contains_key("blockHash");
        let has_num = obj.contains_key("blockNumber");
        if has_hash && has_num {
            return BlockTagStatus::Malformed(
                "EIP-1898 block identifier cannot specify both blockHash and blockNumber".into(),
            );
        }
        if let Some(rc) = obj.get("requireCanonical") {
            let Some(require_canonical) = rc.as_bool() else {
                return BlockTagStatus::Malformed(
                    "EIP-1898 requireCanonical must be boolean".into(),
                );
            };
            if has_num {
                return BlockTagStatus::Malformed(
                    "EIP-1898 requireCanonical is only valid alongside blockHash, not blockNumber"
                        .into(),
                );
            }
            if require_canonical {
                return BlockTagStatus::Malformed(
                    "EIP-1898 requireCanonical: true is not supported because a single pinned header cannot prove canonical chain status".into(),
                );
            }
        }
        if let Some(bh_val) = obj.get("blockHash") {
            let Some(bh) = bh_val.as_str() else {
                return BlockTagStatus::Malformed("EIP-1898 blockHash must be hex string".into());
            };
            return match parse_hex_h256(bh) {
                Ok(h) if h == client.block_hash() => BlockTagStatus::Matches,
                Ok(h) => BlockTagStatus::DifferentBlock(format!(
                    "blockHash {h:#x} does not match pinned trusted block {:#x}",
                    client.block_hash()
                )),
                Err(e) => BlockTagStatus::Malformed(e.to_string()),
            };
        }
        if let Some(bn_val) = obj.get("blockNumber") {
            let Some(bn) = bn_val.as_str() else {
                return BlockTagStatus::Malformed("EIP-1898 blockNumber must be hex string".into());
            };
            return match parse_hex_u64(bn) {
                Ok(n) if n == client.block_number() => BlockTagStatus::Matches,
                Ok(n) => BlockTagStatus::DifferentBlock(format!(
                    "blockNumber #{n} does not match pinned trusted block #{}",
                    client.block_number()
                )),
                Err(e) => BlockTagStatus::Malformed(e.to_string()),
            };
        }
        return BlockTagStatus::Malformed(
            "EIP-1898 block identifier requires blockHash or blockNumber".into(),
        );
    }
    BlockTagStatus::Malformed(format!("invalid block tag: {val}"))
}

fn parse_param_address(
    params: &[Value],
    idx: usize,
) -> Result<ethrex_common::Address, (i64, String, Option<Value>)> {
    let s = params.get(idx).and_then(|v| v.as_str()).ok_or_else(|| {
        (
            -32602,
            format!("missing address parameter at index {idx}"),
            None,
        )
    })?;
    parse_hex_address(s).map_err(map_param_err)
}

fn parse_call_object(v: &Value) -> Result<GenericTransaction, VerifiedRpcError> {
    let map = v.as_object().ok_or_else(|| {
        VerifiedRpcError::InvalidInput("eth_call transaction must be JSON object".into())
    })?;
    // Reject conflicting legacy `gasPrice` + EIP-1559 fee fields (`maxFeePerGas` / `maxPriorityFeePerGas`).
    let has_gas_price = map.get("gasPrice").is_some_and(|v| !v.is_null());
    let has_1559_fee = map.get("maxFeePerGas").is_some_and(|v| !v.is_null())
        || map
            .get("maxPriorityFeePerGas")
            .is_some_and(|v| !v.is_null());
    if has_gas_price && has_1559_fee {
        return Err(VerifiedRpcError::InvalidInput(
            "eth_call cannot specify both gasPrice and maxFeePerGas/maxPriorityFeePerGas".into(),
        ));
    }
    // Reject explicit empty `blobVersionedHashes: []` per Ethereum execution API rules.
    if let Some(Value::Array(blobs)) = map.get("blobVersionedHashes")
        && blobs.is_empty()
    {
        return Err(VerifiedRpcError::InvalidInput(
            "eth_call blobVersionedHashes cannot be an empty array".into(),
        ));
    }
    // Reject conflicting `input` and `data` per Ethereum JSON-RPC spec.
    if let (Some(input_v), Some(data_v)) = (map.get("input"), map.get("data"))
        && !input_v.is_null()
        && !data_v.is_null()
        && input_v != data_v
    {
        return Err(VerifiedRpcError::InvalidInput(
            "eth_call object specifies conflicting 'input' and 'data' fields".into(),
        ));
    }
    // Normalize `data` -> `input` if only `data` was provided, then deserialize through the
    // canonical workspace `GenericTransaction` implementation (supporting accessList,
    // authorizationList, blobVersionedHashes, maxFeePerBlobGas, etc.).
    let mut normalized = map.clone();
    if !normalized.contains_key("input")
        && let Some(data_v) = normalized.remove("data")
    {
        normalized.insert("input".to_string(), data_v);
    } else {
        normalized.remove("data");
    }
    serde_json::from_value::<GenericTransaction>(Value::Object(normalized)).map_err(|e| {
        VerifiedRpcError::InvalidInput(format!("invalid eth_call transaction object: {e}"))
    })
}

/// Format the pinned block header ONLY when its empty body (`transactionsRoot == EMPTY_TRIE_HASH`,
/// `sha3Uncles == DEFAULT_OMMERS_HASH`, and `withdrawalsRoot` absent or `EMPTY_TRIE_HASH`) is
/// cryptographically proven by the header itself. Never fabricates empty bodies for non-empty blocks!
fn format_verified_header_if_empty_body(client: &VerifiedRpcClient) -> RpcDispatchResult {
    let h = client.header();
    let empty_withdrawals = h.withdrawals_root.is_none_or(|wr| wr == *EMPTY_TRIE_HASH);
    if h.transactions_root != *EMPTY_TRIE_HASH
        || h.ommers_hash != *DEFAULT_OMMERS_HASH
        || !empty_withdrawals
    {
        return Err((
            -32601,
            "pinned block has non-empty transactions, uncles, or withdrawals which are not proven by header-only verified proxy".to_string(),
            None,
        ));
    }
    let empty_block = Block {
        header: h.clone(),
        body: BlockBody {
            transactions: Vec::new(),
            ommers: Vec::new(),
            withdrawals: h.withdrawals_root.map(|_| Vec::new()),
        },
    };
    let size = empty_block.encode_to_vec().len();
    let mut obj = json!({
        "hash": format!("{:#x}", client.block_hash()),
        "parentHash": format!("{:#x}", h.parent_hash),
        "sha3Uncles": format!("{:#x}", h.ommers_hash),
        "miner": format!("{:#x}", h.coinbase),
        "stateRoot": format!("{:#x}", h.state_root),
        "transactionsRoot": format!("{:#x}", h.transactions_root),
        "receiptsRoot": format!("{:#x}", h.receipts_root),
        "logsBloom": format!("0x{}", hex::encode(h.logs_bloom.as_bytes())),
        "difficulty": format!("{:#x}", h.difficulty),
        "number": format!("0x{:x}", h.number),
        "gasLimit": format!("0x{:x}", h.gas_limit),
        "gasUsed": format!("0x{:x}", h.gas_used),
        "timestamp": format!("0x{:x}", h.timestamp),
        "extraData": format!("0x{}", hex::encode(&h.extra_data)),
        "mixHash": format!("{:#x}", h.prev_randao),
        "nonce": format!("0x{:016x}", h.nonce),
        "size": format!("0x{size:x}"),
        "transactions": [],
        "uncles": [],
    });
    if let Some(map) = obj.as_object_mut() {
        if let Some(bf) = h.base_fee_per_gas {
            map.insert("baseFeePerGas".to_string(), json!(format!("0x{bf:x}")));
        }
        if let Some(wr) = h.withdrawals_root {
            map.insert("withdrawalsRoot".to_string(), json!(format!("{wr:#x}")));
            map.insert("withdrawals".to_string(), json!([]));
        }
        if let Some(bgu) = h.blob_gas_used {
            map.insert("blobGasUsed".to_string(), json!(format!("0x{bgu:x}")));
        }
        if let Some(ebg) = h.excess_blob_gas {
            map.insert("excessBlobGas".to_string(), json!(format!("0x{ebg:x}")));
        }
        if let Some(pbr) = h.parent_beacon_block_root {
            map.insert(
                "parentBeaconBlockRoot".to_string(),
                json!(format!("{pbr:#x}")),
            );
        }
        if let Some(rh) = h.requests_hash {
            map.insert("requestsHash".to_string(), json!(format!("{rh:#x}")));
        }
        if let Some(bal) = h.block_access_list_hash {
            map.insert(
                "blockAccessListHash".to_string(),
                json!(format!("{bal:#x}")),
            );
        }
        if let Some(slot) = h.slot_number {
            map.insert("slotNumber".to_string(), json!(format!("0x{slot:x}")));
        }
        if let Some(burned) = h.burned_fees {
            map.insert("burnedFees".to_string(), json!(format!("0x{burned:x}")));
        }
    }
    Ok(obj)
}

fn map_param_err(err: VerifiedRpcError) -> (i64, String, Option<Value>) {
    (-32602, err.to_string(), None)
}

fn map_verified_err(err: VerifiedRpcError) -> (i64, String, Option<Value>) {
    match err {
        VerifiedRpcError::Revert { reason, data } => {
            (3, reason, Some(json!(format!("0x{}", hex::encode(&data)))))
        }
        VerifiedRpcError::InvalidInput(msg) => (-32602, msg, None),
        other => (-32000, other.to_string(), None),
    }
}

fn json_rpc_err(id: Value, code: i64, msg: &str) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": {
            "code": code,
            "message": msg,
        }
    })
}
