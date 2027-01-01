#![forbid(unsafe_code)]

use std::collections::{BTreeMap, HashMap};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use axum::{
    Json, Router,
    extract::{
        DefaultBodyLimit, State, WebSocketUpgrade,
        ws::{Message, WebSocket},
    },
    middleware,
    response::IntoResponse,
    routing::get,
};
use ethrex_blockchain::vm::{StateOverride, StorageMode, synthetic_code};
use ethrex_common::{
    Address, H256, U256,
    types::{
        AccessListEntry, AuthorizationTupleEntry, Block, GenericTransaction, Receipt, Transaction,
        TxKind,
    },
};
use ethrex_crypto::NativeCrypto;
use ethrex_crypto::keccak::keccak_hash;
use futures::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Semaphore, oneshot};
use tracing::{info, warn};

use crate::backend::{
    parse_hex_address, parse_hex_bytes, parse_hex_h256, parse_hex_u64, parse_hex_u256,
};
use crate::engine::{ForkEngine, ForkEvent, ForkFilter, ForkSimulateBlockSpec, format_rpc_log};
use crate::error::ForkError;
use crate::security::security_middleware;

/// Thin `TcpListener` wrapper setting `TCP_NODELAY` on every accepted socket to minimize loopback
/// JSON-RPC latency.
struct TcpNoDelayListener(TcpListener);

impl axum::serve::Listener for TcpNoDelayListener {
    type Io = TcpStream;
    type Addr = SocketAddr;

    async fn accept(&mut self) -> (Self::Io, Self::Addr) {
        loop {
            match self.0.accept().await {
                Ok((stream, addr)) => {
                    let _ = stream.set_nodelay(true);
                    return (stream, addr);
                }
                Err(e) => {
                    warn!(error = %e, "TCP accept error; retrying");
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            }
        }
    }

    fn local_addr(&self) -> std::io::Result<Self::Addr> {
        self.0.local_addr()
    }
}

/// Running `ethrex fork` HTTP + WebSocket (+ optional Unix IPC) server handle.
pub struct ForkServerHandle {
    pub local_addr: SocketAddr,
    pub ipc_path: Option<PathBuf>,
    pub engine: Arc<ForkEngine>,
    shutdown_tx: Option<oneshot::Sender<()>>,
    ipc_shutdown_tx: Option<oneshot::Sender<()>>,
}

impl ForkServerHandle {
    pub fn shutdown(mut self) {
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(());
        }
        if let Some(tx) = self.ipc_shutdown_tx.take() {
            let _ = tx.send(());
        }
        #[cfg(unix)]
        if let Some(ref p) = self.ipc_path {
            use std::os::unix::fs::FileTypeExt;
            if let Ok(meta) = std::fs::symlink_metadata(p)
                && meta.file_type().is_socket()
            {
                let _ = std::fs::remove_file(p);
            }
        }
    }
}

/// Bind and launch the hardened HTTP + WebSocket (+ optional Unix IPC) server and interval miner.
pub async fn start_rpc_server(engine: Arc<ForkEngine>) -> Result<ForkServerHandle, ForkError> {
    let sec_cfg = Arc::new(engine.config.security.clone());
    sec_cfg.validate_startup()?;

    let listener = TcpListener::bind(sec_cfg.bind_addr)
        .await
        .map_err(|e| ForkError::Internal(format!("bind {}: {e}", sec_cfg.bind_addr)))?;
    let local_addr = listener
        .local_addr()
        .map_err(|e| ForkError::Internal(format!("local_addr: {e}")))?;

    let router = build_router(Arc::clone(&engine), sec_cfg);
    let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();

    // Optional Unix Domain Socket IPC server (0600 owner-only permissions, sub-50us local RTT!)
    let ipc_path = engine.config.ipc_path.clone();
    let ipc_shutdown_tx = if let Some(ref path) = ipc_path {
        #[cfg(unix)]
        {
            Some(start_unix_ipc_server(Arc::clone(&engine), path.clone()).await?)
        }
        #[cfg(not(unix))]
        {
            return Err(ForkError::InvalidParams(format!(
                "Unix IPC socket {} is only supported on Unix platforms",
                path.display()
            )));
        }
    } else {
        None
    };

    // Background interval mining task (honors dynamic `evm_setIntervalMining` updates).
    let miner_engine = Arc::clone(&engine);
    let miner_handle = tokio::spawn(async move {
        loop {
            let secs = miner_engine.interval_mining_secs();
            match secs {
                Some(s) if s > 0 => {
                    tokio::time::sleep(Duration::from_secs(s)).await;
                    if miner_engine
                        .interval_mining_secs()
                        .is_some_and(|cur| cur > 0)
                    {
                        let _ = miner_engine.mine_blocks(1, None);
                    }
                }
                _ => {
                    tokio::time::sleep(Duration::from_millis(250)).await;
                }
            }
        }
    });

    tokio::spawn(async move {
        let srv =
            axum::serve(TcpNoDelayListener(listener), router).with_graceful_shutdown(async move {
                let _ = shutdown_rx.await;
            });
        if let Err(e) = srv.await {
            warn!(error = %e, "ethrex fork HTTP server exited with error");
        }
        miner_handle.abort();
    });

    info!(addr = %local_addr, ipc = ?ipc_path, backend = engine.backend_kind(), "ethrex fork RPC server listening");
    Ok(ForkServerHandle {
        local_addr,
        ipc_path,
        engine,
        shutdown_tx: Some(shutdown_tx),
        ipc_shutdown_tx,
    })
}

/// Write timeout for slowloris protection on Unix IPC and WebSocket connections.
const SOCKET_WRITE_TIMEOUT: Duration = Duration::from_secs(10);

#[cfg(unix)]
async fn start_unix_ipc_server(
    engine: Arc<ForkEngine>,
    path: PathBuf,
) -> Result<oneshot::Sender<()>, ForkError> {
    use std::os::unix::fs::{FileTypeExt, PermissionsExt};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::UnixListener;

    // Never follow symlinks or unlink arbitrary non-socket files at `--ipc <PATH>`!
    if let Ok(meta) = std::fs::symlink_metadata(&path) {
        if !meta.file_type().is_socket() {
            return Err(ForkError::SecurityBlocked(format!(
                "refusing to remove non-socket path '{}' for --ipc",
                path.display()
            )));
        }
        std::fs::remove_file(&path)
            .map_err(|e| ForkError::Internal(format!("remove stale IPC socket: {e}")))?;
    }
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)
            .map_err(|e| ForkError::Internal(format!("create ipc dir: {e}")))?;
    }
    let listener = UnixListener::bind(&path)
        .map_err(|e| ForkError::Internal(format!("bind IPC {}: {e}", path.display())))?;
    // Nuclear security: fail closed if setting strict owner-only 0600 permissions fails.
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).map_err(|e| {
        let _ = std::fs::remove_file(&path);
        ForkError::SecurityBlocked(format!(
            "failed to set 0600 permissions on IPC socket {}: {e}",
            path.display()
        ))
    })?;

    let expected_uid = crate::backend::current_process_uid().ok_or_else(|| {
        let _ = std::fs::remove_file(&path);
        ForkError::SecurityBlocked(
            "refusing to start Unix IPC server: unable to determine process effective UID"
                .to_string(),
        )
    })?;
    let conn_sem = Arc::new(Semaphore::new(64));
    let (tx, mut rx) = oneshot::channel::<()>();
    tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = &mut rx => {
                    if let Ok(meta) = std::fs::symlink_metadata(&path)
                        && meta.file_type().is_socket()
                    {
                        let _ = std::fs::remove_file(&path);
                    }
                    break;
                }
                accepted = listener.accept() => {
                    let Ok((stream, _)) = accepted else { continue; };
                    // Defense-in-depth closing bind->chmod TOCTOU: verify kernel SO_PEERCRED UID!
                    match stream.peer_cred() {
                        Ok(cred) if cred.uid() == expected_uid => {}
                        Ok(cred) => {
                            warn!(peer_uid = cred.uid(), expected_uid, "Rejected unauthorized IPC peer UID");
                            continue;
                        }
                        Err(e) => {
                            warn!(error = %e, "Rejected IPC connection: peer_cred failed");
                            continue;
                        }
                    }
                    let Ok(permit) = Arc::clone(&conn_sem).try_acquire_owned() else {
                        warn!("Rejected IPC connection: concurrency limit reached");
                        continue;
                    };
                    let eng = Arc::clone(&engine);
                    tokio::spawn(async move {
                        let _permit = permit;
                        const MAX_IPC_BUF: usize = 16 * 1024 * 1024;
                        let (mut read_half, mut write_half) = stream.into_split();
                        let mut buf: Vec<u8> = Vec::with_capacity(8192);
                        let mut tmp = [0u8; 8192];
                        while let Ok(n) = read_half.read(&mut tmp).await {
                            if n == 0 { break; }
                            if buf.len().saturating_add(n) > MAX_IPC_BUF {
                                let err = json!({
                                    "jsonrpc": "2.0",
                                    "id": Value::Null,
                                    "error": {"code": -32600, "message": "IPC frame exceeds 16 MiB limit"}
                                });
                                if let Ok(mut out) = serde_json::to_vec(&err) {
                                    out.push(b'\n');
                                    let _ = tokio::time::timeout(SOCKET_WRITE_TIMEOUT, write_half.write_all(&out)).await;
                                }
                                break;
                            }
                            buf.extend_from_slice(&tmp[..n]);

                            // Decode all complete JSON values (supports both newline-delimited JSON
                            // and Alloy/Foundry/Geth streaming JSON without trailing newlines).
                            let mut consumed = 0usize;
                            let mut parsed_vals: Vec<Value> = Vec::new();
                            let mut fatal_parse_err: Option<String> = None;
                            {
                                let mut de = serde_json::Deserializer::from_slice(&buf).into_iter::<Value>();
                                while let Some(item) = de.next() {
                                    match item {
                                        Ok(v) => {
                                            parsed_vals.push(v);
                                            consumed = de.byte_offset();
                                        }
                                        Err(e) if e.is_eof() => break,
                                        Err(e) => {
                                            fatal_parse_err = Some(e.to_string());
                                            break;
                                        }
                                    }
                                }
                            }

                            if let Some(err_msg) = fatal_parse_err {
                                buf.clear();
                                let resp = json!({
                                    "jsonrpc": "2.0",
                                    "id": Value::Null,
                                    "error": {"code": -32700, "message": format!("parse error: {err_msg}")}
                                });
                                if let Ok(mut out) = serde_json::to_vec(&resp) {
                                    out.push(b'\n');
                                    if !matches!(
                                        tokio::time::timeout(SOCKET_WRITE_TIMEOUT, write_half.write_all(&out)).await,
                                        Ok(Ok(()))
                                    ) {
                                        break;
                                    }
                                }
                                continue;
                            }

                            if consumed > 0 {
                                // Also skip trailing ASCII whitespace so idle buffer stays empty.
                                while consumed < buf.len() && buf[consumed].is_ascii_whitespace() {
                                    consumed += 1;
                                }
                                buf.drain(..consumed);
                            }

                            let mut write_failed = false;
                            for val in parsed_vals {
                                let resp = dispatch_json_payload(Arc::clone(&eng), val).await;
                                if let Ok(mut out) = serde_json::to_vec(&resp) {
                                    out.push(b'\n');
                                    if !matches!(
                                        tokio::time::timeout(SOCKET_WRITE_TIMEOUT, write_half.write_all(&out)).await,
                                        Ok(Ok(()))
                                    ) {
                                        write_failed = true;
                                        break;
                                    }
                                }
                            }
                            if write_failed {
                                break;
                            }
                        }
                    });
                }
            }
        }
    });
    Ok(tx)
}

pub fn build_router(
    engine: Arc<ForkEngine>,
    sec_cfg: Arc<crate::security::SecurityConfig>,
) -> Router {
    let max_body = sec_cfg.max_body_bytes;
    Router::new()
        .route("/", get(ws_handler).post(http_rpc_handler))
        .with_state(engine)
        .layer(DefaultBodyLimit::max(max_body))
        .layer(middleware::from_fn_with_state(sec_cfg, security_middleware))
}

async fn http_rpc_handler(
    State(engine): State<Arc<ForkEngine>>,
    Json(payload): Json<Value>,
) -> impl IntoResponse {
    let response = dispatch_json_payload(engine, payload).await;
    Json(response)
}

const MAX_WS_CONNECTIONS: usize = 128;
const MAX_WS_SUBSCRIPTIONS_PER_CONN: usize = 64;

static WS_CONN_SEMAPHORE: std::sync::LazyLock<Arc<Semaphore>> =
    std::sync::LazyLock::new(|| Arc::new(Semaphore::new(MAX_WS_CONNECTIONS)));

async fn ws_handler(
    ws: WebSocketUpgrade,
    State(engine): State<Arc<ForkEngine>>,
) -> impl IntoResponse {
    let max_bytes = engine.config.security.max_body_bytes;
    let Ok(permit) = Arc::clone(&WS_CONN_SEMAPHORE).try_acquire_owned() else {
        return (
            axum::http::StatusCode::SERVICE_UNAVAILABLE,
            "WebSocket connection limit reached",
        )
            .into_response();
    };
    ws.max_message_size(max_bytes)
        .max_frame_size(max_bytes)
        .on_upgrade(move |socket| handle_ws_connection(socket, engine, permit))
}

async fn handle_ws_connection(
    socket: WebSocket,
    engine: Arc<ForkEngine>,
    _permit: tokio::sync::OwnedSemaphorePermit,
) {
    let (mut sink, mut stream) = socket.split();
    let mut events_rx = engine.subscribe_events();
    let mut subs: HashMap<String, String> = HashMap::new();
    let mut next_sub_id: u64 = 1;

    loop {
        tokio::select! {
            msg_opt = stream.next() => {
                let Some(Ok(msg)) = msg_opt else { break; };
                match msg {
                    Message::Text(text) => {
                        let parsed: Result<Value, _> = serde_json::from_str(&text);
                        let resp = match parsed {
                            Ok(val) => {
                                if let Some(method) = val.get("method").and_then(|m| m.as_str()) {
                                    let id = val.get("id").cloned().unwrap_or(Value::Null);
                                    if method == "eth_subscribe" {
                                        let kind = val.get("params")
                                            .and_then(|p| p.as_array())
                                            .and_then(|a| a.first())
                                            .and_then(|k| k.as_str())
                                            .unwrap_or("newHeads")
                                            .to_string();
                                        if subs.len() >= MAX_WS_SUBSCRIPTIONS_PER_CONN {
                                            json!({
                                                "jsonrpc": "2.0",
                                                "id": id,
                                                "error": {"code": -32005, "message": format!("subscription limit ({MAX_WS_SUBSCRIPTIONS_PER_CONN}) reached")}
                                            })
                                        } else {
                                            let sub_id = format!("0x{next_sub_id:x}");
                                            next_sub_id += 1;
                                            subs.insert(sub_id.clone(), kind);
                                            json!({"jsonrpc": "2.0", "id": id, "result": sub_id})
                                        }
                                    } else if method == "eth_unsubscribe" {
                                        let sub_id = val.get("params")
                                            .and_then(|p| p.as_array())
                                            .and_then(|a| a.first())
                                            .and_then(|k| k.as_str())
                                            .unwrap_or("");
                                        let removed = subs.remove(sub_id).is_some();
                                        json!({"jsonrpc": "2.0", "id": id, "result": removed})
                                    } else {
                                        dispatch_json_payload(Arc::clone(&engine), val).await
                                    }
                                } else {
                                    dispatch_json_payload(Arc::clone(&engine), val).await
                                }
                            }
                            Err(e) => json!({
                                "jsonrpc": "2.0",
                                "id": Value::Null,
                                "error": {"code": -32700, "message": format!("parse error: {e}")}
                            }),
                        };
                        if let Ok(s) = serde_json::to_string(&resp)
                            && !matches!(
                                tokio::time::timeout(SOCKET_WRITE_TIMEOUT, sink.send(Message::Text(s.into()))).await,
                                Ok(Ok(()))
                            )
                        {
                            break;
                        }
                    }
                    Message::Close(_) => break,
                    Message::Ping(p) => {
                        if !matches!(
                            tokio::time::timeout(SOCKET_WRITE_TIMEOUT, sink.send(Message::Pong(p))).await,
                            Ok(Ok(()))
                        ) {
                            break;
                        }
                    }
                    _ => {}
                }
            }
            ev = events_rx.recv() => {
                if let Ok(event) = ev {
                    for (sub_id, kind) in &subs {
                        let notif_opt = match (&event, kind.as_str()) {
                            (ForkEvent::NewHead(rec), "newHeads") => {
                                Some(json!({
                                    "jsonrpc": "2.0",
                                    "method": "eth_subscription",
                                    "params": {
                                        "subscription": sub_id,
                                        "result": format_rpc_block(&rec.block, rec.block_hash, &rec.senders, &rec.tx_hashes, false),
                                    }
                                }))
                            }
                            (ForkEvent::PendingTx(hash), "newPendingTransactions") => {
                                Some(json!({
                                    "jsonrpc": "2.0",
                                    "method": "eth_subscription",
                                    "params": {
                                        "subscription": sub_id,
                                        "result": format!("{hash:#x}"),
                                    }
                                }))
                            }
                            (ForkEvent::NewHead(rec), "logs") => {
                                let mut log_idx = 0u64;
                                for (tx_idx, receipt) in rec.receipts.iter().enumerate() {
                                    let tx_hash = rec.tx_hashes.get(tx_idx).copied().unwrap_or_default();
                                    for log in &receipt.logs {
                                        let notif = json!({
                                            "jsonrpc": "2.0",
                                            "method": "eth_subscription",
                                            "params": {
                                                "subscription": sub_id,
                                                "result": format_rpc_log(log, rec.block.header.number, rec.block_hash, tx_hash, tx_idx as u64, log_idx),
                                            }
                                        });
                                        if let Ok(s) = serde_json::to_string(&notif)
                                            && !matches!(
                                                tokio::time::timeout(SOCKET_WRITE_TIMEOUT, sink.send(Message::Text(s.into()))).await,
                                                Ok(Ok(()))
                                            )
                                        {
                                            return;
                                        }
                                        log_idx += 1;
                                    }
                                }
                                None
                            }
                            _ => None,
                        };
                        if let Some(notif) = notif_opt
                            && let Ok(s) = serde_json::to_string(&notif)
                            && !matches!(
                                tokio::time::timeout(SOCKET_WRITE_TIMEOUT, sink.send(Message::Text(s.into()))).await,
                                Ok(Ok(()))
                            )
                        {
                            return;
                        }
                    }
                }
            }
        }
    }
}

/// Methods that are strictly O(1) in-memory and never perform EVM execution, disk I/O, or remote
/// network calls — executed inline with zero Tokio `spawn_blocking` thread-hop overhead!
#[inline]
fn is_fast_inline_method(method: &str) -> bool {
    matches!(
        method,
        "web3_clientVersion"
            | "web3_sha3"
            | "net_version"
            | "net_listening"
            | "net_peerCount"
            | "eth_chainId"
            | "eth_syncing"
            | "eth_blockNumber"
            | "eth_coinbase"
            | "eth_accounts"
            | "eth_gasPrice"
            | "eth_maxPriorityFeePerGas"
            | "eth_blobBaseFee"
            | "eth_feeHistory"
            | "eth_getTransactionByHash"
            | "eth_getTransactionReceipt"
            | "eth_getUncleCountByBlockNumber"
            | "eth_getUncleCountByBlockHash"
            | "eth_newBlockFilter"
            | "eth_newPendingTransactionFilter"
            | "eth_uninstallFilter"
            | "txpool_status"
            | "txpool_content"
            | "txpool_inspect"
            | "evm_snapshot"
            | "evm_revert"
            | "evm_setAutomine"
            | "anvil_setAutomine"
            | "anvil_getAutomine"
            | "evm_setIntervalMining"
            | "anvil_setIntervalMining"
            | "evm_increaseTime"
            | "anvil_increaseTime"
            | "evm_setNextBlockTimestamp"
            | "anvil_setNextBlockTimestamp"
            | "anvil_setTime"
            | "anvil_setBlockTimestampInterval"
            | "anvil_removeBlockTimestampInterval"
            | "anvil_setNextBlockBaseFeePerGas"
            | "hardhat_setNextBlockBaseFeePerGas"
            | "evm_setBlockGasLimit"
            | "anvil_setBlockGasLimit"
            | "anvil_setCoinbase"
            | "hardhat_setCoinbase"
            | "anvil_setPrevRandao"
            | "hardhat_setPrevRandao"
            | "anvil_setChainId"
            | "hardhat_setChainId"
            | "anvil_impersonateAccount"
            | "hardhat_impersonateAccount"
            | "anvil_stopImpersonatingAccount"
            | "hardhat_stopImpersonatingAccount"
            | "anvil_autoImpersonateAccount"
            | "anvil_setLoggingEnabled"
            | "anvil_dropTransaction"
            | "hardhat_dropTransaction"
            | "anvil_dropAllTransactions"
            | "anvil_removePoolTransactions"
            | "anvil_nodeInfo"
            | "anvil_metadata"
    )
}

pub async fn dispatch_json_payload(engine: Arc<ForkEngine>, payload: Value) -> Value {
    match payload {
        Value::Array(batch) => {
            if batch.is_empty() {
                return json!({
                    "jsonrpc": "2.0",
                    "id": Value::Null,
                    "error": {"code": -32600, "message": "empty batch"}
                });
            }
            if batch.len() > 1024 {
                return json!({
                    "jsonrpc": "2.0",
                    "id": Value::Null,
                    "error": {"code": -32005, "message": "batch exceeds maximum 1024 requests"}
                });
            }
            let deadline = tokio::time::Instant::now() + engine.config.security.call_timeout;
            let mut results = Vec::with_capacity(batch.len());
            for item in batch {
                let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
                if remaining.is_zero() {
                    let id = item.get("id").cloned().unwrap_or(Value::Null);
                    results.push(json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "error": {"code": -32005, "message": "batch exceeded call timeout"}
                    }));
                    continue;
                }
                results.push(
                    dispatch_single_request_with_timeout(Arc::clone(&engine), item, remaining)
                        .await,
                );
            }
            Value::Array(results)
        }
        single => dispatch_single_request(engine, single).await,
    }
}

async fn dispatch_single_request(engine: Arc<ForkEngine>, req: Value) -> Value {
    let timeout = engine.config.security.call_timeout;
    dispatch_single_request_with_timeout(engine, req, timeout).await
}

async fn dispatch_single_request_with_timeout(
    engine: Arc<ForkEngine>,
    req: Value,
    timeout: Duration,
) -> Value {
    let id = req.get("id").cloned().unwrap_or(Value::Null);
    let Some(method) = req
        .get("method")
        .and_then(|m| m.as_str())
        .map(str::to_string)
    else {
        return json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": {"code": -32600, "message": "invalid JSON-RPC request: missing method"}
        });
    };
    let params = match req.get("params") {
        None => Vec::new(),
        Some(Value::Array(arr)) => arr.clone(),
        Some(_) => {
            return json!({
                "jsonrpc": "2.0",
                "id": id,
                "error": {"code": -32602, "message": "invalid JSON-RPC params: expected array"}
            });
        }
    };

    let res = if is_fast_inline_method(&method) {
        dispatch_method(&engine, &method, &params)
    } else {
        let m_owned = method.clone();
        let handle =
            tokio::task::spawn_blocking(move || dispatch_method(&engine, &m_owned, &params));
        match tokio::time::timeout(timeout, handle).await {
            Ok(joined) => joined
                .unwrap_or_else(|e| Err(ForkError::Internal(format!("worker join error: {e}")))),
            Err(_) => Err(ForkError::ResourceLimit(format!(
                "RPC method '{method}' exceeded call timeout ({}s)",
                timeout.as_secs()
            ))),
        }
    };

    match res {
        Ok(result) => json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": result,
        }),
        Err(err) => {
            let mut err_obj = json!({
                "code": err.rpc_code(),
                "message": err.to_string(),
            });
            if let Some(data) = err.rpc_data()
                && let Some(map) = err_obj.as_object_mut()
            {
                map.insert("data".to_string(), data);
            }
            json!({
                "jsonrpc": "2.0",
                "id": id,
                "error": err_obj,
            })
        }
    }
}

fn dispatch_method(
    engine: &ForkEngine,
    method: &str,
    params: &[Value],
) -> Result<Value, ForkError> {
    match method {
        // -----------------------------------------------------------------
        // web3_* & net_*
        // -----------------------------------------------------------------
        "web3_clientVersion" => Ok(json!(format!(
            "ethrex-fork/v{}/{}",
            env!("CARGO_PKG_VERSION"),
            engine.backend_kind()
        ))),
        "web3_sha3" => {
            let data = parse_hex_bytes(param_str(params, 0, "data")?)?;
            let h = H256(keccak_hash(&data));
            Ok(json!(format!("{h:#x}")))
        }
        "net_version" => Ok(json!(engine.chain_id().to_string())),
        "net_listening" => Ok(json!(true)),
        "net_peerCount" => Ok(json!("0x0")),

        // -----------------------------------------------------------------
        // eth_* chain & account queries
        // -----------------------------------------------------------------
        "eth_chainId" => Ok(json!(format!("0x{:x}", engine.chain_id()))),
        "eth_syncing" => Ok(json!(false)),
        "eth_blockNumber" => Ok(json!(format!("0x{:x}", engine.block_number()))),
        "eth_coinbase" => Ok(json!(format!("{:#x}", engine.head_header().coinbase))),
        "eth_accounts" => {
            let addrs: Vec<String> = engine
                .dev_accounts
                .iter()
                .map(|a| format!("{:#x}", a.address))
                .collect();
            Ok(json!(addrs))
        }
        "eth_gasPrice" => {
            let base = engine
                .head_header()
                .base_fee_per_gas
                .unwrap_or(1_000_000_000);
            Ok(json!(format!("0x{:x}", base.saturating_add(1_000_000_000))))
        }
        "eth_maxPriorityFeePerGas" => Ok(json!("0x3b9aca00")),
        "eth_blobBaseFee" => Ok(json!("0x1")),
        "eth_feeHistory" => {
            let block_count = parse_u64_or_hex(
                params
                    .first()
                    .ok_or_else(|| ForkError::InvalidParams("missing blockCount".into()))?,
            )?
            .min(1024);
            let newest = engine.block_number();
            let oldest = newest.saturating_sub(block_count.saturating_sub(1));
            let base = engine
                .head_header()
                .base_fee_per_gas
                .unwrap_or(1_000_000_000);
            let mut base_fees = Vec::with_capacity((block_count + 1) as usize);
            let mut ratios = Vec::with_capacity(block_count as usize);
            for _ in 0..block_count {
                base_fees.push(format!("0x{base:x}"));
                ratios.push(0.5);
            }
            base_fees.push(format!("0x{base:x}"));
            Ok(json!({
                "oldestBlock": format!("0x{oldest:x}"),
                "baseFeePerGas": base_fees,
                "gasUsedRatio": ratios,
                "reward": vec![vec!["0x3b9aca00"]; block_count as usize],
            }))
        }
        "eth_getBalance" => {
            let addr = parse_hex_address(param_str(params, 0, "address")?)?;
            let tag = opt_block_tag(params.get(1));
            let bal = engine.get_balance(addr, tag.as_deref())?;
            Ok(json!(format!("{bal:#x}")))
        }
        "eth_getTransactionCount" => {
            let addr = parse_hex_address(param_str(params, 0, "address")?)?;
            let tag = opt_block_tag(params.get(1));
            let nonce = engine.get_transaction_count(addr, tag.as_deref())?;
            Ok(json!(format!("0x{nonce:x}")))
        }
        "eth_getCode" => {
            let addr = parse_hex_address(param_str(params, 0, "address")?)?;
            let tag = opt_block_tag(params.get(1));
            let code = engine.get_code(addr, tag.as_deref())?;
            Ok(json!(format!("0x{}", hex::encode(&code))))
        }
        "eth_getStorageAt" => {
            let addr = parse_hex_address(param_str(params, 0, "address")?)?;
            let slot = parse_hex_h256(param_str(params, 1, "slot")?)?;
            let tag = opt_block_tag(params.get(2));
            let val = engine.get_storage_at(addr, slot, tag.as_deref())?;
            Ok(json!(format!("0x{val:064x}")))
        }
        "eth_getProof" => {
            let addr = parse_hex_address(param_str(params, 0, "address")?)?;
            let slots_val = params
                .get(1)
                .and_then(|v| v.as_array())
                .ok_or_else(|| ForkError::InvalidParams("missing storageKeys array".into()))?;
            let mut slots = Vec::with_capacity(slots_val.len());
            for sv in slots_val {
                let s = sv
                    .as_str()
                    .ok_or_else(|| ForkError::InvalidParams("storage key must be string".into()))?;
                slots.push(parse_hex_h256(s)?);
            }
            let tag = opt_block_tag(params.get(2));
            engine.get_proof(addr, &slots, tag.as_deref())
        }

        // -----------------------------------------------------------------
        // eth_* call, estimateGas, accessList, simulateV1, sendTransaction, sign*
        // -----------------------------------------------------------------
        "eth_call" => {
            let tx = parse_generic_tx(
                params
                    .first()
                    .ok_or_else(|| ForkError::InvalidParams("missing call object".into()))?,
            )?;
            let tag = opt_block_tag(params.get(1));
            let overrides = params.get(2).map(parse_state_overrides).transpose()?;
            let out = engine.eth_call(tx, tag.as_deref(), overrides)?;
            Ok(json!(format!("0x{}", hex::encode(&out))))
        }
        "eth_estimateGas" => {
            let tx = parse_generic_tx(
                params
                    .first()
                    .ok_or_else(|| ForkError::InvalidParams("missing call object".into()))?,
            )?;
            let tag = opt_block_tag(params.get(1));
            let overrides = params.get(2).map(parse_state_overrides).transpose()?;
            let gas = engine.eth_estimate_gas(tx, tag.as_deref(), overrides)?;
            Ok(json!(format!("0x{gas:x}")))
        }
        "eth_createAccessList" => {
            let tx = parse_generic_tx(
                params
                    .first()
                    .ok_or_else(|| ForkError::InvalidParams("missing call object".into()))?,
            )?;
            let tag = opt_block_tag(params.get(1));
            let (gas_used, list, err) = engine.eth_create_access_list(tx, tag.as_deref())?;
            let entries: Vec<Value> = list
                .into_iter()
                .map(|(addr, keys)| {
                    json!({
                        "address": format!("{addr:#x}"),
                        "storageKeys": keys.into_iter().map(|k| format!("{k:#x}")).collect::<Vec<_>>(),
                    })
                })
                .collect();
            let mut obj = json!({
                "accessList": entries,
                "gasUsed": format!("0x{gas_used:x}"),
            });
            if let Some(e) = err
                && let Some(m) = obj.as_object_mut()
            {
                m.insert("error".to_string(), json!(e));
            }
            Ok(obj)
        }
        "eth_simulateV1" => {
            let payload = params.first().and_then(|v| v.as_object()).ok_or_else(|| {
                ForkError::InvalidParams("missing simulateV1 payload object".into())
            })?;
            let tag = opt_block_tag(params.get(1));
            let validation = payload
                .get("validation")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let trace_transfers = payload
                .get("traceTransfers")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let blocks_arr = payload
                .get("blockStateCalls")
                .and_then(|v| v.as_array())
                .ok_or_else(|| ForkError::InvalidParams("missing blockStateCalls array".into()))?;

            let mut specs = Vec::with_capacity(blocks_arr.len());
            for b_val in blocks_arr {
                let b_obj = b_val.as_object().ok_or_else(|| {
                    ForkError::InvalidParams("blockStateCall must be object".into())
                })?;
                let mut spec = ForkSimulateBlockSpec::default();
                if let Some(bo) = b_obj.get("blockOverrides").and_then(|v| v.as_object()) {
                    if let Some(n) = bo.get("number").filter(|x| !x.is_null()) {
                        spec.number = Some(parse_u64_or_hex(n)?);
                    }
                    if let Some(t) = bo.get("time").filter(|x| !x.is_null()) {
                        spec.timestamp = Some(parse_u64_or_hex(t)?);
                    }
                    if let Some(gl) = bo.get("gasLimit").filter(|x| !x.is_null()) {
                        spec.gas_limit = Some(parse_u64_or_hex(gl)?);
                    }
                    if let Some(cb) = bo.get("feeRecipient").and_then(|x| x.as_str()) {
                        spec.coinbase = Some(parse_hex_address(cb)?);
                    }
                    if let Some(pr) = bo.get("prevRandao").and_then(|x| x.as_str()) {
                        spec.prev_randao = Some(parse_hex_h256(pr)?);
                    }
                    if let Some(bf) = bo.get("baseFeePerGas").filter(|x| !x.is_null()) {
                        spec.base_fee_per_gas = Some(parse_u64_or_hex(bf)?);
                    }
                }
                if let Some(so) = b_obj.get("stateOverrides") {
                    spec.state_overrides = parse_state_overrides(so)?;
                }
                if let Some(calls) = b_obj.get("calls").and_then(|v| v.as_array()) {
                    for c in calls {
                        spec.calls.push(parse_generic_tx(c)?);
                    }
                }
                specs.push(spec);
            }
            let blocks =
                engine.eth_simulate_v1(specs, tag.as_deref(), validation, trace_transfers)?;
            Ok(Value::Array(blocks))
        }
        "eth_sendRawTransaction" => {
            let raw = parse_hex_bytes(param_str(params, 0, "rawTx")?)?;
            let hash = engine.send_raw_transaction(&raw)?;
            Ok(json!(format!("{hash:#x}")))
        }
        "eth_sendTransaction" => {
            let tx = parse_generic_tx(
                params
                    .first()
                    .ok_or_else(|| ForkError::InvalidParams("missing tx object".into()))?,
            )?;
            let hash = engine.send_transaction(tx, false)?;
            Ok(json!(format!("{hash:#x}")))
        }
        "eth_sendUnsignedTransaction" => {
            let tx = parse_generic_tx(
                params
                    .first()
                    .ok_or_else(|| ForkError::InvalidParams("missing tx object".into()))?,
            )?;
            let hash = engine.send_transaction(tx, true)?;
            Ok(json!(format!("{hash:#x}")))
        }
        "eth_sign" => {
            let addr = parse_hex_address(param_str(params, 0, "address")?)?;
            let msg = parse_hex_bytes(param_str(params, 1, "message")?)?;
            let acct = engine
                .dev_accounts
                .iter()
                .find(|a| a.address == addr)
                .ok_or_else(|| ForkError::TxRejected(format!("no signing key for {addr:#x}")))?;
            let sig = acct.sign_eth_message(&msg)?;
            Ok(json!(format!("0x{}", hex::encode(sig))))
        }
        "personal_sign" => {
            let msg = parse_hex_bytes(param_str(params, 0, "message")?)?;
            let addr = parse_hex_address(param_str(params, 1, "address")?)?;
            let acct = engine
                .dev_accounts
                .iter()
                .find(|a| a.address == addr)
                .ok_or_else(|| ForkError::TxRejected(format!("no signing key for {addr:#x}")))?;
            let sig = acct.sign_eth_message(&msg)?;
            Ok(json!(format!("0x{}", hex::encode(sig))))
        }
        "eth_signTypedData_v4" | "eth_signTypedData" => {
            let addr = parse_hex_address(param_str(params, 0, "address")?)?;
            let data_param = params
                .get(1)
                .ok_or_else(|| ForkError::InvalidParams("missing typedData param".into()))?;
            let typed_val: Value = match data_param {
                Value::String(s) => serde_json::from_str(s).map_err(|e| {
                    ForkError::InvalidParams(format!("invalid EIP-712 JSON string: {e}"))
                })?,
                other => other.clone(),
            };
            let acct = engine
                .dev_accounts
                .iter()
                .find(|a| a.address == addr)
                .ok_or_else(|| ForkError::TxRejected(format!("no signing key for {addr:#x}")))?;
            let sig = acct.sign_typed_data_v4(&typed_val)?;
            Ok(json!(format!("0x{}", hex::encode(sig))))
        }

        // -----------------------------------------------------------------
        // eth_* blocks, txs, receipts, logs, filters
        // -----------------------------------------------------------------
        "eth_getBlockByNumber" => {
            let tag = opt_block_tag(params.first()).unwrap_or_else(|| "latest".to_string());
            let full_txs = params.get(1).and_then(|v| v.as_bool()).unwrap_or(false);
            match engine.get_block_by_number(&tag)? {
                Some((block, hash, senders, tx_hashes)) => Ok(format_rpc_block(
                    &block, hash, &senders, &tx_hashes, full_txs,
                )),
                None => Ok(Value::Null),
            }
        }
        "eth_getBlockByHash" => {
            let hash = parse_hex_h256(param_str(params, 0, "blockHash")?)?;
            let full_txs = params.get(1).and_then(|v| v.as_bool()).unwrap_or(false);
            match engine.get_block_by_hash(hash)? {
                Some((block, h, senders, tx_hashes)) => {
                    Ok(format_rpc_block(&block, h, &senders, &tx_hashes, full_txs))
                }
                None => Ok(Value::Null),
            }
        }
        "eth_getBlockTransactionCountByNumber" => {
            let tag = opt_block_tag(params.first()).unwrap_or_else(|| "latest".to_string());
            match engine.get_block_by_number(&tag)? {
                Some((block, _, _, _)) => {
                    Ok(json!(format!("0x{:x}", block.body.transactions.len())))
                }
                None => Ok(Value::Null),
            }
        }
        "eth_getBlockTransactionCountByHash" => {
            let hash = parse_hex_h256(param_str(params, 0, "blockHash")?)?;
            match engine.get_block_by_hash(hash)? {
                Some((block, _, _, _)) => {
                    Ok(json!(format!("0x{:x}", block.body.transactions.len())))
                }
                None => Ok(Value::Null),
            }
        }
        "eth_getUncleCountByBlockNumber" | "eth_getUncleCountByBlockHash" => Ok(json!("0x0")),
        "eth_getBlockReceipts" => {
            let tag = opt_block_tag(params.first()).unwrap_or_else(|| "latest".to_string());
            let Some(rec) = engine.get_block_record(&tag)? else {
                return Ok(json!([]));
            };
            let base_fee = rec.block.header.base_fee_per_gas.unwrap_or(0);
            let mut prev_cum = 0u64;
            let mut log_offset = 0u64;
            let mut out = Vec::with_capacity(rec.receipts.len());
            for (i, r) in rec.receipts.iter().enumerate() {
                let tx = &rec.block.body.transactions[i];
                let sender = rec.senders[i];
                let tx_hash = rec.tx_hashes[i];
                let gas_used = r.cumulative_gas_used.saturating_sub(prev_cum);
                prev_cum = r.cumulative_gas_used;
                out.push(format_rpc_receipt(
                    tx,
                    sender,
                    tx_hash,
                    r,
                    gas_used,
                    rec.block.header.number,
                    rec.block_hash,
                    i as u64,
                    base_fee,
                    log_offset,
                ));
                log_offset += r.logs.len() as u64;
            }
            Ok(Value::Array(out))
        }
        "eth_getBlockAccessList" => {
            let tag = opt_block_tag(params.first()).unwrap_or_else(|| "latest".to_string());
            match engine.get_block_record(&tag)? {
                Some(rec) => match rec.block_access_list {
                    Some(ref bal) => {
                        serde_json::to_value(bal).map_err(|e| ForkError::Internal(e.to_string()))
                    }
                    None => Ok(Value::Null),
                },
                None => Ok(Value::Null),
            }
        }
        "eth_getTransactionByHash" => {
            let hash = parse_hex_h256(param_str(params, 0, "txHash")?)?;
            match engine.get_tx_location(hash) {
                Some(loc) => Ok(format_rpc_tx(
                    &loc.tx,
                    loc.sender,
                    hash,
                    Some(loc.block_number),
                    Some(loc.block_hash),
                    Some(loc.block_timestamp),
                    Some(loc.tx_index as u64),
                )),
                None => Ok(Value::Null),
            }
        }
        "eth_getTransactionByBlockNumberAndIndex" => {
            let tag = opt_block_tag(params.first()).unwrap_or_else(|| "latest".to_string());
            let idx = parse_u64_or_hex(
                params
                    .get(1)
                    .ok_or_else(|| ForkError::InvalidParams("missing index".into()))?,
            )? as usize;
            match engine.get_block_by_number(&tag)? {
                Some((block, bhash, senders, hashes)) if idx < block.body.transactions.len() => {
                    Ok(format_rpc_tx(
                        &block.body.transactions[idx],
                        senders[idx],
                        hashes[idx],
                        Some(block.header.number),
                        Some(bhash),
                        Some(block.header.timestamp),
                        Some(idx as u64),
                    ))
                }
                _ => Ok(Value::Null),
            }
        }
        "eth_getTransactionByBlockHashAndIndex" => {
            let bhash = parse_hex_h256(param_str(params, 0, "blockHash")?)?;
            let idx = parse_u64_or_hex(
                params
                    .get(1)
                    .ok_or_else(|| ForkError::InvalidParams("missing index".into()))?,
            )? as usize;
            match engine.get_block_by_hash(bhash)? {
                Some((block, bh, senders, hashes)) if idx < block.body.transactions.len() => {
                    Ok(format_rpc_tx(
                        &block.body.transactions[idx],
                        senders[idx],
                        hashes[idx],
                        Some(block.header.number),
                        Some(bh),
                        Some(block.header.timestamp),
                        Some(idx as u64),
                    ))
                }
                _ => Ok(Value::Null),
            }
        }
        "eth_getTransactionReceipt" => {
            let hash = parse_hex_h256(param_str(params, 0, "txHash")?)?;
            let Some(loc) = engine.get_tx_location(hash) else {
                return Ok(Value::Null);
            };
            let (gas_used, base_fee, log_offset) =
                if let Some(rec) = engine.get_block_record(&format!("0x{:x}", loc.block_number))? {
                    let prev = if loc.tx_index > 0 {
                        rec.receipts[loc.tx_index - 1].cumulative_gas_used
                    } else {
                        0
                    };
                    let offset: u64 = rec.receipts[..loc.tx_index]
                        .iter()
                        .map(|r| r.logs.len() as u64)
                        .sum();
                    (
                        loc.receipt.cumulative_gas_used.saturating_sub(prev),
                        rec.block.header.base_fee_per_gas.unwrap_or(0),
                        offset,
                    )
                } else {
                    (loc.receipt.cumulative_gas_used, 0, 0)
                };
            Ok(format_rpc_receipt(
                &loc.tx,
                loc.sender,
                hash,
                &loc.receipt,
                gas_used,
                loc.block_number,
                loc.block_hash,
                loc.tx_index as u64,
                base_fee,
                log_offset,
            ))
        }
        "eth_getLogs" => {
            let (from, to, addrs, topics) =
                parse_log_filter(params.first(), engine.block_number())?;
            let logs = engine.get_logs(from, to, &addrs, &topics)?;
            Ok(Value::Array(logs))
        }
        "eth_newFilter" => {
            let head = engine.block_number();
            let (from, to, addrs, topics) = parse_log_filter(params.first(), head)?;
            let id = engine.install_filter(ForkFilter::Logs {
                from_block: from,
                to_block: to,
                addresses: addrs,
                topics,
                last_polled_block: head,
            })?;
            Ok(json!(format!("0x{id:x}")))
        }
        "eth_newBlockFilter" => {
            let id = engine.install_filter(ForkFilter::Blocks {
                last_polled_block: engine.block_number(),
            })?;
            Ok(json!(format!("0x{id:x}")))
        }
        "eth_newPendingTransactionFilter" => {
            let id = engine.install_filter(ForkFilter::PendingTxs { seen: Vec::new() })?;
            Ok(json!(format!("0x{id:x}")))
        }
        "eth_getFilterChanges" | "eth_getFilterLogs" => {
            let id = parse_u64_or_hex(
                params
                    .first()
                    .ok_or_else(|| ForkError::InvalidParams("missing filterId".into()))?,
            )?;
            let changes = engine.poll_filter_changes(id)?;
            Ok(Value::Array(changes))
        }
        "eth_uninstallFilter" => {
            let id = parse_u64_or_hex(
                params
                    .first()
                    .ok_or_else(|| ForkError::InvalidParams("missing filterId".into()))?,
            )?;
            Ok(json!(engine.uninstall_filter(id)))
        }

        // -----------------------------------------------------------------
        // debug_* & txpool_*
        // -----------------------------------------------------------------
        "debug_traceCall" => {
            let tx = parse_generic_tx(
                params
                    .first()
                    .ok_or_else(|| ForkError::InvalidParams("missing call object".into()))?,
            )?;
            let tag = opt_block_tag(params.get(1));
            let (tracer, only_top, with_log, diff_mode) = parse_trace_opts(params.get(2));
            engine.trace_call(tx, tag.as_deref(), &tracer, only_top, with_log, diff_mode)
        }
        "debug_traceTransaction" => {
            let tx_hash = parse_hex_h256(param_str(params, 0, "txHash")?)?;
            let (tracer, only_top, with_log, diff_mode) = parse_trace_opts(params.get(1));
            engine.trace_transaction(tx_hash, &tracer, only_top, with_log, diff_mode)
        }
        "debug_traceBlockByNumber" => {
            let tag = opt_block_tag(params.first()).unwrap_or_else(|| "latest".to_string());
            let (tracer, only_top, with_log, diff_mode) = parse_trace_opts(params.get(1));
            Ok(Value::Array(engine.trace_block(
                &tag, &tracer, only_top, with_log, diff_mode,
            )?))
        }
        "debug_traceBlockByHash" => {
            let bhash = parse_hex_h256(param_str(params, 0, "blockHash")?)?;
            let (tracer, only_top, with_log, diff_mode) = parse_trace_opts(params.get(1));
            let Some((block, _, _, _)) = engine.get_block_by_hash(bhash)? else {
                return Err(ForkError::NotFound(format!("block {bhash:#x} not found")));
            };
            let tag = format!("0x{:x}", block.header.number);
            Ok(Value::Array(engine.trace_block(
                &tag, &tracer, only_top, with_log, diff_mode,
            )?))
        }
        "debug_executionWitness" => {
            let tag = opt_block_tag(params.first()).unwrap_or_else(|| "latest".to_string());
            engine.execution_witness(&tag)
        }
        "txpool_status" => Ok(engine.txpool_status()),
        "txpool_content" | "txpool_inspect" => Ok(engine.txpool_content()),

        // -----------------------------------------------------------------
        // Anvil / Hardhat / EVM Cheatcode Namespace
        // -----------------------------------------------------------------
        "anvil_impersonateAccount" | "hardhat_impersonateAccount" => {
            let addr = parse_hex_address(param_str(params, 0, "address")?)?;
            engine.impersonate_account(addr, true)?;
            Ok(Value::Null)
        }
        "anvil_stopImpersonatingAccount" | "hardhat_stopImpersonatingAccount" => {
            let addr = parse_hex_address(param_str(params, 0, "address")?)?;
            engine.impersonate_account(addr, false)?;
            Ok(Value::Null)
        }
        "anvil_autoImpersonateAccount" => {
            let enabled = params
                .first()
                .and_then(|v| v.as_bool())
                .ok_or_else(|| ForkError::InvalidParams("expected boolean".into()))?;
            engine.set_auto_impersonate(enabled)?;
            Ok(Value::Null)
        }
        "anvil_setBalance" | "hardhat_setBalance" => {
            let addr = parse_hex_address(param_str(params, 0, "address")?)?;
            let bal = parse_u256_or_hex(
                params
                    .get(1)
                    .ok_or_else(|| ForkError::InvalidParams("missing balance".into()))?,
            )?;
            engine.set_balance(addr, bal)?;
            Ok(Value::Null)
        }
        "anvil_setCode" | "hardhat_setCode" => {
            let addr = parse_hex_address(param_str(params, 0, "address")?)?;
            let code = parse_hex_bytes(param_str(params, 1, "code")?)?;
            engine.set_code(addr, code)?;
            Ok(Value::Null)
        }
        "anvil_setNonce" | "hardhat_setNonce" => {
            let addr = parse_hex_address(param_str(params, 0, "address")?)?;
            let nonce = parse_u64_or_hex(
                params
                    .get(1)
                    .ok_or_else(|| ForkError::InvalidParams("missing nonce".into()))?,
            )?;
            engine.set_nonce(addr, nonce)?;
            Ok(Value::Null)
        }
        "anvil_setStorageAt" | "hardhat_setStorageAt" => {
            let addr = parse_hex_address(param_str(params, 0, "address")?)?;
            let slot = parse_hex_h256(param_str(params, 1, "slot")?)?;
            let val = parse_u256_or_hex(
                params
                    .get(2)
                    .ok_or_else(|| ForkError::InvalidParams("missing value".into()))?,
            )?;
            engine.set_storage_at(addr, slot, val)?;
            Ok(Value::Null)
        }
        "evm_snapshot" => {
            let id = engine.snapshot()?;
            Ok(json!(format!("0x{id:x}")))
        }
        "evm_revert" => {
            let id = parse_u64_or_hex(
                params
                    .first()
                    .ok_or_else(|| ForkError::InvalidParams("missing snapshotId".into()))?,
            )?;
            Ok(json!(engine.revert(id)?))
        }
        "evm_mine" => {
            let (count, interval) = match params.first() {
                None | Some(Value::Null) => (1u64, None),
                Some(Value::Object(map)) => {
                    let c = map
                        .get("blocks")
                        .map(parse_u64_or_hex)
                        .transpose()?
                        .unwrap_or(1);
                    let iv = map.get("interval").map(parse_u64_or_hex).transpose()?;
                    (c, iv)
                }
                Some(v) => {
                    let ts = parse_u64_or_hex(v)?;
                    engine.set_next_block_timestamp(ts)?;
                    (1u64, None)
                }
            };
            engine.mine_blocks(count, interval)?;
            Ok(json!("0x0"))
        }
        "anvil_mine" | "hardhat_mine" => {
            let count = match params.first() {
                None | Some(Value::Null) => 1u64,
                Some(v) => parse_u64_or_hex(v)?,
            };
            let interval = match params.get(1) {
                None | Some(Value::Null) => None,
                Some(v) => Some(parse_u64_or_hex(v)?),
            };
            engine.mine_blocks(count, interval)?;
            Ok(Value::Null)
        }
        "anvil_mineDetailed" => {
            let (count, interval) = match params.first() {
                None | Some(Value::Null) => (1u64, None),
                Some(Value::Object(map)) => {
                    let c = map
                        .get("blocks")
                        .map(parse_u64_or_hex)
                        .transpose()?
                        .unwrap_or(1);
                    let iv = map.get("interval").map(parse_u64_or_hex).transpose()?;
                    (c, iv)
                }
                Some(v) => {
                    let c = parse_u64_or_hex(v)?;
                    let iv = match params.get(1) {
                        None | Some(Value::Null) => None,
                        Some(x) => Some(parse_u64_or_hex(x)?),
                    };
                    (c, iv)
                }
            };
            let recs = engine.mine_blocks_detailed(count, interval)?;
            let blocks: Vec<Value> = recs
                .iter()
                .map(|r| format_rpc_block(&r.block, r.block_hash, &r.senders, &r.tx_hashes, true))
                .collect();
            Ok(Value::Array(blocks))
        }
        "evm_setAutomine" | "anvil_setAutomine" => {
            let enabled = params
                .first()
                .and_then(|v| v.as_bool())
                .ok_or_else(|| ForkError::InvalidParams("expected boolean".into()))?;
            engine.set_automine(enabled)?;
            Ok(Value::Null)
        }
        "anvil_getAutomine" => Ok(json!(engine.get_automine())),
        "evm_setIntervalMining" | "anvil_setIntervalMining" => {
            let secs = parse_u64_or_hex(
                params
                    .first()
                    .ok_or_else(|| ForkError::InvalidParams("missing interval".into()))?,
            )?;
            engine.set_interval_mining(secs)?;
            Ok(Value::Null)
        }
        "evm_increaseTime" | "anvil_increaseTime" => {
            let delta = parse_i64_or_hex(
                params
                    .first()
                    .ok_or_else(|| ForkError::InvalidParams("missing seconds".into()))?,
            )?;
            let total = engine.increase_time(delta)?;
            Ok(json!(total))
        }
        "evm_setNextBlockTimestamp" | "anvil_setNextBlockTimestamp" => {
            let ts = parse_u64_or_hex(
                params
                    .first()
                    .ok_or_else(|| ForkError::InvalidParams("missing timestamp".into()))?,
            )?;
            engine.set_next_block_timestamp(ts)?;
            Ok(Value::Null)
        }
        "anvil_setTime" => {
            let ts = parse_u64_or_hex(
                params
                    .first()
                    .ok_or_else(|| ForkError::InvalidParams("missing timestamp".into()))?,
            )?;
            let diff = engine.set_time(ts)?;
            Ok(json!(diff))
        }
        "anvil_setBlockTimestampInterval" => {
            let iv = parse_u64_or_hex(
                params
                    .first()
                    .ok_or_else(|| ForkError::InvalidParams("missing interval".into()))?,
            )?;
            engine.set_block_timestamp_interval(Some(iv))?;
            Ok(Value::Null)
        }
        "anvil_removeBlockTimestampInterval" => {
            engine.set_block_timestamp_interval(None)?;
            Ok(json!(true))
        }
        "anvil_setNextBlockBaseFeePerGas" | "hardhat_setNextBlockBaseFeePerGas" => {
            let fee = parse_u64_or_hex(
                params
                    .first()
                    .ok_or_else(|| ForkError::InvalidParams("missing baseFee".into()))?,
            )?;
            engine.set_next_block_base_fee(fee)?;
            Ok(Value::Null)
        }
        "evm_setBlockGasLimit" | "anvil_setBlockGasLimit" => {
            let limit = parse_u64_or_hex(
                params
                    .first()
                    .ok_or_else(|| ForkError::InvalidParams("missing gasLimit".into()))?,
            )?;
            engine.set_block_gas_limit(limit)?;
            Ok(json!(true))
        }
        "anvil_setCoinbase" | "hardhat_setCoinbase" => {
            let addr = parse_hex_address(param_str(params, 0, "coinbase")?)?;
            engine.set_coinbase(addr)?;
            Ok(Value::Null)
        }
        "anvil_setPrevRandao" | "hardhat_setPrevRandao" => {
            let h = parse_hex_h256(param_str(params, 0, "prevRandao")?)?;
            engine.set_prev_randao(h)?;
            Ok(Value::Null)
        }
        "anvil_setChainId" | "hardhat_setChainId" => {
            let cid = parse_u64_or_hex(
                params
                    .first()
                    .ok_or_else(|| ForkError::InvalidParams("missing chainId".into()))?,
            )?;
            engine.set_chain_id(cid)?;
            Ok(Value::Null)
        }
        "anvil_setLoggingEnabled" | "hardhat_setLoggingEnabled" => {
            let enabled = params
                .first()
                .and_then(|v| v.as_bool())
                .ok_or_else(|| ForkError::InvalidParams("expected boolean".into()))?;
            engine.set_logging_enabled(enabled);
            Ok(Value::Null)
        }
        "anvil_dumpState" | "hardhat_dumpState" => {
            let bytes = engine.dump_state()?;
            Ok(json!(format!("0x{}", hex::encode(&bytes))))
        }
        "anvil_loadState" | "hardhat_loadState" => {
            let raw = parse_hex_bytes(param_str(params, 0, "state")?)?;
            Ok(json!(engine.load_state(&raw)?))
        }
        "anvil_reset" | "hardhat_reset" => {
            let forking = params.first().and_then(|v| v.get("forking"));
            let url = forking
                .and_then(|f| f.get("jsonRpcUrl"))
                .and_then(|u| u.as_str())
                .map(str::to_string);
            let block = forking
                .and_then(|f| f.get("blockNumber"))
                .map(parse_u64_or_hex)
                .transpose()?;
            engine.reset(url, block)?;
            Ok(Value::Null)
        }
        "anvil_dropTransaction" | "hardhat_dropTransaction" => {
            let h = parse_hex_h256(param_str(params, 0, "txHash")?)?;
            Ok(match engine.drop_transaction(h) {
                Some(removed) => json!(format!("{removed:#x}")),
                None => Value::Null,
            })
        }
        "anvil_removePoolTransactions" => {
            let sender = parse_hex_address(param_str(params, 0, "address")?)?;
            engine.remove_pool_transactions(sender);
            Ok(Value::Null)
        }
        "anvil_dropAllTransactions" => {
            engine.drop_all_transactions();
            Ok(Value::Null)
        }
        "anvil_nodeInfo" | "anvil_metadata" => Ok(engine.node_info()),

        // -----------------------------------------------------------------
        // Ethrex-Exclusive Superpowers
        // -----------------------------------------------------------------
        "anvil_dealERC20" | "ethrex_dealERC20" => {
            let token = parse_hex_address(param_str(params, 0, "token")?)?;
            let recipient = parse_hex_address(param_str(params, 1, "recipient")?)?;
            let amount = parse_u256_or_hex(
                params
                    .get(2)
                    .ok_or_else(|| ForkError::InvalidParams("missing amount".into()))?,
            )?;
            engine.deal_erc20(token, recipient, amount)
        }
        "ethrex_branchCreate" | "ethrex_createBranch" => {
            if params.len() > 2 {
                return Err(ForkError::InvalidParams(
                    "expected at most 2 params: [branchName, fromBranch?]".into(),
                ));
            }
            let name = param_str(params, 0, "branchName")?.to_string();
            let from_branch = opt_param_str(params, 1, "fromBranch")?;
            engine.branch_create(name, from_branch)
        }
        "ethrex_branchCheckout" | "ethrex_switchBranch" => {
            if params.len() > 1 {
                return Err(ForkError::InvalidParams(
                    "expected 1 param: [branchName]".into(),
                ));
            }
            let name = param_str(params, 0, "branchName")?;
            engine.branch_checkout(name)
        }
        "ethrex_branchList" | "ethrex_listBranches" => {
            if !params.is_empty() {
                return Err(ForkError::InvalidParams("expected no params".into()));
            }
            engine.branch_list()
        }
        "ethrex_branchDelete" => {
            if params.len() > 1 {
                return Err(ForkError::InvalidParams(
                    "expected 1 param: [branchName]".into(),
                ));
            }
            let name = param_str(params, 0, "branchName")?;
            engine.branch_delete(name)
        }
        "ethrex_branchDiff" => {
            if params.len() > 2 {
                return Err(ForkError::InvalidParams(
                    "expected at most 2 params: [branchA?, branchB?]".into(),
                ));
            }
            let a = opt_param_str(params, 0, "branchA")?;
            let b = opt_param_str(params, 1, "branchB")?;
            engine.branch_diff(a, b)
        }
        "ethrex_diffBranch" => {
            if params.len() != 2 {
                return Err(ForkError::InvalidParams(
                    "expected 2 params: [branchA, branchB]".into(),
                ));
            }
            let a = param_str(params, 0, "branchA")?;
            let b = param_str(params, 1, "branchB")?;
            engine.diff_branches(a, b)
        }
        "ethrex_profileCall" => {
            let tx = parse_generic_tx(
                params
                    .first()
                    .ok_or_else(|| ForkError::InvalidParams("missing call object".into()))?,
            )?;
            let tag = opt_block_tag(params.get(1));
            let report = engine.profile_call(tx, tag.as_deref())?;
            serde_json::to_value(report).map_err(|e| ForkError::Internal(e.to_string()))
        }
        "ethrex_simulateBranches" => {
            let arr = params
                .first()
                .and_then(|v| v.as_array())
                .ok_or_else(|| ForkError::InvalidParams("expected array of branch specs".into()))?;
            let tag = opt_block_tag(params.get(1));
            let mut bundles = Vec::with_capacity(arr.len());
            for (idx, item) in arr.iter().enumerate() {
                let label = item
                    .get("label")
                    .and_then(|l| l.as_str())
                    .map(str::to_string)
                    .unwrap_or_else(|| format!("branch-{idx}"));
                let txs_val = item
                    .get("transactions")
                    .and_then(|t| t.as_array())
                    .ok_or_else(|| {
                        ForkError::InvalidParams("branch missing 'transactions' array".into())
                    })?;
                let mut txs = Vec::with_capacity(txs_val.len());
                for tv in txs_val {
                    txs.push(parse_generic_tx(tv)?);
                }
                bundles.push((label, txs));
            }
            let res = engine.simulate_branches_parallel(bundles, tag.as_deref())?;
            serde_json::to_value(res).map_err(|e| ForkError::Internal(e.to_string()))
        }

        other => Err(ForkError::MethodNotFound(other.to_string())),
    }
}

// =========================================================================
// JSON-RPC Formatting & Parsing Helpers
// =========================================================================

fn param_str<'a>(params: &'a [Value], idx: usize, name: &str) -> Result<&'a str, ForkError> {
    params.get(idx).and_then(|v| v.as_str()).ok_or_else(|| {
        ForkError::InvalidParams(format!("missing string param '{name}' at index {idx}"))
    })
}

fn opt_param_str<'a>(
    params: &'a [Value],
    idx: usize,
    name: &str,
) -> Result<Option<&'a str>, ForkError> {
    match params.get(idx) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.as_str())),
        Some(_) => Err(ForkError::InvalidParams(format!(
            "param '{name}' at index {idx} must be a string"
        ))),
    }
}

fn opt_block_tag(val: Option<&Value>) -> Option<String> {
    match val? {
        Value::String(s) => Some(s.clone()),
        Value::Number(n) => n.as_u64().map(|x| format!("0x{x:x}")),
        Value::Object(map) => map
            .get("blockHash")
            .or_else(|| map.get("blockNumber"))
            .and_then(|v| v.as_str())
            .map(str::to_string),
        _ => None,
    }
}

fn parse_u64_or_hex(v: &Value) -> Result<u64, ForkError> {
    match v {
        Value::Number(n) => n
            .as_u64()
            .ok_or_else(|| ForkError::InvalidParams(format!("invalid u64 number: {v}"))),
        Value::String(s) => {
            if s.starts_with("0x") || s.starts_with("0X") {
                parse_hex_u64(s)
            } else {
                s.parse::<u64>().map_err(|e| {
                    ForkError::InvalidParams(format!("invalid decimal u64 '{s}': {e}"))
                })
            }
        }
        _ => Err(ForkError::InvalidParams(format!(
            "expected number or hex string, got {v}"
        ))),
    }
}

fn parse_i64_or_hex(v: &Value) -> Result<i64, ForkError> {
    match v {
        Value::Number(n) => n
            .as_i64()
            .ok_or_else(|| ForkError::InvalidParams(format!("invalid i64 number: {v}"))),
        Value::String(s) => {
            if s.starts_with("0x") || s.starts_with("0X") {
                Ok(parse_hex_u64(s)? as i64)
            } else {
                s.parse::<i64>()
                    .map_err(|e| ForkError::InvalidParams(format!("invalid i64 '{s}': {e}")))
            }
        }
        _ => Err(ForkError::InvalidParams(format!(
            "expected i64 or hex string, got {v}"
        ))),
    }
}

fn parse_u256_or_hex(v: &Value) -> Result<U256, ForkError> {
    match v {
        Value::Number(n) => n
            .as_u64()
            .map(U256::from)
            .ok_or_else(|| ForkError::InvalidParams(format!("invalid U256 number: {v}"))),
        Value::String(s) => {
            if s.starts_with("0x") || s.starts_with("0X") {
                parse_hex_u256(s)
            } else {
                U256::from_dec_str(s).map_err(|e| {
                    ForkError::InvalidParams(format!("invalid decimal U256 '{s}': {e}"))
                })
            }
        }
        _ => Err(ForkError::InvalidParams(format!(
            "expected U256 or hex string, got {v}"
        ))),
    }
}

fn parse_generic_tx(v: &Value) -> Result<GenericTransaction, ForkError> {
    let map = v
        .as_object()
        .ok_or_else(|| ForkError::InvalidParams("transaction object must be JSON object".into()))?;
    let mut tx = GenericTransaction::default();
    if let Some(from) = map.get("from").and_then(|x| x.as_str()) {
        tx.from = parse_hex_address(from)?;
    }
    if let Some(to_v) = map.get("to") {
        if to_v.is_null() {
            tx.to = TxKind::Create;
        } else if let Some(s) = to_v.as_str() {
            if s.is_empty() {
                tx.to = TxKind::Create;
            } else {
                tx.to = TxKind::Call(parse_hex_address(s)?);
            }
        }
    } else {
        tx.to = TxKind::Create;
    }
    if let Some(gas) = map.get("gas").filter(|x| !x.is_null()) {
        tx.gas = Some(parse_u64_or_hex(gas)?);
    }
    if let Some(gp) = map.get("gasPrice").filter(|x| !x.is_null()) {
        tx.gas_price = parse_u256_or_hex(gp)?;
    }
    if let Some(mf) = map.get("maxFeePerGas").filter(|x| !x.is_null()) {
        tx.max_fee_per_gas = Some(parse_u256_or_hex(mf)?);
    }
    if let Some(mpf) = map.get("maxPriorityFeePerGas").filter(|x| !x.is_null()) {
        tx.max_priority_fee_per_gas = Some(parse_u256_or_hex(mpf)?);
    }
    if let Some(val) = map.get("value").filter(|x| !x.is_null()) {
        tx.value = parse_u256_or_hex(val)?;
    }
    if let Some(nonce) = map.get("nonce").filter(|x| !x.is_null()) {
        tx.nonce = Some(parse_u64_or_hex(nonce)?);
    }
    if let Some(cid) = map.get("chainId").filter(|x| !x.is_null()) {
        tx.chain_id = Some(parse_u64_or_hex(cid)?);
    }
    if let Some(data) = map
        .get("input")
        .or_else(|| map.get("data"))
        .and_then(|x| x.as_str())
    {
        tx.input = parse_hex_bytes(data)?;
    }
    // Parse EIP-2930 / EIP-1559 accessList
    if let Some(al) = map.get("accessList").and_then(|x| x.as_array()) {
        let mut entries = Vec::with_capacity(al.len());
        for item in al {
            let addr_s = item
                .get("address")
                .and_then(|a| a.as_str())
                .ok_or_else(|| {
                    ForkError::InvalidParams("accessList item missing address".into())
                })?;
            let address = parse_hex_address(addr_s)?;
            let mut storage_keys = Vec::new();
            if let Some(keys) = item.get("storageKeys").and_then(|k| k.as_array()) {
                for k in keys {
                    let ks = k.as_str().ok_or_else(|| {
                        ForkError::InvalidParams("accessList storageKey must be string".into())
                    })?;
                    storage_keys.push(parse_hex_h256(ks)?);
                }
            }
            entries.push(AccessListEntry {
                address,
                storage_keys,
            });
        }
        tx.access_list = entries;
    }
    // Parse EIP-7702 authorizationList (Prague+)
    if let Some(auth_arr) = map.get("authorizationList").and_then(|x| x.as_array()) {
        let mut auths = Vec::with_capacity(auth_arr.len());
        for item in auth_arr {
            let obj = item.as_object().ok_or_else(|| {
                ForkError::InvalidParams("authorizationList entry must be object".into())
            })?;
            let chain_id = obj
                .get("chainId")
                .map(parse_u256_or_hex)
                .transpose()?
                .unwrap_or_default();
            let addr_s = obj.get("address").and_then(|a| a.as_str()).ok_or_else(|| {
                ForkError::InvalidParams("authorizationList entry missing address".into())
            })?;
            let address = parse_hex_address(addr_s)?;
            let nonce = obj
                .get("nonce")
                .map(parse_u64_or_hex)
                .transpose()?
                .unwrap_or(0);
            let y_parity = obj
                .get("yParity")
                .or_else(|| obj.get("v"))
                .map(parse_u256_or_hex)
                .transpose()?
                .unwrap_or_default();
            let r = obj
                .get("r")
                .map(parse_u256_or_hex)
                .transpose()?
                .unwrap_or_default();
            let s = obj
                .get("s")
                .map(parse_u256_or_hex)
                .transpose()?
                .unwrap_or_default();
            auths.push(AuthorizationTupleEntry {
                chain_id,
                address,
                nonce,
                y_parity,
                r,
                s,
            });
        }
        tx.authorization_list = Some(auths);
    }
    Ok(tx)
}

fn parse_state_overrides(v: &Value) -> Result<BTreeMap<Address, StateOverride>, ForkError> {
    if v.is_null() {
        return Ok(BTreeMap::new());
    }
    let map = v
        .as_object()
        .ok_or_else(|| ForkError::InvalidParams("stateOverrides must be object".into()))?;
    let mut out = BTreeMap::new();
    for (addr_s, entry) in map {
        let addr = parse_hex_address(addr_s)?;
        let em = entry
            .as_object()
            .ok_or_else(|| ForkError::InvalidParams("account override must be object".into()))?;
        let mut ov = StateOverride::default();
        if let Some(bal) = em.get("balance").filter(|x| !x.is_null()) {
            ov.balance = Some(parse_u256_or_hex(bal)?);
        }
        if let Some(n) = em.get("nonce").filter(|x| !x.is_null()) {
            ov.nonce = Some(parse_u64_or_hex(n)?);
        }
        if let Some(c) = em.get("code").and_then(|x| x.as_str()) {
            ov.code = Some(synthetic_code(parse_hex_bytes(c)?));
        }
        if let Some(state_diff) = em.get("stateDiff").and_then(|x| x.as_object()) {
            let mut m = BTreeMap::new();
            for (k, val) in state_diff {
                m.insert(parse_hex_h256(k)?, parse_u256_or_hex(val)?);
            }
            ov.storage_mode = StorageMode::Diff(m);
        } else if let Some(state_rep) = em.get("state").and_then(|x| x.as_object()) {
            let mut m = BTreeMap::new();
            for (k, val) in state_rep {
                m.insert(parse_hex_h256(k)?, parse_u256_or_hex(val)?);
            }
            ov.storage_mode = StorageMode::Replace(m);
        }
        out.insert(addr, ov);
    }
    Ok(out)
}

type ParsedLogFilter = (
    Option<u64>,
    Option<u64>,
    Vec<Address>,
    Vec<Option<Vec<H256>>>,
);

fn parse_log_filter(val: Option<&Value>, head: u64) -> Result<ParsedLogFilter, ForkError> {
    let Some(map) = val.and_then(|v| v.as_object()) else {
        return Ok((Some(head), Some(head), Vec::new(), Vec::new()));
    };
    let parse_tag = |k: &str| -> Result<Option<u64>, ForkError> {
        let Some(v) = map.get(k) else {
            return Ok(None);
        };
        match v.as_str() {
            Some("latest" | "pending" | "safe" | "finalized") => Ok(Some(head)),
            Some("earliest") => Ok(Some(0)),
            _ => Ok(Some(parse_u64_or_hex(v)?)),
        }
    };
    let from = parse_tag("fromBlock")?;
    let to = parse_tag("toBlock")?;
    let mut addrs = Vec::new();
    if let Some(a) = map.get("address") {
        if let Some(s) = a.as_str() {
            addrs.push(parse_hex_address(s)?);
        } else if let Some(arr) = a.as_array() {
            for item in arr {
                if let Some(s) = item.as_str() {
                    addrs.push(parse_hex_address(s)?);
                }
            }
        }
    }
    let mut topics = Vec::new();
    if let Some(arr) = map.get("topics").and_then(|t| t.as_array()) {
        for item in arr {
            if item.is_null() {
                topics.push(None);
            } else if let Some(s) = item.as_str() {
                topics.push(Some(vec![parse_hex_h256(s)?]));
            } else if let Some(sub) = item.as_array() {
                let mut group = Vec::new();
                for s in sub {
                    if let Some(str_v) = s.as_str() {
                        group.push(parse_hex_h256(str_v)?);
                    }
                }
                topics.push(Some(group));
            }
        }
    }
    Ok((from, to, addrs, topics))
}

fn parse_trace_opts(val: Option<&Value>) -> (String, bool, bool, bool) {
    let Some(map) = val.and_then(|v| v.as_object()) else {
        return ("structLogs".to_string(), false, true, false);
    };
    let tracer = map
        .get("tracer")
        .and_then(|v| v.as_str())
        .unwrap_or("structLogs")
        .to_string();
    let cfg = map.get("tracerConfig").and_then(|v| v.as_object());
    let only_top = cfg
        .and_then(|c| c.get("onlyTopCall"))
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let with_log = cfg
        .and_then(|c| c.get("withLog"))
        .and_then(|v| v.as_bool())
        .unwrap_or(true);
    let diff_mode = cfg
        .and_then(|c| c.get("diffMode"))
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    (tracer, only_top, with_log, diff_mode)
}

pub fn format_rpc_block(
    block: &Block,
    hash: H256,
    senders: &[Address],
    tx_hashes: &[H256],
    full_txs: bool,
) -> Value {
    let h = &block.header;
    let txs_val: Vec<Value> = if full_txs {
        block
            .body
            .transactions
            .iter()
            .enumerate()
            .map(|(i, tx)| {
                format_rpc_tx(
                    tx,
                    senders.get(i).copied().unwrap_or_default(),
                    tx_hashes
                        .get(i)
                        .copied()
                        .unwrap_or_else(|| tx.hash(&NativeCrypto)),
                    Some(h.number),
                    Some(hash),
                    Some(h.timestamp),
                    Some(i as u64),
                )
            })
            .collect()
    } else {
        tx_hashes
            .iter()
            .map(|th| json!(format!("{th:#x}")))
            .collect()
    };

    let mut obj = json!({
        "number": format!("0x{:x}", h.number),
        "hash": format!("{hash:#x}"),
        "parentHash": format!("{:#x}", h.parent_hash),
        "nonce": format!("0x{:016x}", h.nonce),
        "sha3Uncles": format!("{:#x}", h.ommers_hash),
        "logsBloom": format!("0x{}", hex::encode(h.logs_bloom.as_bytes())),
        "transactionsRoot": format!("{:#x}", h.transactions_root),
        "stateRoot": format!("{:#x}", h.state_root),
        "receiptsRoot": format!("{:#x}", h.receipts_root),
        "miner": format!("{:#x}", h.coinbase),
        "difficulty": format!("{:#x}", h.difficulty),
        "totalDifficulty": "0x0",
        "extraData": format!("0x{}", hex::encode(&h.extra_data)),
        "size": "0x400",
        "gasLimit": format!("0x{:x}", h.gas_limit),
        "gasUsed": format!("0x{:x}", h.gas_used),
        "timestamp": format!("0x{:x}", h.timestamp),
        "mixHash": format!("{:#x}", h.prev_randao),
        "transactions": txs_val,
        "uncles": [],
    });
    if let Some(m) = obj.as_object_mut() {
        if let Some(bf) = h.base_fee_per_gas {
            m.insert("baseFeePerGas".into(), json!(format!("0x{bf:x}")));
        }
        if let Some(wr) = h.withdrawals_root {
            m.insert("withdrawalsRoot".into(), json!(format!("{wr:#x}")));
            m.insert("withdrawals".into(), json!([]));
        }
        if let Some(bg) = h.blob_gas_used {
            m.insert("blobGasUsed".into(), json!(format!("0x{bg:x}")));
        }
        if let Some(ebg) = h.excess_blob_gas {
            m.insert("excessBlobGas".into(), json!(format!("0x{ebg:x}")));
        }
        if let Some(pbr) = h.parent_beacon_block_root {
            m.insert("parentBeaconBlockRoot".into(), json!(format!("{pbr:#x}")));
        }
        if let Some(rh) = h.requests_hash {
            m.insert("requestsHash".into(), json!(format!("{rh:#x}")));
        }
        if let Some(bal) = h.block_access_list_hash {
            m.insert("blockAccessListHash".into(), json!(format!("{bal:#x}")));
        }
    }
    obj
}

fn format_rpc_tx(
    tx: &Transaction,
    sender: Address,
    tx_hash: H256,
    block_number: Option<u64>,
    block_hash: Option<H256>,
    block_timestamp: Option<u64>,
    tx_index: Option<u64>,
) -> Value {
    let to_val = match tx.to() {
        TxKind::Call(a) => json!(format!("{a:#x}")),
        TxKind::Create => Value::Null,
    };
    json!({
        "hash": format!("{tx_hash:#x}"),
        "nonce": format!("0x{:x}", tx.nonce()),
        "blockHash": block_hash.map(|h| format!("{h:#x}")),
        "blockNumber": block_number.map(|n| format!("0x{n:x}")),
        "blockTimestamp": block_timestamp.map(|t| format!("0x{t:x}")),
        "transactionIndex": tx_index.map(|i| format!("0x{i:x}")),
        "from": format!("{sender:#x}"),
        "to": to_val,
        "value": format!("{:#x}", tx.value()),
        "gas": format!("0x{:x}", tx.gas_limit()),
        "gasPrice": format!("0x{:x}", tx.gas_price()),
        "maxFeePerGas": format!("0x{:x}", tx.max_fee_per_gas().unwrap_or_else(|| tx.gas_price())),
        "maxPriorityFeePerGas": format!("0x{:x}", tx.max_priority_fee().unwrap_or_default()),
        "input": format!("0x{}", hex::encode(tx.data())),
        "type": format!("0x{:x}", tx.tx_type() as u8),
        "chainId": tx.chain_id().map(|c| format!("0x{c:x}")),
    })
}

#[allow(clippy::too_many_arguments)]
fn format_rpc_receipt(
    tx: &Transaction,
    sender: Address,
    tx_hash: H256,
    receipt: &Receipt,
    gas_used: u64,
    block_number: u64,
    block_hash: H256,
    tx_index: u64,
    base_fee: u64,
    log_offset: u64,
) -> Value {
    let contract_address = match tx.to() {
        TxKind::Create => Some(format!("{:#x}", compute_create_address(sender, tx.nonce()))),
        TxKind::Call(_) => None,
    };
    let to_val = match tx.to() {
        TxKind::Call(a) => json!(format!("{a:#x}")),
        TxKind::Create => Value::Null,
    };
    let logs: Vec<Value> = receipt
        .logs
        .iter()
        .enumerate()
        .map(|(i, log)| {
            format_rpc_log(
                log,
                block_number,
                block_hash,
                tx_hash,
                tx_index,
                log_offset + i as u64,
            )
        })
        .collect();
    let bloom = ethrex_common::types::bloom_from_logs(&receipt.logs, &NativeCrypto);
    let effective_gas_price = tx
        .effective_gas_price(Some(base_fee))
        .unwrap_or_else(|| U256::from(base_fee));

    json!({
        "transactionHash": format!("{tx_hash:#x}"),
        "transactionIndex": format!("0x{tx_index:x}"),
        "blockHash": format!("{block_hash:#x}"),
        "blockNumber": format!("0x{block_number:x}"),
        "from": format!("{sender:#x}"),
        "to": to_val,
        "cumulativeGasUsed": format!("0x{:x}", receipt.cumulative_gas_used),
        "effectiveGasPrice": format!("0x{effective_gas_price:x}"),
        "gasUsed": format!("0x{gas_used:x}"),
        "contractAddress": contract_address,
        "logs": logs,
        "logsBloom": format!("0x{}", hex::encode(bloom.as_bytes())),
        "type": format!("0x{:x}", receipt.tx_type as u8),
        "status": if receipt.succeeded { "0x1" } else { "0x0" },
    })
}

fn compute_create_address(sender: Address, nonce: u64) -> Address {
    use ethrex_rlp::encode::RLPEncode;
    let mut inner = Vec::new();
    sender.encode(&mut inner);
    nonce.encode(&mut inner);
    let mut rlp = Vec::new();
    ethrex_rlp::encode::encode_length(inner.len(), &mut rlp);
    rlp.extend_from_slice(&inner);
    let h = keccak_hash(&rlp);
    Address::from_slice(&h[12..])
}
