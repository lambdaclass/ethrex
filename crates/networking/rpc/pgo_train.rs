//! Loopback Auth-RPC driver for offline PGO training.
//!
//! Spawns the production [`authrpc_router`] on an ephemeral loopback port (`127.0.0.1:0`)
//! with real JWT authentication, body-budget middleware, and `block_executor`, then submits
//! blocks via `engine_newPayloadV4`, advances the canonical head via `engine_forkchoiceUpdatedV3`,
//! and exercises `engine_getPayloadBodiesByHashV1` and `eth_call`.
//!
//! Never invoked on production node paths; exists solely so `PGO=1` training profiles the
//! Engine API hot path (JWT auth, raw-JSON `BorrowedExecutionPayload`, parallel hex/RLP tx
//! decode, `InFlightPayloads`, `PrewarmedTrieHandoff`, `ForkChoiceUpdatedV3::call_direct`,
//! and `eth_call` `CANCEL_CALLBACK` dispatch).

use std::collections::HashSet;
use std::net::{IpAddr, Ipv4Addr};
use std::sync::{Arc, RwLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use bytes::Bytes;
use ethrex_blockchain::Blockchain;
use ethrex_common::types::{Block, DEFAULT_BUILDER_GAS_CEIL, requests::EncodedRequests};
use ethrex_common::{Address, H256, H512};
use ethrex_p2p::network::P2PContext;
use ethrex_p2p::peer_handler::PeerHandler;
use ethrex_p2p::peer_table::{PeerTableServer, TARGET_PEERS};
use ethrex_p2p::rlpx::initiator::RLPxInitiator;
use ethrex_p2p::sync::{BackfillConfig, HistoryChain, SyncMode};
use ethrex_p2p::sync_manager::SyncManager;
use ethrex_p2p::types::{LocalNode, NetworkConfig, Node, NodeRecord, SharedLocalNode};
use ethrex_storage::{EngineType, Store};
use jsonwebtoken::{Algorithm, EncodingKey, Header, encode};
use rand::RngCore;
use secp256k1::SecretKey;
use tokio::sync::Mutex as TokioMutex;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;

use crate::eth::gas_tip_estimator::GasTipEstimator;
use crate::rpc::{
    AUTHRPC_BODY_READ_TIMEOUT, AUTHRPC_BUDGET_WAIT_TIMEOUT, ClientVersion,
    DEFAULT_AUTHRPC_MAX_INFLIGHT_BODY_SIZE, DEFAULT_RPC_GAS_CAP, NodeData, RpcApiContext,
    authrpc_router, start_block_executor,
};
use crate::types::payload::ExecutionPayload;
use crate::utils::RpcNamespace;

/// Deterministic `(from, to, calldata)` target for an `eth_call` probe during PGO training.
#[derive(Debug, Clone)]
pub struct PgoEthCallTarget {
    pub from: Address,
    pub to: Address,
    pub data: Vec<u8>,
}

/// Runs `blocks` end-to-end through the production Auth-RPC router over `127.0.0.1:0`.
///
/// Every block is validated with `engine_newPayloadV4` (asserting `VALID`) and made
/// canonical with `engine_forkchoiceUpdatedV3` (asserting `VALID`). Before alternating
/// blocks (when `rayon` is enabled), synchronously runs `prewarm_block_for_pgo_training`
/// so execution exercises both cold-warmer and `PrewarmedTrieHandoff`/`PrewarmedTxMap`
/// consumption paths.
pub async fn run_engine_api_pgo_training(
    storage: Store,
    blockchain: Arc<Blockchain>,
    blocks: &[Block],
    eth_calls: &[PgoEthCallTarget],
) -> Result<(), String> {
    if blocks.is_empty() {
        return Ok(());
    }

    let mut raw_secret = [0u8; 32];
    rand::rngs::OsRng.fill_bytes(&mut raw_secret);
    let jwt_secret = Bytes::copy_from_slice(&raw_secret);
    let local_node = deterministic_shared_local_node()?;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .map_err(|e| format!("failed to bind loopback Auth-RPC listener: {e}"))?;
    let addr = listener
        .local_addr()
        .map_err(|e| format!("failed to read loopback listener addr: {e}"))?;
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(30))
        .build()
        .map_err(|e| format!("failed to build loopback HTTP client: {e}"))?;
    let url = format!("http://{addr}/");

    let stop = CancellationToken::new();
    let syncer =
        build_offline_sync_manager(storage.clone(), blockchain.clone(), stop.clone()).await?;
    let (block_worker_channel, executor) = start_block_executor(blockchain.clone());
    let mut allowed_namespaces = HashSet::new();
    allowed_namespaces.insert(RpcNamespace::Eth);
    allowed_namespaces.insert(RpcNamespace::Net);
    allowed_namespaces.insert(RpcNamespace::Web3);

    let context = RpcApiContext {
        storage: storage.clone(),
        blockchain: blockchain.clone(),
        active_filters: Default::default(),
        syncer: Some(Arc::new(syncer)),
        peer_handler: None,
        node_data: NodeData {
            jwt_secret: jwt_secret.clone(),
            shared_local_node: local_node,
            client_version: ClientVersion::new(
                "ethrex".to_string(),
                "0.0.0".to_string(),
                "pgo-train".to_string(),
                "00000000".to_string(),
                "linux".to_string(),
                "nightly".to_string(),
            ),
            extra_data: Bytes::new(),
        },
        gas_tip_estimator: Arc::new(TokioMutex::new(GasTipEstimator::new())),
        log_filter_handler: None,
        gas_ceil: DEFAULT_BUILDER_GAS_CEIL,
        rpc_gas_cap: DEFAULT_RPC_GAS_CAP,
        block_worker_channel,
        ws: None,
        allowed_namespaces: Arc::new(allowed_namespaces),
        log_query_limits: Default::default(),
        result_cache: Default::default(),
    };

    let (consensus_liveness, _liveness_rx) = tokio::sync::watch::channel(());
    let router = authrpc_router(
        context.clone(),
        consensus_liveness,
        DEFAULT_AUTHRPC_MAX_INFLIGHT_BODY_SIZE,
        AUTHRPC_BUDGET_WAIT_TIMEOUT,
        AUTHRPC_BODY_READ_TIMEOUT,
    );
    let stopped = stop.clone();
    // A Tokio task, not a `spawned_rt` one: teardown below needs its `abort_handle`, which the
    // simulator's join handles lack. PGO training is offline tooling the simulator never runs.
    #[allow(clippy::disallowed_methods)]
    let server_task = tokio::spawn(async move {
        crate::server::serve(
            listener,
            router,
            crate::server::HttpServerConfig::default(),
            stopped.cancelled_owned(),
        )
        .await
        .map_err(|e| format!("Auth-RPC server error: {e}"))
    });

    let run_result: Result<(), String> = async {
        let mut finalized_hash = blocks[0].header.parent_hash;
        let mut imported_hashes = Vec::with_capacity(blocks.len());
        let mut req_id = 1u64;

        for (idx, block) in blocks.iter().enumerate() {
            // Deterministically prewarm every second block so we profile both
            // PrewarmedTrieHandoff/PrewarmedTxMap hits AND fresh parallel warmer runs.
            if idx % 2 == 1
                && let Ok(Some(parent_header)) =
                    storage.get_block_header_by_hash(block.header.parent_hash)
            {
                let bc = blockchain.clone();
                let next_hdr = block.header.clone();
                let txs = block.body.transactions.clone();
                let _ = spawned_rt::tasks::spawn_blocking(move || {
                    ethrex_blockchain::prewarm::prewarm_block_for_pgo_training(
                        &bc,
                        &parent_header,
                        &next_hdr,
                        &txs,
                    );
                })
                .await;
            }

            let blob_hashes: Vec<H256> = block
                .body
                .transactions
                .iter()
                .flat_map(|tx| tx.blob_versioned_hashes())
                .collect();
            let parent_beacon_root = block
                .header
                .parent_beacon_block_root
                .unwrap_or_else(H256::zero);
            let payload = ExecutionPayload::from_block(block.clone(), None);
            let np_body = serde_json::json!({
                "jsonrpc": "2.0",
                "id": req_id,
                "method": "engine_newPayloadV4",
                "params": [
                    payload,
                    blob_hashes,
                    parent_beacon_root,
                    Vec::<EncodedRequests>::new(),
                ],
            })
            .to_string();
            req_id += 1;

            let np_resp = post_json(&client, &url, &jwt_secret, np_body).await?;
            let np_status = np_resp
                .get("result")
                .and_then(|r| r.get("status"))
                .and_then(|s| s.as_str());
            if np_status != Some("VALID") {
                return Err(format!(
                    "engine_newPayloadV4 failed for block {}: response={np_resp}",
                    block.header.number
                ));
            }

            let block_hash = block.hash();
            let fcu_body = serde_json::json!({
                "jsonrpc": "2.0",
                "id": req_id,
                "method": "engine_forkchoiceUpdatedV3",
                "params": [
                    {
                        "headBlockHash": block_hash,
                        "safeBlockHash": block_hash,
                        "finalizedBlockHash": finalized_hash,
                    },
                    null,
                ],
            })
            .to_string();
            req_id += 1;

            let fcu_resp = post_json(&client, &url, &jwt_secret, fcu_body).await?;
            let fcu_status = fcu_resp
                .get("result")
                .and_then(|r| r.get("payloadStatus"))
                .and_then(|p| p.get("status"))
                .and_then(|s| s.as_str());
            if fcu_status != Some("VALID") {
                return Err(format!(
                    "engine_forkchoiceUpdatedV3 failed for block {}: response={fcu_resp}",
                    block.header.number
                ));
            }

            storage
                .wait_for_persistence_idle()
                .await
                .map_err(|e| format!("wait_for_persistence_idle failed: {e}"))?;

            if idx == 0 {
                finalized_hash = block_hash;
            }
            imported_hashes.push(block_hash);
        }

        // Exercise engine_getPayloadBodiesByHashV1 over Auth-RPC and verify every returned body.
        let bodies_body = serde_json::json!({
            "jsonrpc": "2.0",
            "id": req_id,
            "method": "engine_getPayloadBodiesByHashV1",
            "params": [imported_hashes],
        })
        .to_string();
        req_id += 1;
        let bodies_resp = post_json(&client, &url, &jwt_secret, bodies_body).await?;
        if bodies_resp.get("error").is_some() {
            return Err(format!(
                "engine_getPayloadBodiesByHashV1 failed during PGO training: {bodies_resp}"
            ));
        }
        let bodies = bodies_resp
            .get("result")
            .and_then(|r| r.as_array())
            .ok_or_else(|| {
                format!("engine_getPayloadBodiesByHashV1 missing result array: {bodies_resp}")
            })?;
        if bodies.len() != blocks.len() {
            return Err(format!(
                "engine_getPayloadBodiesByHashV1 returned {} bodies (expected {})",
                bodies.len(),
                blocks.len()
            ));
        }
        for (block, body_val) in blocks.iter().zip(bodies.iter()) {
            let expected = ExecutionPayload::from_block(block.clone(), None);
            let txs = body_val
                .get("transactions")
                .and_then(|v| v.as_array())
                .ok_or_else(|| {
                    format!(
                        "engine_getPayloadBodiesByHashV1 missing transactions array for block {}",
                        block.header.number
                    )
                })?;
            let expected_txs: Vec<String> = expected
                .transactions
                .iter()
                .map(|b| format!("0x{}", hex::encode(&b.0)))
                .collect();
            if txs.len() != expected_txs.len() {
                return Err(format!(
                    "engine_getPayloadBodiesByHashV1 transactions length mismatch for block {}: got {}, expected {}",
                    block.header.number,
                    txs.len(),
                    expected_txs.len()
                ));
            }
            for (got_val, exp) in txs.iter().zip(expected_txs.iter()) {
                let got = got_val.as_str().ok_or_else(|| {
                    format!(
                        "engine_getPayloadBodiesByHashV1 non-string tx entry for block {}",
                        block.header.number
                    )
                })?;
                if !got.eq_ignore_ascii_case(exp) {
                    return Err(format!(
                        "engine_getPayloadBodiesByHashV1 transactions mismatch for block {}",
                        block.header.number
                    ));
                }
            }
            let expected_withdrawals = serde_json::to_value(&expected.withdrawals)
                .map_err(|e| format!("failed to serialize expected withdrawals: {e}"))?;
            if body_val.get("withdrawals") != Some(&expected_withdrawals) {
                return Err(format!(
                    "engine_getPayloadBodiesByHashV1 withdrawals mismatch for block {}",
                    block.header.number
                ));
            }
        }

        // Exercise eth_call over Auth-RPC (also drives LEVM CANCEL_CALLBACK = 2).
        for target in eth_calls {
            let call_body = serde_json::json!({
                "jsonrpc": "2.0",
                "id": req_id,
                "method": "eth_call",
                "params": [
                    {
                        "from": format!("{:#x}", target.from),
                        "to": format!("{:#x}", target.to),
                        "data": format!("0x{}", hex::encode(&target.data)),
                    },
                    "latest",
                ],
            })
            .to_string();
            req_id += 1;
            let resp = post_json(&client, &url, &jwt_secret, call_body).await?;
            if resp.get("error").is_some() {
                return Err(format!("eth_call failed during PGO training: {resp}"));
            }
        }
        Ok(())
    }
    .await;

    // Always tear down the loopback server and executor on both success and failure,
    // aborting the server task and joining the executor on a non-Tokio OS thread so a
    // stalled teardown never blocks Tokio runtime shutdown or hangs CI builds.
    stop.cancel();
    drop(context);
    let server_abort = server_task.abort_handle();
    let server_err = match spawned_rt::tasks::timeout(Duration::from_secs(10), server_task).await {
        Ok(Ok(Ok(()))) => None,
        Ok(Ok(Err(serve_err))) => Some(serve_err),
        Ok(Err(join_err)) => Some(format!("server task failed: {join_err}")),
        Err(_) => {
            server_abort.abort();
            Some("server task timed out".to_string())
        }
    };
    let (join_tx, join_rx) = tokio::sync::oneshot::channel();
    std::thread::spawn(move || {
        let res = executor
            .join()
            .map_err(|_| "block executor thread panicked".to_string());
        let _ = join_tx.send(res);
    });
    let executor_err = match spawned_rt::tasks::timeout(Duration::from_secs(10), join_rx).await {
        Ok(Ok(Ok(()))) => None,
        Ok(Ok(Err(msg))) => Some(msg),
        Ok(Err(_)) => Some("executor join channel closed unexpectedly".to_string()),
        Err(_) => Some("executor join timed out".to_string()),
    };

    match (run_result, server_err, executor_err) {
        (Ok(()), None, None) => Ok(()),
        (Err(err), None, None) => Err(err),
        (Ok(()), s_err, e_err) => Err(format!(
            "loopback Auth-RPC teardown failed (server={s_err:?}, executor={e_err:?})"
        )),
        (Err(err), s_err, e_err) => Err(format!(
            "{err}; teardown also failed (server={s_err:?}, executor={e_err:?})"
        )),
    }
}

async fn post_json(
    client: &reqwest::Client,
    url: &str,
    jwt_secret: &[u8],
    body: String,
) -> Result<serde_json::Value, String> {
    let iat = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|e| format!("system clock before UNIX_EPOCH: {e}"))?
        .as_secs();
    let token = encode(
        &Header::new(Algorithm::HS256),
        &serde_json::json!({ "iat": iat }),
        &EncodingKey::from_secret(jwt_secret),
    )
    .map_err(|e| format!("failed to encode JWT: {e}"))?;

    let resp = client
        .post(url)
        .header("content-type", "application/json")
        .bearer_auth(&token)
        .body(body)
        .send()
        .await
        .map_err(|e| format!("loopback Auth-RPC HTTP send failed: {e}"))?;
    let status = resp.status();
    let text = resp
        .text()
        .await
        .map_err(|e| format!("loopback Auth-RPC HTTP read failed: {e}"))?;
    if !status.is_success() {
        return Err(format!("loopback Auth-RPC HTTP {status}: {text}"));
    }
    serde_json::from_str(&text)
        .map_err(|e| format!("loopback Auth-RPC JSON parse failed: {e}: {text}"))
}

fn deterministic_shared_local_node() -> Result<SharedLocalNode, String> {
    let signer = SecretKey::from_byte_array(&[0x42; 32])
        .map_err(|e| format!("invalid deterministic node key: {e}"))?;
    let secp = secp256k1::Secp256k1::new();
    let pubkey = signer.public_key(&secp).serialize_uncompressed();
    let pubkey_h512 = H512::from_slice(&pubkey[1..65]);
    let node = Node::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 30303, 30303, pubkey_h512);
    let record = NodeRecord::from_node(&node, 1, &signer)
        .map_err(|e| format!("failed to build deterministic ENR: {e}"))?;
    Ok(Arc::new(RwLock::new(LocalNode { node, record })))
}

async fn build_offline_sync_manager(
    storage: Store,
    blockchain: Arc<Blockchain>,
    cancel_token: CancellationToken,
) -> Result<SyncManager, String> {
    let signer = SecretKey::from_byte_array(&[0x43; 32])
        .map_err(|e| format!("invalid deterministic p2p key: {e}"))?;
    let secp = secp256k1::Secp256k1::new();
    let pubkey = signer.public_key(&secp).serialize_uncompressed();
    let pubkey_h512 = H512::from_slice(&pubkey[1..65]);
    let local_node = Node::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 30303, 30303, pubkey_h512);
    let network_config = NetworkConfig::from_node(&local_node);
    let mem_store = Store::new("", EngineType::InMemory)
        .map_err(|e| format!("failed to init in-memory p2p store: {e}"))?;
    let peer_table = PeerTableServer::spawn(H256::zero(), TARGET_PEERS, mem_store.clone());
    let p2p_ctx = P2PContext::new(
        local_node,
        network_config,
        TaskTracker::default(),
        signer,
        peer_table.clone(),
        mem_store.clone(),
        Arc::new(Blockchain::default_with_store(mem_store)),
        "ethrex-pgo-train".to_string(),
        None,
        1000,
        100.0,
    )
    .map_err(|e| format!("failed to build offline P2PContext: {e}"))?;
    let peer_handler = PeerHandler::new(peer_table, RLPxInitiator::spawn(p2p_ctx));
    Ok(SyncManager::new(
        peer_handler,
        &SyncMode::Full,
        cancel_token,
        blockchain,
        storage,
        ".".into(),
        BackfillConfig {
            mode: HistoryChain::Off,
            tx_index_horizon: 0,
        },
        TaskTracker::new(),
    )
    .await)
}
