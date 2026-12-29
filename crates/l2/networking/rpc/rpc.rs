use crate::l2::batch::{
    BatchNumberRequest, GetBatchByBatchBlockNumberRequest, GetBatchByBatchNumberRequest,
};
use crate::l2::execution_witness::handle_execution_witness;
use crate::l2::fees::{
    GetBaseFeeVaultAddress, GetL1BlobBaseFeeRequest, GetL1FeeVaultAddress, GetOperatorFee,
    GetOperatorFeeVaultAddress, operator_fee_lookup,
};
use crate::l2::messages::GetL1MessageProof;
use crate::l2::native_withdrawal_proof::GetNativeWithdrawalProof;
use crate::utils::{RpcErr, RpcNamespace, resolve_namespace};
use axum::extract::State;
use axum::extract::ws::WebSocketUpgrade;
use axum::{Json, Router, http::StatusCode, routing::post};
use bytes::Bytes;
use ethrex_blockchain::Blockchain;
use ethrex_common::types::Transaction;
use ethrex_crypto::NativeCrypto;
use ethrex_p2p::peer_handler::PeerHandler;
use ethrex_p2p::sync_manager::SyncManager;
use ethrex_p2p::types::SharedLocalNode;
use ethrex_rpc::RpcHandler as L1RpcHandler;
use ethrex_rpc::RpcNamespace as L1RpcNamespace;
use ethrex_rpc::debug::execution_witness::ExecutionWitnessRequest;
use ethrex_rpc::{
    ClientVersion, FeeHistoryRequest, GasTipEstimator, NodeData, RpcRequestWrapper, RpcRole,
    RpcStartupError, WebSocketConfig, bind_listener,
    types::transaction::SendRawTransactionRequest,
    utils::{RpcRequest, RpcRequestId},
};
use ethrex_storage::Store;
use serde_json::{Value, value::RawValue};
use std::{
    collections::{HashMap, HashSet},
    future::IntoFuture,
    net::SocketAddr,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{net::TcpListener, sync::Mutex as TokioMutex};
use tokio_util::sync::CancellationToken;
use tower_http::cors::CorsLayer;
use tracing::{debug, info};
use tracing_subscriber::{EnvFilter, Registry, reload};

use crate::l2::transaction::SponsoredTx;
use ethrex_common::Address;
use ethrex_storage_rollup::StoreRollup;
use secp256k1::SecretKey;

#[derive(Debug, Clone)]
pub struct RpcApiContext {
    pub l1_ctx: ethrex_rpc::RpcApiContext,
    pub valid_delegation_addresses: Vec<Address>,
    pub sponsor_pk: SecretKey,
    pub rollup_store: StoreRollup,
    pub sponsored_gas_limit: u64,
    /// Whether L2-specific `ethrex_*` methods are reachable over HTTP/WS.
    pub ethrex_namespace_allowed: bool,
}

pub trait RpcHandler: Sized {
    fn parse(params: &Option<Vec<Box<RawValue>>>) -> Result<Self, RpcErr>;

    async fn call(req: &RpcRequest, context: RpcApiContext) -> Result<Value, RpcErr> {
        let request = Self::parse(&req.params)?;
        request.handle(context).await
    }

    async fn handle(&self, context: RpcApiContext) -> Result<Value, RpcErr>;
}

pub const FILTER_DURATION: Duration = {
    if cfg!(test) {
        Duration::from_secs(1)
    } else {
        Duration::from_secs(5 * 60)
    }
};

/// Binds the L2 RPC listeners (public HTTP and optionally WebSocket; the L2 node exposes no
/// Auth-RPC endpoint) and returns them ready to serve. A bind failure returns a typed
/// [`RpcStartupError`] so the caller can fail fast before spawning any server task.
#[expect(clippy::too_many_arguments)]
pub async fn bind_api(
    cancel_token: CancellationToken,
    http_addr: SocketAddr,
    ws: Option<WebSocketConfig>,
    authrpc_addr: SocketAddr,
    storage: Store,
    blockchain: Arc<Blockchain>,
    jwt_secret: Bytes,
    shared_local_node: SharedLocalNode,
    syncer: Option<Arc<SyncManager>>,
    peer_handler: Option<PeerHandler>,
    client_version: ClientVersion,
    valid_delegation_addresses: Vec<Address>,
    sponsor_pk: SecretKey,
    rollup_store: StoreRollup,
    log_filter_handler: Option<reload::Handle<EnvFilter, Registry>>,
    l2_gas_limit: u64,
    rpc_gas_cap: u64,
    sponsored_gas_limit: u64,
    allowed_namespaces: HashSet<L1RpcNamespace>,
    ethrex_namespace_allowed: bool,
    log_query_limits: ethrex_rpc::LogQueryLimits,
) -> Result<BoundRpc, RpcStartupError> {
    // TODO: Refactor how filters are handled,
    // filters are used by the filters endpoints (eth_newFilter, eth_getFilterChanges, ...etc)
    if sponsored_gas_limit == 0 {
        tracing::warn!(
            "sponsored_gas_limit is set to 0; all sponsored transactions will be rejected"
        );
    }

    let active_filters = Arc::new(Mutex::new(HashMap::new()));
    // Detached for the lifetime of the process, as on L1.
    let (block_worker_channel, _executor) = ethrex_rpc::start_block_executor(blockchain.clone());
    let service_context = RpcApiContext {
        l1_ctx: ethrex_rpc::RpcApiContext {
            storage,
            blockchain,
            active_filters: active_filters.clone(),
            syncer,
            peer_handler,
            node_data: NodeData {
                jwt_secret,
                shared_local_node,
                client_version,
                extra_data: Bytes::new(),
            },
            gas_tip_estimator: Arc::new(TokioMutex::new(GasTipEstimator::new())),
            log_filter_handler,
            gas_ceil: l2_gas_limit,
            rpc_gas_cap,
            block_worker_channel,
            ws: ws.clone(),
            allowed_namespaces: Arc::new(allowed_namespaces),
            log_query_limits,
            result_cache: Default::default(),
            quotes: Default::default(),
            mip16: None,
        },
        valid_delegation_addresses,
        sponsor_pk,
        rollup_store,
        sponsored_gas_limit,
        ethrex_namespace_allowed,
    };

    // Periodically clean up the active filters for the filters endpoints.
    let filter_cancel = cancel_token.clone();
    tokio::task::spawn(async move {
        let mut interval = tokio::time::interval(FILTER_DURATION);
        let filters = active_filters.clone();
        loop {
            tokio::select! {
                _ = interval.tick() => {
                    tracing::debug!("Running filter clean task");
                    ethrex_rpc::clean_outdated_filters(filters.clone(), FILTER_DURATION);
                    tracing::debug!("Filter clean task complete");
                }
                _ = filter_cancel.cancelled() => break,
            }
        }
    });

    // Feed `eth_subscribe("newPendingTransactions")` from the mempool, as on L1.
    if let Some(ws) = &ws {
        ethrex_rpc::spawn_pending_transactions_feed(
            service_context
                .l1_ctx
                .blockchain
                .mempool
                .subscribe_new_transactions(),
            ws.subscription_manager.clone(),
            cancel_token.clone(),
        );
        ethrex_rpc::spawn_syncing_feed(
            &service_context.l1_ctx,
            ws.subscription_manager.clone(),
            cancel_token.clone(),
        );
    }

    // All request headers allowed.
    // All methods allowed.
    // All origins allowed.
    // All headers exposed.
    let cors = CorsLayer::permissive();

    // Serve WebSocket on the HTTP listener when both resolve to the same address (matching
    // the L1 behavior and geth/reth/nethermind); otherwise use a separate listener.
    // Conflicting configurations are validated by the node CLI before this is called; a
    // genuine collision still fails the corresponding bind below with a typed error.
    let merged = ws.as_ref().is_some_and(|w| w.addr == http_addr);

    let root = if merged {
        post(handle_http_request).get(ws_upgrade_handler)
    } else {
        post(handle_http_request)
    };
    let http_router = Router::new()
        .route("/", root)
        .layer(cors.clone())
        .with_state(service_context.clone());

    let http_listener = bind_listener(RpcRole::Http, http_addr).await?;
    if merged {
        info!("HTTP-RPC + WebSocket server listening on {http_addr}");
    } else {
        info!("HTTP-RPC server listening on {http_addr}");
    }
    info!("Not starting Auth-RPC server. The address passed as argument is {authrpc_addr}");

    let ws_bound = match &ws {
        Some(ws_config) if !merged => {
            let ws_router = Router::new()
                .route("/", axum::routing::any(ws_upgrade_handler))
                .layer(cors)
                .with_state(service_context);
            let ws_listener = bind_listener(RpcRole::Ws, ws_config.addr).await?;
            info!("WebSocket server listening on {}", ws_config.addr);
            Some((ws_listener, ws_router))
        }
        _ => None,
    };

    Ok(BoundRpc {
        http: (http_listener, http_router),
        ws: ws_bound,
        cancel_token,
    })
}

/// L2 RPC listeners bound and ready to serve (HTTP + optional WebSocket; the L2 node has no
/// Auth-RPC endpoint). Split from serving so a bind failure fails fast in the foreground.
pub struct BoundRpc {
    http: (TcpListener, Router),
    ws: Option<(TcpListener, Router)>,
    cancel_token: CancellationToken,
}

impl BoundRpc {
    /// Serves the bound L2 listeners until graceful shutdown, returning the first serve
    /// error so the caller can treat a runtime serve failure as fatal.
    pub async fn serve(self) -> Result<(), RpcErr> {
        let cancel_token = self.cancel_token;
        let (http_listener, http_router) = self.http;
        let http_server = axum::serve(http_listener, http_router)
            .with_graceful_shutdown(ethrex_rpc::shutdown_signal(cancel_token.clone()))
            .into_future();

        if let Some((ws_listener, ws_router)) = self.ws {
            let ws_server = axum::serve(ws_listener, ws_router)
                .with_graceful_shutdown(ethrex_rpc::shutdown_signal(cancel_token.clone()))
                .into_future();
            tokio::try_join!(http_server, ws_server)
                .map_err(|e| RpcErr::Internal(e.to_string()))?;
        } else {
            tokio::try_join!(http_server).map_err(|e| RpcErr::Internal(e.to_string()))?;
        }
        Ok(())
    }
}

/// Binds and serves the L2 RPC API. Compatibility wrapper over [`bind_api`] +
/// [`BoundRpc::serve`]; the node uses `bind_api` directly so a bind failure fails fast.
/// Log queries get [`ethrex_rpc::LogQueryLimits::default`].
#[expect(clippy::too_many_arguments)]
pub async fn start_api(
    http_addr: SocketAddr,
    ws: Option<WebSocketConfig>,
    authrpc_addr: SocketAddr,
    storage: Store,
    blockchain: Arc<Blockchain>,
    jwt_secret: Bytes,
    shared_local_node: SharedLocalNode,
    syncer: Option<Arc<SyncManager>>,
    peer_handler: Option<PeerHandler>,
    client_version: ClientVersion,
    valid_delegation_addresses: Vec<Address>,
    sponsor_pk: SecretKey,
    rollup_store: StoreRollup,
    log_filter_handler: Option<reload::Handle<EnvFilter, Registry>>,
    l2_gas_limit: u64,
    rpc_gas_cap: u64,
    sponsored_gas_limit: u64,
    allowed_namespaces: HashSet<L1RpcNamespace>,
    ethrex_namespace_allowed: bool,
) -> Result<(), RpcErr> {
    bind_api(
        CancellationToken::new(),
        http_addr,
        ws,
        authrpc_addr,
        storage,
        blockchain,
        jwt_secret,
        shared_local_node,
        syncer,
        peer_handler,
        client_version,
        valid_delegation_addresses,
        sponsor_pk,
        rollup_store,
        log_filter_handler,
        l2_gas_limit,
        rpc_gas_cap,
        sponsored_gas_limit,
        allowed_namespaces,
        ethrex_namespace_allowed,
        ethrex_rpc::LogQueryLimits::default(),
    )
    .await
    .map_err(|e| RpcErr::Internal(e.to_string()))?
    .serve()
    .await
}

/// WebSocket upgrade handler shared by the merged HTTP listener and the standalone WS
/// listener. A `GET` without a valid upgrade is rejected with a 4xx status (`400` for
/// missing/invalid upgrade headers).
async fn ws_upgrade_handler(
    ws: WebSocketUpgrade,
    State(ctx): State<RpcApiContext>,
) -> axum::response::Response {
    ethrex_rpc::limit_websocket_messages(ws).on_upgrade(|socket| async move {
        let l1_ctx = ctx.l1_ctx.clone();
        ethrex_rpc::serve_websocket(socket, l1_ctx, move |req| {
            let c = ctx.clone();
            async move { map_http_requests(&req, c).await }
        })
        .await;
    })
}

async fn handle_http_request(
    State(service_context): State<RpcApiContext>,
    body: String,
) -> Result<Json<Value>, StatusCode> {
    let wrapper = serde_json::from_str::<RpcRequestWrapper>(&body);
    // An oversize batch is parsed only up to its first `MAX_BATCH_SIZE + 1` requests, so
    // it must be rejected here rather than served partially.
    if let Ok(wrapper) = &wrapper
        && let Some(err) = ethrex_rpc::validate_batch(wrapper)
    {
        return Ok(Json(err));
    }
    let res = match wrapper {
        Ok(RpcRequestWrapper::Single(request)) => {
            let res = map_http_requests(&request, service_context).await;
            ethrex_rpc::rpc_response(request.id, res).map_err(|_| StatusCode::BAD_REQUEST)?
        }
        Ok(RpcRequestWrapper::Multiple(requests)) => {
            let mut responses = Vec::new();
            for req in requests {
                let res = map_http_requests(&req, service_context.clone()).await;
                responses.push(
                    ethrex_rpc::rpc_response(req.id, res).map_err(|_| StatusCode::BAD_REQUEST)?,
                );
            }
            serde_json::to_value(responses).map_err(|_| StatusCode::BAD_REQUEST)?
        }
        Err(_) => ethrex_rpc::rpc_response(
            RpcRequestId::String("".to_string()),
            Err(ethrex_rpc::RpcErr::ServerError(
                "Invalid request body".to_string(),
            )),
        )
        .map_err(|_| StatusCode::BAD_REQUEST)?,
    };
    Ok(Json(res))
}

/// Handle requests that can come from either clients or other users
pub async fn map_http_requests(req: &RpcRequest, context: RpcApiContext) -> Result<Value, RpcErr> {
    match resolve_namespace(&req.method) {
        // `Eth` is handled here (not delegated to L1) so that L2-specific
        // overrides in `map_eth_requests` see the full L2 context. Because we
        // bypass `ethrex_rpc::map_http_requests`, the `--http.api` allowlist
        // guard must be enforced explicitly here. Any future namespace that
        // gains a dedicated arm before the `_` fallthrough must do the same.
        Ok(RpcNamespace::L1RpcNamespace(L1RpcNamespace::Eth)) => {
            if !context
                .l1_ctx
                .allowed_namespaces
                .contains(&L1RpcNamespace::Eth)
            {
                return Err(RpcErr::L1RpcErr(ethrex_rpc::RpcErr::MethodNotServedHere {
                    method: req.method.clone(),
                    reason: "the 'eth' namespace is not enabled on this endpoint; add it to \
                             --http.api"
                        .to_string(),
                }));
            }
            map_eth_requests(req, context).await
        }
        Ok(RpcNamespace::EthrexL2) => {
            if !context.ethrex_namespace_allowed {
                return Err(RpcErr::L1RpcErr(ethrex_rpc::RpcErr::MethodNotServedHere {
                    method: req.method.clone(),
                    reason: "the 'ethrex' namespace is disabled on this endpoint; enable it with \
                             --http.api.ethrex"
                        .to_string(),
                }));
            }
            map_l2_requests(req, context).await
        }
        _ => ethrex_rpc::map_http_requests(req, context.l1_ctx)
            .await
            .map_err(RpcErr::L1RpcErr),
    }
}

pub async fn map_eth_requests(req: &RpcRequest, context: RpcApiContext) -> Result<Value, RpcErr> {
    match req.method.as_str() {
        "eth_sendRawTransaction" => {
            let tx = SendRawTransactionRequest::parse(&req.params)?;
            if let SendRawTransactionRequest::EIP4844(wrapped_blob_tx) = tx {
                debug!(
                    "EIP-4844 transaction are not supported in the L2: {:#x}",
                    Transaction::EIP4844Transaction(wrapped_blob_tx.tx).hash(&NativeCrypto)
                );
                return Err(RpcErr::InvalidEthrexL2Message(
                    "EIP-4844 transactions are not supported in the L2".to_string(),
                ));
            }
            SendRawTransactionRequest::call(req, context.l1_ctx)
                .await
                .map_err(RpcErr::L1RpcErr)
        }
        "debug_executionWitness" => {
            let request = ExecutionWitnessRequest::parse(&req.params)?;
            handle_execution_witness(&request, context)
                .await
                .map_err(RpcErr::L1RpcErr)
        }
        "eth_feeHistory" => {
            let operator_fee = operator_fee_lookup(context.rollup_store);
            FeeHistoryRequest::call_on_l2(req, context.l1_ctx, operator_fee)
                .await
                .map_err(RpcErr::L1RpcErr)
        }
        _other_eth_method => ethrex_rpc::map_eth_requests(req, context.l1_ctx)
            .await
            .map_err(RpcErr::L1RpcErr),
    }
}

pub async fn map_l2_requests(req: &RpcRequest, context: RpcApiContext) -> Result<Value, RpcErr> {
    match req.method.as_str() {
        "ethrex_sendTransaction" => SponsoredTx::call(req, context).await,
        "ethrex_getL1MessageProof" => GetL1MessageProof::call(req, context).await,
        "ethrex_batchNumber" => BatchNumberRequest::call(req, context).await,
        "ethrex_getBatchByBlock" => GetBatchByBatchBlockNumberRequest::call(req, context).await,
        "ethrex_getBatchByNumber" => GetBatchByBatchNumberRequest::call(req, context).await,
        "ethrex_getBaseFeeVaultAddress" => GetBaseFeeVaultAddress::call(req, context).await,
        "ethrex_getOperatorFeeVaultAddress" => GetOperatorFeeVaultAddress::call(req, context).await,
        "ethrex_getOperatorFee" => GetOperatorFee::call(req, context).await,
        "ethrex_getL1FeeVaultAddress" => GetL1FeeVaultAddress::call(req, context).await,
        "ethrex_getL1BlobBaseFee" => GetL1BlobBaseFeeRequest::call(req, context).await,
        "ethrex_getNativeWithdrawalProof" => GetNativeWithdrawalProof::call(req, context).await,
        unknown_ethrex_l2_method => {
            Err(ethrex_rpc::RpcErr::MethodNotFound(unknown_ethrex_l2_method.to_owned()).into())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ethrex_common::types::{
        Block, BlockBody, BlockHeader, EIP1559Transaction, PrivilegedL2Transaction, Receipt,
        fee_config::{FeeConfig, OperatorFeeConfig},
    };
    use ethrex_storage::{EngineType, Store};
    use ethrex_storage_rollup::EngineTypeRollup;

    async fn test_context(ethrex_namespace_allowed: bool) -> RpcApiContext {
        let storage =
            Store::new("temp.db", EngineType::InMemory).expect("Failed to create test DB");
        test_context_with_storage(storage, ethrex_namespace_allowed).await
    }

    async fn test_context_with_storage(
        storage: Store,
        ethrex_namespace_allowed: bool,
    ) -> RpcApiContext {
        // The L2 context owns its `l1_ctx` by value, so the guard cannot be kept
        // alive alongside it without depending on drop order.
        let l1_ctx = ethrex_rpc::test_utils::default_context_with_storage(storage)
            .await
            .into_detached();
        let rollup_store = ethrex_storage_rollup::StoreRollup::new(
            std::path::Path::new(""),
            EngineTypeRollup::InMemory,
        )
        .expect("Failed to create rollup store");
        RpcApiContext {
            l1_ctx,
            valid_delegation_addresses: vec![],
            sponsor_pk: SecretKey::from_byte_array(&[0xab; 32]).unwrap(),
            rollup_store,
            sponsored_gas_limit: 0,
            ethrex_namespace_allowed,
        }
    }

    /// With `--http.api.ethrex=false`, L2-specific `ethrex_*` methods must be
    /// rejected at the dispatcher and never reach handlers — while still saying
    /// the namespace is disabled rather than unimplemented.
    #[tokio::test]
    async fn ethrex_namespace_blocked_when_disabled() {
        let body = r#"{"jsonrpc":"2.0","method":"ethrex_batchNumber","params":[],"id":1}"#;
        let request: RpcRequest = serde_json::from_str(body).unwrap();
        let context = test_context(false).await;

        let result = map_http_requests(&request, context).await;
        match result {
            Err(RpcErr::L1RpcErr(ethrex_rpc::RpcErr::MethodNotServedHere { method, reason })) => {
                assert_eq!(method, "ethrex_batchNumber");
                assert!(
                    reason.contains("--http.api.ethrex"),
                    "names the flag: {reason}"
                );
            }
            other => panic!("expected MethodNotServedHere, got {other:?}"),
        }
    }

    /// The fee config of a block that may replace the canonical one is stored before that.
    #[tokio::test]
    async fn fees_are_the_ones_of_the_canonical_block() {
        use ethrex_common::types::{
            Block, BlockHeader,
            fee_config::{FeeConfig, L1FeeConfig, OperatorFeeConfig},
        };

        let context = test_context(true).await;
        let storage = context.l1_ctx.storage.clone();
        let mut hashes = Vec::new();
        for byte in [1, 2] {
            let header = BlockHeader {
                number: 1,
                extra_data: vec![byte].into(),
                ..Default::default()
            };
            let block = Block::new(header, Default::default());
            let vault = Address::repeat_byte(byte);
            let fee_config = FeeConfig {
                base_fee_vault: Some(vault),
                operator_fee_config: Some(OperatorFeeConfig {
                    operator_fee_vault: vault,
                    operator_fee_per_gas: byte.into(),
                }),
                l1_fee_config: Some(L1FeeConfig {
                    l1_fee_vault: vault,
                    l1_fee_per_blob_gas: byte.into(),
                }),
            };
            hashes.push(block.hash());
            context
                .rollup_store
                .store_fee_config_by_block(block.hash(), fee_config)
                .await
                .unwrap();
            storage.add_block(block).await.unwrap();
        }
        let vault = |byte| Value::String(format!("{:#x}", Address::repeat_byte(byte)));
        let fees = async |block: &str| {
            let mut fees = Vec::new();
            for method in [
                "ethrex_getBaseFeeVaultAddress",
                "ethrex_getOperatorFeeVaultAddress",
                "ethrex_getL1FeeVaultAddress",
                "ethrex_getOperatorFee",
                "ethrex_getL1BlobBaseFee",
            ] {
                let request = serde_json::json!({
                    "jsonrpc": "2.0", "id": 1, "method": method, "params": [block],
                });
                let request = serde_json::from_value(request).unwrap();
                fees.push(map_http_requests(&request, context.clone()).await.unwrap());
            }
            fees
        };

        for (byte, hash) in [(1_u8, hashes[0]), (2, hashes[1]), (1, hashes[0])] {
            storage
                .forkchoice_update(vec![(1, hash)], 1, hash, None, None)
                .await
                .unwrap();
            let expected = [
                vault(byte),
                vault(byte),
                vault(byte),
                Value::String(format!("{byte:#x}")),
                byte.into(),
            ];
            for block in ["0x1", "latest"] {
                assert_eq!(fees(block).await, expected, "{block}");
            }
        }

        // A block that isn't there yet doesn't have any.
        let none = [
            Value::Null,
            Value::Null,
            Value::Null,
            Value::String("0x0".to_owned()),
            0.into(),
        ];
        assert_eq!(fees("0x2").await, none);
    }

    /// Batches larger than `MAX_BATCH_SIZE` (1000) are parsed only up to their first
    /// 1001 requests, so the L2 HTTP handler must reject them whole rather than serve
    /// the parsed prefix.
    #[tokio::test]
    async fn http_rejects_oversize_batch() {
        let request = r#"{"jsonrpc":"2.0","method":"eth_chainId","params":[],"id":1}"#;
        let body = format!("[{}]", vec![request; 1001].join(","));
        let Json(response) = handle_http_request(State(test_context(true).await), body)
            .await
            .unwrap();
        assert_eq!(response["error"]["code"], -32600, "got {response}");
        assert!(response["id"].is_null());
    }

    /// The context of an L2 whose chain is genesis and one block for each of `transactions`,
    /// holding only that transaction, at a base fee of 10 wei.
    async fn context_with_blocks(transactions: Vec<Transaction>) -> RpcApiContext {
        let storage = ethrex_rpc::test_utils::setup_store().await;
        let mut canonical = Vec::new();
        for (number, transaction) in (1..).zip(transactions) {
            let receipt = Receipt::new(transaction.tx_type(), true, 21_000, vec![]);
            let block = Block::new(
                BlockHeader {
                    number,
                    base_fee_per_gas: Some(10),
                    gas_limit: 30_000_000,
                    gas_used: 21_000,
                    ..Default::default()
                },
                BlockBody {
                    transactions: vec![transaction],
                    ..Default::default()
                },
            );
            let hash = block.hash();
            storage.add_block(block).await.unwrap();
            storage.add_receipts(hash, vec![receipt]).await.unwrap();
            canonical.push((number, hash));
        }
        let (head_number, head_hash) = *canonical.last().unwrap();
        storage
            .forkchoice_update(canonical, head_number, head_hash, None, None)
            .await
            .unwrap();
        test_context_with_storage(storage, true).await
    }

    /// Stores the fee config block `number` was executed with, its operator fee per gas
    /// `operator_fee_per_gas` if it had one.
    async fn store_operator_fee(
        context: &RpcApiContext,
        number: u64,
        operator_fee_per_gas: Option<u64>,
    ) {
        let fee_config = FeeConfig {
            operator_fee_config: operator_fee_per_gas.map(|operator_fee_per_gas| {
                OperatorFeeConfig {
                    operator_fee_vault: Address::zero(),
                    operator_fee_per_gas,
                }
            }),
            ..Default::default()
        };
        let storage = &context.l1_ctx.storage;
        let block_hash = storage.get_canonical_block_hash(number).await.unwrap();
        context
            .rollup_store
            .store_fee_config_by_block(block_hash.unwrap(), fee_config)
            .await
            .unwrap();
    }

    /// The median rewards `eth_feeHistory` answers for the last `block_count` blocks.
    async fn median_rewards(context: &RpcApiContext, block_count: u64) -> Value {
        let request: RpcRequest = serde_json::from_value(serde_json::json!({
            "jsonrpc": "2.0",
            "method": "eth_feeHistory",
            "params": [format!("{block_count:#x}"), "latest", [50.0]],
            "id": 1,
        }))
        .unwrap();
        map_http_requests(&request, context.clone()).await.unwrap()["reward"].clone()
    }

    fn eip1559_tx(tip_cap: u64, fee_cap: u64) -> Transaction {
        Transaction::EIP1559Transaction(EIP1559Transaction {
            max_priority_fee_per_gas: tip_cap.into(),
            max_fee_per_gas: fee_cap.into(),
            ..Default::default()
        })
    }

    /// The rewards of an L2 block are the tips its coinbase was paid: what the fee cap leaves
    /// after the base fee and the operator fee the block was executed with, and nothing from a
    /// privileged transaction; also when they are answered from the entries kept.
    #[tokio::test]
    async fn fee_history_rewards_are_the_tips_paid_on_the_l2() {
        let privileged = Transaction::PrivilegedL2Transaction(PrivilegedL2Transaction {
            max_priority_fee_per_gas: 15,
            max_fee_per_gas: 15,
            ..Default::default()
        });
        let context =
            context_with_blocks(vec![eip1559_tx(5, 15), eip1559_tx(5, 15), privileged]).await;
        store_operator_fee(&context, 1, Some(3)).await;
        store_operator_fee(&context, 2, None).await;
        store_operator_fee(&context, 3, None).await;

        let expected = serde_json::json!([["0x2"], ["0x5"], ["0x0"]]);
        assert_eq!(median_rewards(&context, 3).await, expected);
        assert_eq!(median_rewards(&context, 3).await, expected);
    }

    /// Each block of a history long enough to be read in parallel has its own operator fee.
    #[tokio::test]
    async fn fee_history_uses_the_operator_fee_of_each_block() {
        let context = context_with_blocks(vec![eip1559_tx(100, 100); 40]).await;
        for number in 1..=40 {
            store_operator_fee(&context, number, Some(number)).await;
        }
        let expected: Vec<[String; 1]> = (1..=40)
            .map(|operator_fee| [format!("{:#x}", 100 - 10 - operator_fee)])
            .collect();
        assert_eq!(
            median_rewards(&context, 40).await,
            serde_json::json!(expected)
        );
    }

    /// A canonical block can have no fee config stored, such as one synced from L1. A fee history
    /// takes its operator fee as 0 until there is one, and must not keep that answer.
    #[tokio::test]
    async fn fee_history_picks_up_a_fee_config_stored_after_the_block() {
        let context = context_with_blocks(vec![eip1559_tx(5, 15)]).await;
        assert_eq!(
            median_rewards(&context, 1).await,
            serde_json::json!([["0x5"]])
        );
        store_operator_fee(&context, 1, Some(3)).await;
        assert_eq!(
            median_rewards(&context, 1).await,
            serde_json::json!([["0x2"]])
        );
    }
}
