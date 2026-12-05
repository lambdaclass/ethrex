use crate::authentication::require_jwt;
use crate::debug::bad_blocks::GetBadBlocksRequest;
use crate::debug::chain_config::ChainConfigRequest;
use crate::debug::execution_witness::ExecutionWitnessRequest;
use crate::debug::execution_witness_by_hash::ExecutionWitnessByBlockHashRequest;
use crate::debug::set_head::SetHeadRequest;
use crate::engine::blobs::{BlobsV2Request, BlobsV3Request, BlobsV4Request};
use crate::engine::client_version::GetClientVersionV1Request;
use crate::engine::in_flight::InFlightPayloads;
use crate::engine::payload::{
    GetPayloadV5Request, GetPayloadV6Request, NewPayloadV5Request, NewPayloadWithWitnessV4Request,
    NewPayloadWithWitnessV5Request,
};
use crate::engine::{
    ExchangeCapabilitiesRequest,
    blobs::BlobsV1Request,
    exchange_transition_config::ExchangeTransitionConfigV1Req,
    fork_choice::{
        ForkChoiceUpdatedV1, ForkChoiceUpdatedV2, ForkChoiceUpdatedV3, ForkChoiceUpdatedV4,
    },
    payload::{
        GetPayloadBodiesByHashV1Request, GetPayloadBodiesByHashV2Request,
        GetPayloadBodiesByRangeV1Request, GetPayloadBodiesByRangeV2Request, GetPayloadV1Request,
        GetPayloadV2Request, GetPayloadV3Request, GetPayloadV4Request, NewPayloadV1Request,
        NewPayloadV2Request, NewPayloadV3Request, NewPayloadV4Request,
    },
};
use crate::eth::client::Config;
use crate::eth::filter::NewPendingTransactionFilterRequest;
use crate::eth::{
    account::{
        GetBalanceRequest, GetCodeRequest, GetProofRequest, GetStorageAtRequest,
        GetStorageValuesRequest, GetTransactionCountRequest,
    },
    block::{
        BlockNumberRequest, GetBlobBaseFee, GetBlockByHashRequest, GetBlockByNumberRequest,
        GetBlockReceiptsRequest, GetBlockTransactionCountRequest, GetHeaderByHashRequest,
        GetHeaderByNumberRequest, GetRawBlockRequest, GetRawHeaderRequest, GetRawReceipts,
        GetUncleCountRequest,
    },
    block_access_list::{BlockAccessListRequest, RawBlockAccessListRequest},
    call_bundle::CallBundleRequest,
    capabilities::CapabilitiesRequest,
    client::{ChainId, Syncing},
    fee_market::FeeHistoryRequest,
    filter::{
        self, ActiveFilters, DeleteFilterRequest, FilterChangesRequest, FilterLogsRequest,
        NewBlockFilterRequest, NewFilterRequest,
    },
    gas_price::GasPrice,
    gas_tip_estimator::GasTipEstimator,
    logs::{LogQueryLimits, LogsFilter},
    simulate::EthSimulateRequest,
    transaction::{
        CallRequest, CreateAccessListRequest, EstimateGasRequest, GetRawTransaction,
        GetRawTransactionByBlockAndIndex, GetTransactionByBlockHashAndIndexRequest,
        GetTransactionByBlockNumberAndIndexRequest, GetTransactionByHashRequest,
        GetTransactionReceiptRequest,
    },
};
use crate::subscription_manager::{SubscriptionManager, SubscriptionManagerProtocol};
use crate::testing::BuildBlockV1Request;
use crate::tracing::{
    TraceBlockByHashRequest, TraceBlockByNumberRequest, TraceCallRequest, TraceTransactionRequest,
};
use crate::types::transaction::SendRawTransactionRequest;
use crate::utils::{
    BorrowedRpcRequest, CappedSeqVisitor, RpcErr, RpcErrorMetadata, RpcErrorResponse, RpcNamespace,
    RpcRequest, RpcRequestId, RpcSuccessResponse,
};
use crate::{admin, net};
use crate::{eth, mempool};
use axum::BoxError;
use axum::body::{Body, HttpBody};
use axum::extract::ws::{Message, WebSocket};
use axum::extract::{DefaultBodyLimit, FromRequest, Request, State, WebSocketUpgrade};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::{Json, Router, http::StatusCode, routing::post};
use bytes::Bytes;
use ethrex_blockchain::Blockchain;
use ethrex_blockchain::error::ChainError;
use ethrex_common::types::block_access_list::BlockAccessList;
use ethrex_common::types::block_execution_witness::ExecutionWitness;
use ethrex_common::types::{Block, BlockHeader};
use ethrex_metrics::rpc::{RpcOutcome, record_async_duration, record_rpc_outcome};
use ethrex_p2p::peer_handler::PeerHandler;
use ethrex_p2p::sync_manager::SyncManager;
use ethrex_p2p::types::SharedLocalNode;
use ethrex_storage::Store;
use futures::StreamExt;
use serde::{
    Deserialize, Deserializer,
    de::{IgnoredAny, MapAccess, SeqAccess, Visitor, value::MapAccessDeserializer},
};
use serde_json::{Value, value::RawValue};
use spawned_concurrency::tasks::ActorRef;
use std::{
    collections::{HashMap, HashSet},
    fmt,
    future::IntoFuture,
    marker::PhantomData,
    net::SocketAddr,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::Duration,
};
use tokio::net::TcpListener;
use tokio::sync::{
    Mutex as TokioMutex, OwnedSemaphorePermit, Semaphore,
    mpsc::{UnboundedSender, error::SendError, unbounded_channel},
    oneshot,
};
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;
use tokio_util::task::task_tracker::TaskTrackerToken;
use tower_http::cors::CorsLayer;
use tracing::{error, info, warn};
use tracing_subscriber::{EnvFilter, Registry, reload};

// only works on linux
#[cfg(all(feature = "jemalloc_profiling", target_os = "linux"))]
pub async fn handle_get_heap() -> Result<impl IntoResponse, (StatusCode, String)> {
    let Some(mutex) = jemalloc_pprof::PROF_CTL.as_ref() else {
        return Err((
            StatusCode::NOT_IMPLEMENTED,
            "jemalloc profiling is not available".into(),
        ));
    };
    let mut prof_ctl = mutex.lock().await;
    require_profiling_activated(&prof_ctl)?;
    let pprof = prof_ctl
        .dump_pprof()
        .map_err(|err| (StatusCode::INTERNAL_SERVER_ERROR, err.to_string()))?;
    Ok(pprof)
}

// Feature-disabled stubs (no dependency on jemalloc_pprof)
#[cfg(not(all(feature = "jemalloc_profiling", target_os = "linux")))]
pub async fn handle_get_heap() -> Result<(), (StatusCode, String)> {
    Err((
        StatusCode::NOT_IMPLEMENTED,
        "jemalloc profiling is not available (build with `ethrex-rpc/jemalloc_profiling`, it only works on linux)".into(),
    ))
}

/// Checks whether jemalloc profiling is activated an returns an error response if not.
#[cfg(all(feature = "jemalloc_profiling", target_os = "linux"))]
fn require_profiling_activated(
    prof_ctl: &jemalloc_pprof::JemallocProfCtl,
) -> Result<(), (StatusCode, String)> {
    if prof_ctl.activated() {
        Ok(())
    } else {
        Err((
            axum::http::StatusCode::FORBIDDEN,
            "heap profiling not activated".into(),
        ))
    }
}

#[cfg(all(feature = "jemalloc_profiling", target_os = "linux"))]
pub async fn handle_get_heap_flamegraph() -> Result<impl IntoResponse, (StatusCode, String)> {
    use axum::body::Body;
    use axum::http::header::CONTENT_TYPE;
    use axum::response::Response;

    let Some(mutex) = jemalloc_pprof::PROF_CTL.as_ref() else {
        return Err((
            StatusCode::NOT_IMPLEMENTED,
            "jemalloc profiling is not available".into(),
        ));
    };
    let mut prof_ctl = mutex.lock().await;
    require_profiling_activated(&prof_ctl)?;
    let svg = prof_ctl
        .dump_flamegraph()
        .map_err(|err| (StatusCode::INTERNAL_SERVER_ERROR, err.to_string()))?;
    Response::builder()
        .header(CONTENT_TYPE, "image/svg+xml")
        .body(Body::from(svg))
        .map_err(|err| (StatusCode::INTERNAL_SERVER_ERROR, err.to_string()))
}

#[cfg(not(all(feature = "jemalloc_profiling", target_os = "linux")))]
pub async fn handle_get_heap_flamegraph() -> Result<(), (StatusCode, String)> {
    Err((
        StatusCode::NOT_IMPLEMENTED,
        "jemalloc profiling is not available (build with `ethrex-rpc/jemalloc_profiling`, it only works on linux)".into(),
    ))
}

/// Wrapper for JSON-RPC requests that can be either single or batched.
///
/// According to the JSON-RPC 2.0 specification, clients may send either a single
/// request object or an array of request objects (batch request).
pub enum RpcRequestWrapper {
    /// A single JSON-RPC request.
    Single(RpcRequest),
    /// A batch of JSON-RPC requests to be processed together.
    Multiple(Vec<RpcRequest>),
}

// Hand-written instead of `#[serde(untagged)]`: the derived impl buffers the whole body
// into an intermediate tree before trying each variant, which costs several times the
// body size and would undo the raw `params`. This streams either one request object or
// an array of them, materializing at most `MAX_BATCH_SIZE + 1` requests; callers reject
// a batch over `MAX_BATCH_SIZE` with `validate_batch`.
impl<'de> Deserialize<'de> for RpcRequestWrapper {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct WrapperVisitor;

        impl<'de> Visitor<'de> for WrapperVisitor {
            type Value = RpcRequestWrapper;

            fn expecting(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
                formatter.write_str("a JSON-RPC request object or an array of them")
            }

            fn visit_map<A: MapAccess<'de>>(self, map: A) -> Result<Self::Value, A::Error> {
                RpcRequest::deserialize(MapAccessDeserializer::new(map))
                    .map(RpcRequestWrapper::Single)
            }

            fn visit_seq<A: SeqAccess<'de>>(self, seq: A) -> Result<Self::Value, A::Error> {
                CappedSeqVisitor {
                    max: MAX_BATCH_SIZE,
                    marker: PhantomData,
                }
                .visit_seq(seq)
                .map(RpcRequestWrapper::Multiple)
            }
        }

        deserializer.deserialize_any(WrapperVisitor)
    }
}

/// Borrowing counterpart of [`RpcRequestWrapper`] for Auth-RPC so single requests can
/// avoid copying large parameter payloads (such as `engine_newPayloadV3/V4`) into
/// intermediate `Box<RawValue>` buffers.
enum BorrowedRpcRequestWrapper<'a> {
    Single(BorrowedRpcRequest<'a>),
    Multiple(Vec<RpcRequest>),
}

impl<'de> Deserialize<'de> for BorrowedRpcRequestWrapper<'de> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct BorrowedWrapperVisitor;

        impl<'de> Visitor<'de> for BorrowedWrapperVisitor {
            type Value = BorrowedRpcRequestWrapper<'de>;

            fn expecting(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
                formatter.write_str("a JSON-RPC request object or an array of them")
            }

            fn visit_map<A: MapAccess<'de>>(self, map: A) -> Result<Self::Value, A::Error> {
                BorrowedRpcRequest::deserialize(MapAccessDeserializer::new(map))
                    .map(BorrowedRpcRequestWrapper::Single)
            }

            fn visit_seq<A: SeqAccess<'de>>(self, seq: A) -> Result<Self::Value, A::Error> {
                CappedSeqVisitor {
                    max: MAX_BATCH_SIZE,
                    marker: PhantomData,
                }
                .visit_seq(seq)
                .map(BorrowedRpcRequestWrapper::Multiple)
            }
        }

        deserializer.deserialize_any(BorrowedWrapperVisitor)
    }
}

fn slice_range_in_body(body: &str, slice: &str) -> Option<std::ops::Range<usize>> {
    let base = body.as_ptr() as usize;
    let start = (slice.as_ptr() as usize).checked_sub(base)?;
    let end = start.checked_add(slice.len())?;
    (end <= body.len() && body.is_char_boundary(start) && body.is_char_boundary(end))
        .then_some(start..end)
}

/// Channel message type for the block executor worker thread.
type BlockWorkerMessage = (
    oneshot::Sender<Result<Option<ExecutionWitness>, ChainError>>,
    Block,
    Option<BlockAccessList>,
    bool,
    // The block's parent header when the caller already has it.
    Option<BlockHeader>,
);

/// Coordinates detached `engine_newPayload` classifier task admission and shutdown drain.
///
/// Once [`Self::close_and_drain`] sets `closed = true`, no late connection handler (even
/// one still alive after the HTTP drain deadline) can reserve a new token and enqueue a
/// block or write to the store. If any classifier task is still pending when
/// the drain deadline expires (e.g. on the shared-runtime fallback), `force_cancel` aborts
/// it. A task that holds an admitted store write (the ACCEPTED payload stash, or a
/// classifier already past its cancellation check) ignores `force_cancel`, so the drain
/// keeps waiting for it, bounded, before returning: the node flushes and closes the store
/// once Auth-RPC reports it is done.
#[derive(Clone, Default)]
pub(crate) struct AuthRpcClassifierGate {
    closed: Arc<Mutex<bool>>,
    tasks: TaskTracker,
    force_cancel: CancellationToken,
    /// Fired when the drain starts waiting for admitted writes, so a test can hold a write
    /// across every earlier deadline and observe which way shutdown goes.
    #[cfg(test)]
    admitted_write_wait_hook: Arc<Mutex<Option<oneshot::Sender<()>>>>,
}

/// Deadlines for [`AuthRpcClassifierGate::close_and_drain`].
#[derive(Clone, Copy, Debug)]
struct ClassifierDrainTimeouts {
    /// How long classifier tasks get to finish before they are cancelled.
    drain: Duration,
    /// How long cancelled tasks get to observe the cancellation and exit.
    cancel_grace: Duration,
    /// How much longer to wait, after the grace period, for tasks holding an admitted
    /// store write, which run to completion regardless of cancellation.
    admitted_writes: Duration,
}

impl ClassifierDrainTimeouts {
    const DEFAULT: Self = Self {
        drain: AUTHRPC_CLASSIFIER_DRAIN_TIMEOUT,
        cancel_grace: AUTHRPC_HANDLER_CANCEL_GRACE,
        admitted_writes: AUTHRPC_ADMITTED_WRITE_DRAIN_TIMEOUT,
    };

    #[cfg(test)]
    fn with_drain(drain: Duration) -> Self {
        Self {
            drain,
            ..Self::DEFAULT
        }
    }
}

impl AuthRpcClassifierGate {
    fn new() -> Self {
        Self::default()
    }

    pub(crate) fn try_reserve(&self) -> Option<(TaskTrackerToken, CancellationToken)> {
        let closed = self.closed.lock().unwrap_or_else(|e| e.into_inner());
        if *closed {
            return None;
        }
        Some((self.tasks.token(), self.force_cancel.clone()))
    }

    async fn close_and_drain(&self, timeouts: ClassifierDrainTimeouts) {
        {
            let mut closed = self.closed.lock().unwrap_or_else(|e| e.into_inner());
            *closed = true;
            self.tasks.close();
        }
        if timeout(timeouts.drain, self.tasks.wait()).await.is_ok() {
            return;
        }
        warn!(
            remaining = self.tasks.len(),
            timeout_secs = timeouts.drain.as_secs(),
            "Auth-RPC classifier tasks did not finish before deadline; cancelling remaining tasks"
        );
        self.force_cancel.cancel();
        if timeout(timeouts.cancel_grace, self.tasks.wait())
            .await
            .is_ok()
        {
            return;
        }
        // What is left holds an admitted store write that ignores cancellation. Returning
        // now would let the node run its final store flush while that write is still in
        // flight, and lose it if the process exits first. Keep waiting, bounded.
        error!(
            remaining = self.tasks.len(),
            timeout_secs = timeouts.admitted_writes.as_secs(),
            "Auth-RPC shutdown is waiting for admitted store writes before the final database flush"
        );
        #[cfg(test)]
        if let Some(hook) = self
            .admitted_write_wait_hook
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            let _ = hook.send(());
        }
        if timeout(timeouts.admitted_writes, self.tasks.wait())
            .await
            .is_err()
        {
            error!(
                remaining = self.tasks.len(),
                timeout_secs = timeouts.admitted_writes.as_secs(),
                "Auth-RPC admitted store writes did not finish before deadline; the final database flush will race them and they may be lost"
            );
        }
    }
}

/// Hands blocks to the block executor thread, and tracks the ones being executed so a
/// re-sent `engine_newPayload` waits for the running execution instead of queueing its
/// block again.
#[derive(Clone)]
pub struct BlockWorkerChannel {
    sender: UnboundedSender<BlockWorkerMessage>,
    in_flight: Arc<InFlightPayloads>,
    classifier_gate: AuthRpcClassifierGate,
}

impl BlockWorkerChannel {
    /// Fails only once the block executor has stopped. The unsent message is dropped.
    pub(crate) fn send(&self, message: BlockWorkerMessage) -> Result<(), SendError<()>> {
        self.sender.send(message).map_err(|_| SendError(()))
    }

    pub(crate) fn in_flight(&self) -> &Arc<InFlightPayloads> {
        &self.in_flight
    }

    /// Reserves a tracked classifier/write slot before enqueuing a block or writing to
    /// storage. Returns `None` once Auth-RPC has closed admission for shutdown.
    pub(crate) fn try_reserve_classifier(&self) -> Option<(TaskTrackerToken, CancellationToken)> {
        self.classifier_gate.try_reserve()
    }

    pub(crate) fn classifier_gate(&self) -> &AuthRpcClassifierGate {
        &self.classifier_gate
    }
}

/// Default `--rpc.gascap`: the gas a simulation RPC may run with. The same value geth
/// uses, and well above any mainnet block gas limit a single call could be asked to spend.
pub const DEFAULT_RPC_GAS_CAP: u64 = 50_000_000;

/// This struct contains all the dependencies that RPC handlers need to process requests,
/// including storage access, blockchain state, P2P networking, and configuration.
///
/// The context is cloned for each request, with most fields being cheap `Arc` references.
#[derive(Clone)]
pub struct RpcApiContext {
    /// Database storage for blocks, transactions, and state.
    pub storage: Store,
    /// Blockchain instance for block validation and execution.
    pub blockchain: Arc<Blockchain>,
    /// Active log filters for `eth_newFilter` / `eth_getFilterChanges` endpoints.
    pub active_filters: ActiveFilters,
    /// Sync manager for coordinating block synchronization (None for L2 nodes).
    pub syncer: Option<Arc<SyncManager>>,
    /// Peer handler for P2P network operations (None for L2 nodes).
    pub peer_handler: Option<PeerHandler>,
    /// Node identity and configuration data.
    pub node_data: NodeData,
    /// Gas tip estimator for `eth_gasPrice` and `eth_maxPriorityFeePerGas`.
    pub gas_tip_estimator: Arc<TokioMutex<GasTipEstimator>>,
    /// Handler for dynamically changing log filter levels via `admin_setLogLevel`.
    pub log_filter_handler: Option<reload::Handle<EnvFilter, Registry>>,
    /// Maximum gas limit for blocks (used in payload building).
    pub gas_ceil: u64,
    /// Gas cap for the simulation RPCs (`eth_call`, `eth_estimateGas`,
    /// `eth_createAccessList`, `debug_traceCall`): a call runs with at most this much gas,
    /// whatever the request asks for. The memory a call can buy (operand padding, memory
    /// expansion) grows with its gas, so without a cap a request asking for 2^64 gas can
    /// make the node attempt an allocation it cannot satisfy. `0` disables the cap.
    pub rpc_gas_cap: u64,
    /// Channel for sending blocks to the block executor worker thread.
    pub block_worker_channel: BlockWorkerChannel,
    /// WebSocket configuration. `None` when the WS server is disabled.
    pub ws: Option<WebSocketConfig>,
    /// Set of RPC namespaces that are allowed over the public HTTP/WS endpoints.
    ///
    /// Methods belonging to namespaces not in this set return `MethodNotFound`.
    /// The `engine` namespace is always served via the authenticated RPC port
    /// and is not gated here.
    pub allowed_namespaces: Arc<HashSet<RpcNamespace>>,
    /// What `eth_getLogs` and log-filter polls may cost, and the work budget they share.
    pub log_query_limits: LogQueryLimits,
}

/// Configuration for the WebSocket RPC server.
#[derive(Clone)]
pub struct WebSocketConfig {
    /// Socket address the WS server listens on.
    pub addr: SocketAddr,
    /// Actor handle for managing `eth_subscribe` / `eth_unsubscribe` connections.
    pub subscription_manager: ActorRef<SubscriptionManager>,
}

impl std::fmt::Debug for RpcApiContext {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut s = f.debug_struct("RpcApiContext");
        s.field("storage", &self.storage)
            .field("blockchain", &self.blockchain)
            .field("syncer", &self.syncer.as_ref().map(|_| ".."))
            .field("peer_handler", &self.peer_handler.as_ref().map(|_| ".."))
            .field("gas_ceil", &self.gas_ceil);
        s.finish()
    }
}

/// Client version information used for identification in the Engine API and P2P.
///
/// This struct contains the individual components of the client version, which are
/// used by `engine_getClientVersionV1` and other identification endpoints.
///
/// Implements `Display` to return the pre-formatted version string.
#[derive(Debug, Clone)]
pub struct ClientVersion {
    /// Client name (e.g., "ethrex").
    pub name: String,
    /// Semantic version (e.g., "0.1.0").
    pub version: String,
    /// Git branch name (e.g., "main").
    pub branch: String,
    /// Git commit hash (full SHA).
    pub commit: String,
    /// OS and architecture (e.g., "x86_64-apple-darwin").
    pub os_arch: String,
    /// Rust compiler version (e.g., "1.70.0").
    pub rustc_version: String,
    /// Pre-formatted version string for efficient Display.
    formatted: String,
}

impl ClientVersion {
    /// Creates a new ClientVersion with all fields and a pre-formatted string.
    pub fn new(
        name: String,
        version: String,
        branch: String,
        commit: String,
        os_arch: String,
        rustc_version: String,
    ) -> Self {
        let formatted = format!(
            "{}/v{}-{}-{}/{}/rustc-v{}",
            name, version, branch, commit, os_arch, rustc_version
        );
        Self {
            name,
            version,
            branch,
            commit,
            os_arch,
            rustc_version,
            formatted,
        }
    }
}

impl std::fmt::Display for ClientVersion {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.formatted)
    }
}

/// Node identity and configuration information.
///
/// Contains the node's cryptographic identity, network endpoints, and metadata
/// used for P2P discovery and RPC responses.
#[derive(Debug, Clone)]
pub struct NodeData {
    /// JWT secret for authenticating Engine API requests from consensus clients.
    pub jwt_secret: Bytes,
    /// Live-updated local node identity (public key, address, and ENR).
    /// Guarded by a std RwLock; callers must clone values out and drop the guard
    /// before any `.await` to avoid holding a !Send guard across await points.
    pub shared_local_node: SharedLocalNode,
    /// Client version information.
    pub client_version: ClientVersion,
    /// Extra data included in mined blocks.
    pub extra_data: Bytes,
}

/// Trait for implementing JSON-RPC method handlers.
///
/// Each RPC method (e.g., `eth_getBalance`, `engine_newPayloadV3`) is implemented
/// as a struct that implements this trait. The trait provides a standard pattern
/// for parsing parameters and handling requests.
///
/// # Example
///
/// ```ignore
/// struct GetBalanceRequest {
///     address: Address,
///     block: BlockId,
/// }
///
/// impl RpcHandler for GetBalanceRequest {
///     fn parse(params: &Option<Vec<Box<RawValue>>>) -> Result<Self, RpcErr> {
///         let params = params.as_ref().ok_or(RpcErr::MissingParam("params"))?;
///         Ok(Self {
///             address: serde_json::from_str(params[0].get())?,
///             block: serde_json::from_str(params[1].get())?,
///         })
///     }
///
///     async fn handle(&self, context: RpcApiContext) -> Result<Value, RpcErr> {
///         let balance = context.storage.get_balance(self.address, self.block)?;
///         Ok(serde_json::to_value(balance)?)
///     }
/// }
/// ```
#[allow(async_fn_in_trait)]
pub trait RpcHandler: Sized {
    /// Parse JSON-RPC parameters into the handler struct.
    ///
    /// Each param is raw JSON text; deserialize it straight into its target type
    /// (`serde_json::from_str(param.get())`) rather than through a `Value`.
    ///
    /// Returns an error if required parameters are missing or have invalid types.
    fn parse(params: &Option<Vec<Box<RawValue>>>) -> Result<Self, RpcErr>;

    /// Entry point for handling an RPC request.
    ///
    /// This method parses the request, records metrics, and delegates to `handle()`.
    /// Most implementations should not override this method.
    async fn call(req: &RpcRequest, context: RpcApiContext) -> Result<Value, RpcErr> {
        let request = Self::parse(&req.params)?;
        let namespace = match req.namespace() {
            Ok(RpcNamespace::Engine) => "engine",
            _ => "rpc",
        };
        let method = req.method.as_str();

        // The handler future is boxed so it is not part of this one. The dispatchers
        // await one `call` per method in a single `match`, and an unoptimized build
        // reserves stack for every arm's future at once, so with the handlers inline
        // each new method grew that frame until a request overflowed the 2 MiB stack.
        let result = record_async_duration(
            namespace,
            method,
            Box::pin(async move { request.handle(context).await }),
        )
        .await;

        let outcome = match &result {
            Ok(_) => RpcOutcome::Success,
            Err(err) => RpcOutcome::Error(get_error_kind(err)),
        };
        record_rpc_outcome(namespace, method, outcome);

        result
    }

    /// Handle the RPC request and return a JSON response.
    ///
    /// This is where the actual business logic for the RPC method lives.
    async fn handle(&self, context: RpcApiContext) -> Result<Value, RpcErr>;
}

fn get_error_kind(err: &RpcErr) -> &'static str {
    match err {
        RpcErr::MethodNotFound(_) => "MethodNotFound",
        RpcErr::MethodNotServedHere { .. } => "MethodNotServedHere",
        RpcErr::WrongParam(_) => "WrongParam",
        RpcErr::BadParams(_) => "BadParams",
        RpcErr::InvalidParams(_) => "InvalidParams",
        RpcErr::InvalidRequest(_) => "InvalidRequest",
        RpcErr::MissingParam(_) => "MissingParam",
        RpcErr::ServerError(_) => "ServerError",
        RpcErr::TooLargeRequest => "TooLargeRequest",
        RpcErr::BadHexFormat(_) => "BadHexFormat",
        RpcErr::UnsupportedFork(_) => "UnsupportedFork",
        RpcErr::Internal(_) => "Internal",
        RpcErr::Vm(_) => "Vm",
        RpcErr::Revert { .. } => "Revert",
        RpcErr::Halt { .. } => "Halt",
        RpcErr::AuthenticationError(_) => "AuthenticationError",
        RpcErr::InvalidForkChoiceState(_) => "InvalidForkChoiceState",
        RpcErr::InvalidPayloadAttributes(_) => "InvalidPayloadAttributes",
        RpcErr::TooDeepReorg(_) => "TooDeepReorg",
        RpcErr::UnknownPayload(_) => "UnknownPayload",
        RpcErr::InvalidProofFormat(_) => "InvalidProofFormat",
        RpcErr::InvalidHeaderFormat(_) => "InvalidHeaderFormat",
        RpcErr::InvalidPayload(_) => "InvalidPayload",
        RpcErr::ProofGenerationUnavailable(_) => "ProofGenerationUnavailable",
        RpcErr::MethodError { .. } => "MethodError",
        RpcErr::ResourceNotFound(_) => "ResourceNotFound",
        RpcErr::PrunedHistoryUnavailable(_) => "PrunedHistoryUnavailable",
        RpcErr::LimitExceeded(_) => "LimitExceeded",
    }
}

/// Duration after which inactive filters are cleaned up.
///
/// Filters created via `eth_newFilter` are automatically removed if not
/// accessed within this duration. In tests, this is set to 1 second for
/// faster test execution.
pub const FILTER_DURATION: Duration = {
    if cfg!(test) {
        Duration::from_secs(1)
    } else {
        Duration::from_secs(5 * 60)
    }
};

/// Spawns a dedicated thread for sequential block execution.
///
/// Blocks received from the consensus client via `engine_newPayload` are sent
/// to this worker thread for execution. This ensures blocks are processed
/// sequentially and prevents the async runtime from being blocked by CPU-intensive
/// block execution.
///
/// Also spawns the mempool prewarmer when enabled (see
/// `ethrex_blockchain::prewarm`): the executor cancels any in-flight warming
/// pass before each import and triggers a new one after each cleanly
/// imported block, when synced and idle.
///
/// # Returns
///
/// An unbounded channel sender for submitting blocks (each submission includes
/// a oneshot channel for receiving the execution result), plus the executor
/// thread's `JoinHandle`.
///
/// The thread runs until every sender is dropped. Long-lived callers (the node)
/// drop the handle and leave it detached; callers that must reclaim the thread
/// deterministically drop the sender first and then join, which is what
/// `test_utils::TestContext` does so a test's threads do not outlive it.
///
/// # Panics
///
/// Panics if the worker thread cannot be spawned.
pub fn start_block_executor(
    blockchain: Arc<Blockchain>,
) -> (BlockWorkerChannel, std::thread::JoinHandle<()>) {
    let (block_worker_channel, mut block_receiver) = unbounded_channel::<BlockWorkerMessage>();
    let prewarmer = ethrex_blockchain::prewarm::MempoolPrewarmer::spawn(blockchain.clone());
    let executor = std::thread::Builder::new()
        .name("block_executor".to_string())
        .spawn(move || {
            while let Some((notify, block, bal, make_witness, parent_header)) =
                block_receiver.blocking_recv()
            {
                // Kill any in-flight warming before touching the executor's
                // resources.
                if let Some(handle) = &prewarmer {
                    handle.cancel_current();
                }
                let imported_header = prewarmer.as_ref().map(|_| block.header.clone());
                // Every block on this channel was assembled from an engine payload
                // (`engine::payload::enqueue_block` is the only sender), which is what
                // `add_block_pipeline_from_payload` requires.
                let result = blockchain.add_block_pipeline_from_payload(
                    block,
                    bal.map(Arc::new),
                    parent_header,
                    make_witness,
                );
                // Deliver `VALID`/`INVALID` to the Auth-RPC handler FIRST so waking the
                // background mempool prewarmer never delays the `engine_newPayload` response.
                let is_ok = result.is_ok();
                let _ = notify
                    .send(result)
                    .inspect_err(|_| tracing::error!("failed to notify caller"));
                // One pass per cleanly imported block, only when synced and
                // idle (no queued blocks): warm the child of the new head.
                if let (Some(handle), Some(header), true) = (&prewarmer, imported_header, is_ok)
                    && blockchain.is_synced()
                    && block_receiver.is_empty()
                {
                    handle.trigger(header);
                }
            }
        })
        .expect("Falied to spawn block_executor thread");
    let block_worker_channel = BlockWorkerChannel {
        sender: block_worker_channel,
        in_flight: Arc::default(),
        classifier_gate: AuthRpcClassifierGate::new(),
    };
    (block_worker_channel, executor)
}

/// Binds the JSON-RPC API listeners and returns them ready to serve.
///
/// This function only **binds** — nothing is served until the returned [`BoundRpc`] is
/// driven with [`BoundRpc::serve`]. Binding in the foreground lets a failure (e.g. a port
/// collision) surface as a typed [`RpcStartupError`] so callers can fail fast and abort
/// the node, instead of silently dropping already-bound listeners from a detached task.
///
/// Up to three endpoints are bound:
///
/// 1. **HTTP** (`http_addr`): Public JSON-RPC endpoint for standard Ethereum methods
///    (`eth_*`, `debug_*`, `net_*`, `admin_*`, `web3_*`, `txpool_*`).
///
/// 2. **WebSocket** (`ws`): Optional endpoint that serves the same methods as HTTP plus
///    the subscription methods `eth_subscribe` / `eth_unsubscribe` (`"newHeads"`,
///    `"newPendingTransactions"`, `"logs"` and `"syncing"`). Enabled by passing a [`WebSocketConfig`] containing
///    the listen address and the [`SubscriptionManager`] actor handle. When its address
///    equals `http_addr`, no separate listener is bound: both protocols share the HTTP
///    listener (`POST` → JSON-RPC, `GET` + `Upgrade` → WebSocket).
///
/// 3. **Auth RPC** (`authrpc_addr`): JWT-authenticated endpoint for Engine API methods
///    (`engine_*`) used by consensus clients. Never shares a listener with the public
///    endpoints — it alone carries the 128 MB engine body limit, under a shared budget of
///    `authrpc_max_inflight_body_size` bytes in flight (see [`authrpc_router`]).
///
/// # Arguments
///
/// * `cancel_token` - Node-wide cancellation token; captured by [`BoundRpc::serve`] for
///   graceful shutdown of the servers and their background tasks
/// * `http_addr` - Socket address for the HTTP server (e.g., `127.0.0.1:8545`)
/// * `ws` - Optional [`WebSocketConfig`] with the WS listen address and the
///   [`SubscriptionManager`] actor handle. `None` disables the WebSocket server.
/// * `authrpc_addr` - Socket address for authenticated Engine API (e.g., `127.0.0.1:8551`)
/// * `storage` - Database storage instance
/// * `blockchain` - Blockchain instance for block operations
/// * `jwt_secret` - JWT secret for Engine API authentication
/// * `shared_local_node` - Live-updated local node identity (public key, address, and ENR)
/// * `syncer` - Sync manager for block synchronization
/// * `peer_handler` - Handler for P2P peer operations
/// * `client_version` - Client version information for `web3_clientVersion` and `engine_getClientVersionV1`
/// * `log_filter_handler` - Optional handler for dynamic log level changes
/// * `gas_ceil` - Maximum gas limit for payload building
/// * `extra_data` - Extra data to include in mined blocks
/// * `allowed_namespaces` - Namespaces served on the public HTTP/WS endpoints
/// * `authrpc_max_inflight_body_size` - Request body bytes the Auth-RPC listener may hold
///   at once across all connections
///
/// # Errors
///
/// Returns [`RpcStartupError`] — naming the endpoint role, address, and the CLI flag to
/// change — if any listener fails to bind. Validating the configuration for duplicate or
/// wildcard-overlapping addresses is the caller's responsibility (the node CLI does so
/// before calling).
#[allow(clippy::too_many_arguments)]
pub async fn bind_api(
    cancel_token: CancellationToken,
    http_addr: SocketAddr,
    ws: Option<WebSocketConfig>,
    authrpc_addr: SocketAddr,
    storage: Store,
    blockchain: Arc<Blockchain>,
    jwt_secret: Bytes,
    shared_local_node: SharedLocalNode,
    syncer: SyncManager,
    peer_handler: PeerHandler,
    client_version: ClientVersion,
    log_filter_handler: Option<reload::Handle<EnvFilter, Registry>>,
    gas_ceil: u64,
    rpc_gas_cap: u64,
    extra_data: String,
    allowed_namespaces: HashSet<RpcNamespace>,
    log_query_limits: LogQueryLimits,
    authrpc_max_inflight_body_size: usize,
) -> Result<BoundRpc, RpcStartupError> {
    // TODO: Refactor how filters are handled,
    // filters are used by the filters endpoints (eth_newFilter, eth_getFilterChanges, ...etc)
    let active_filters = Arc::new(Mutex::new(HashMap::new()));
    // The node runs for the lifetime of the process, so the executor thread is
    // left detached; only test harnesses join it (see `test_utils::TestContext`).
    let (block_worker_channel, _executor) = start_block_executor(blockchain.clone());
    let authrpc_classifier_gate = block_worker_channel.classifier_gate().clone();
    let service_context = RpcApiContext {
        storage,
        blockchain,
        active_filters: active_filters.clone(),
        syncer: Some(Arc::new(syncer)),
        peer_handler: Some(peer_handler),
        node_data: NodeData {
            jwt_secret,
            shared_local_node,
            client_version,
            extra_data: extra_data.into(),
        },
        gas_tip_estimator: Arc::new(TokioMutex::new(GasTipEstimator::new())),
        log_filter_handler,
        gas_ceil,
        rpc_gas_cap,
        block_worker_channel,
        ws: ws.clone(),
        allowed_namespaces: Arc::new(allowed_namespaces),
        log_query_limits,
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
                    filter::clean_outdated_filters(filters.clone(), FILTER_DURATION);
                    tracing::debug!("Filter clean task complete");
                }
                _ = filter_cancel.cancelled() => break,
            }
        }
    });

    // Feed `eth_subscribe("newPendingTransactions")` from the mempool.
    if let Some(ws) = &ws {
        crate::subscription_manager::spawn_pending_transactions_feed(
            service_context
                .blockchain
                .mempool
                .subscribe_new_transactions(),
            ws.subscription_manager.clone(),
            cancel_token.clone(),
        );
        crate::subscription_manager::spawn_syncing_feed(
            &service_context,
            ws.subscription_manager.clone(),
            cancel_token.clone(),
        );
    }

    // All request headers allowed.
    // All methods allowed.
    // All origins allowed.
    // All headers exposed.
    let cors = CorsLayer::permissive();

    // Serve WebSocket on the HTTP listener when both resolve to the same address, matching
    // geth/reth/nethermind. Merging requires exact SocketAddr equality. Conflicting
    // configurations (duplicate or wildcard-overlapping addresses) are the caller's job to
    // validate up front — the node CLI does so before calling — and a genuine collision
    // still fails the corresponding bind below with a typed error.
    let merged = ws.as_ref().is_some_and(|w| w.addr == http_addr);

    // Root method-router: POST is JSON-RPC; when merged, a GET carrying the WebSocket
    // upgrade is routed to the WS handler on the same listener.
    let root = if merged {
        post(handle_http_request).get(ws_upgrade_handler)
    } else {
        post(handle_http_request)
    };
    let http_router = Router::new()
        .route("/debug/pprof/allocs", axum::routing::get(handle_get_heap))
        .route(
            "/debug/pprof/allocs/flamegraph",
            axum::routing::get(handle_get_heap_flamegraph),
        )
        .route("/", root)
        .layer(cors.clone())
        .with_state(service_context.clone());

    // Consensus-liveness channel: the sender lives in the Auth-RPC handler state (so it
    // drops when the servers stop); the receiver is handed to `serve` to spawn the monitor.
    let (timer_sender, timer_receiver) = tokio::sync::watch::channel(());
    let authrpc_router = authrpc_router(
        service_context.clone(),
        timer_sender,
        authrpc_max_inflight_body_size,
        AUTHRPC_BUDGET_WAIT_TIMEOUT,
        AUTHRPC_BODY_READ_TIMEOUT,
    );

    // Bind everything up front. The first failure aborts with an actionable error naming
    // the role, address, and flag; no listener is announced unless it actually bound.
    let http_listener = bind_listener(RpcRole::Http, http_addr).await?;
    if merged {
        info!("HTTP-RPC + WebSocket server listening on {http_addr}");
    } else {
        info!("HTTP-RPC server listening on {http_addr}");
    }

    let authrpc_listener = bind_listener(RpcRole::AuthRpc, authrpc_addr).await?;
    info!("Auth-RPC server listening on {authrpc_addr}");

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
        authrpc: (authrpc_listener, authrpc_router),
        ws: ws_bound,
        authrpc_classifier_gate,
        authrpc_done: CancellationToken::new(),
        consensus_receiver: timer_receiver,
        cancel_token,
    })
}

/// Largest request body the Auth-RPC listener accepts, the same as geth
/// (`engineAPIBodyLimit`) and reth's auth server. Public HTTP/WS endpoints keep axum's
/// default instead.
pub const AUTHRPC_MAX_BODY_SIZE: usize = 128 * 1024 * 1024;

/// Default for `--authrpc.max-inflight-body-size`: room for four maximum-size bodies at
/// once, far beyond what a consensus client has in flight.
pub const DEFAULT_AUTHRPC_MAX_INFLIGHT_BODY_SIZE: usize = 4 * AUTHRPC_MAX_BODY_SIZE;

/// Time an Auth-RPC request has to deliver its whole body once its headers are in, the
/// same as geth's `ReadTimeout`. Without it, a body that trickles in would hold its
/// budget reservation indefinitely.
pub(crate) const AUTHRPC_BODY_READ_TIMEOUT: Duration = Duration::from_secs(30);

/// Time an Auth-RPC request may wait for room in the body budget before it is refused
/// with a 503. It matches the engine API's longest per-call timeout, 8 s for
/// `engine_newPayload` and `engine_forkchoiceUpdated`: past it, the consensus client has
/// stopped waiting for the answer.
pub(crate) const AUTHRPC_BUDGET_WAIT_TIMEOUT: Duration = Duration::from_secs(8);

/// Builds the Auth-RPC router. Its layers run outermost first: the JWT check, then the
/// in-flight body budget, then the handler. A request without a valid token, or one whose
/// declared body size the budget cannot fit within `budget_wait_timeout`, is answered from
/// its headers alone, before its body is read; a chunked body is charged as it arrives.
/// The handler then gives the body `body_read_timeout` to arrive.
///
/// Every authenticated request pings `consensus_liveness`, which feeds the
/// "consensus client offline" warning.
pub(crate) fn authrpc_router(
    service_context: RpcApiContext,
    consensus_liveness: tokio::sync::watch::Sender<()>,
    max_inflight_body_size: usize,
    budget_wait_timeout: Duration,
    body_read_timeout: Duration,
) -> Router {
    let jwt_verifier =
        crate::authentication::JwtVerifier::new(&service_context.node_data.jwt_secret);
    let budget = BodyBudget::new(max_inflight_body_size, budget_wait_timeout);
    let max_body_size = budget.max_body_size;
    let handler = move |ctx, mut request: Request| async move {
        let body_permit = request.extensions_mut().remove::<BodyBudgetPermit>();
        let body = match timeout(body_read_timeout, String::from_request(request, &())).await {
            Ok(Ok(body)) => body,
            Ok(Err(rejection)) => {
                warn!("Rejected Auth-RPC request: {rejection}");
                return rejection.into_response();
            }
            Err(_) => {
                let error = RpcErr::InvalidRequest(format!(
                    "request body not received within {} seconds",
                    body_read_timeout.as_secs_f64()
                ));
                warn!("Rejected Auth-RPC request: {error}");
                return (StatusCode::REQUEST_TIMEOUT, Json(null_id_error(error))).into_response();
            }
        };
        let _ = consensus_liveness.send(());
        handle_authrpc_request(ctx, body, body_permit)
            .await
            .into_response()
    };
    Router::new()
        .route("/", post(handler))
        .with_state(service_context)
        // Bounds bodies without a `Content-Length` (chunked); declared sizes are checked
        // by the budget layer before any byte is read.
        .layer(DefaultBodyLimit::max(max_body_size))
        .layer(middleware::from_fn_with_state(budget, reserve_body_budget))
        .layer(middleware::from_fn_with_state(jwt_verifier, require_jwt))
}

/// Shared slot carrying the body-budget semaphore permit from [`reserve_body_budget`] into
/// [`handle_authrpc_request`]. If a detached `engine_newPayload` task keeps ownership of the
/// raw HTTP `body: String` as its cold-path backup, it takes the permit out of this slot so
/// the body remains charged against `--authrpc.max-inflight-body-size` even if the client
/// disconnects before execution finishes.
#[derive(Clone)]
pub(crate) struct BodyBudgetPermit(Arc<Mutex<Option<tokio::sync::OwnedSemaphorePermit>>>);

impl BodyBudgetPermit {
    fn take(&self) -> Option<tokio::sync::OwnedSemaphorePermit> {
        self.0.lock().ok().and_then(|mut slot| slot.take())
    }
}

/// Request body bytes the Auth-RPC listener may hold at once, across all connections.
#[derive(Clone)]
struct BodyBudget {
    available: Arc<Semaphore>,
    /// Per-request cap: [`AUTHRPC_MAX_BODY_SIZE`], or the whole budget when that is
    /// smaller, so a body that could never fit gets a 413 rather than a retryable 503.
    max_body_size: usize,
    /// How long a request may wait for others to release enough of the budget.
    wait_timeout: Duration,
}

impl BodyBudget {
    fn new(max_inflight_body_size: usize, wait_timeout: Duration) -> Self {
        Self {
            available: Arc::new(Semaphore::new(
                max_inflight_body_size.min(Semaphore::MAX_PERMITS),
            )),
            max_body_size: AUTHRPC_MAX_BODY_SIZE.min(max_inflight_body_size),
            wait_timeout,
        }
    }

    /// Charges `len` more bytes of a chunked body to `charge`, waiting up to the wait
    /// timeout for room. A body is charged at most the per-request cap: the body limit
    /// rejects it as soon as it grows past that.
    async fn charge_chunk(
        &self,
        charge: &Mutex<ChunkedCharge>,
        len: usize,
    ) -> Result<(), BoxError> {
        let charged = lock_charge(charge)
            .held
            .as_ref()
            .map_or(0, OwnedSemaphorePermit::num_permits);
        let bytes = len.min(self.max_body_size.saturating_sub(charged));
        // At most the per-request cap, which is far below `u32::MAX`.
        let permits = u32::try_from(bytes).unwrap_or(u32::MAX);
        let acquired = timeout(
            self.wait_timeout,
            self.available.clone().acquire_many_owned(permits),
        )
        .await;
        let mut charge = lock_charge(charge);
        let Ok(Ok(permit)) = acquired else {
            charge.ran_out = true;
            return Err(format!(
                "no room for {permits} more body bytes in the in-flight budget after waiting {} seconds. Raise --authrpc.max-inflight-body-size if this repeats",
                self.wait_timeout.as_secs_f64()
            )
            .into());
        };
        match &mut charge.held {
            Some(held) => held.merge(permit),
            None => charge.held = Some(permit),
        }
        Ok(())
    }
}

/// The part of the budget a chunked body has been charged so far. The body adds to it as
/// its chunks arrive, and [`charge_as_read`] holds it until the response is ready.
#[derive(Default)]
struct ChunkedCharge {
    held: Option<OwnedSemaphorePermit>,
    /// Set when a chunk found no room in the budget in time, which fails the body.
    ran_out: bool,
}

fn lock_charge(charge: &Mutex<ChunkedCharge>) -> MutexGuard<'_, ChunkedCharge> {
    charge.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The 503 for a request the budget had no room for within the wait timeout.
fn no_room_in_budget() -> Response {
    let error = RpcErr::Internal("too many request body bytes in flight, retry later".to_string());
    (StatusCode::SERVICE_UNAVAILABLE, Json(null_id_error(error))).into_response()
}

/// Reserves the request's body size from the budget before the body is read, and holds
/// the reservation until the response is ready, since the buffered body or the request
/// parsed from it is in memory until then. A body of unknown length (chunked) is charged
/// as it is read instead, see [`charge_as_read`]. Rejects with 413 when the size exceeds
/// the cap, and with 503 when the budget has no room for it within the wait timeout, both
/// carrying a JSON-RPC error.
async fn reserve_body_budget(
    State(budget): State<BodyBudget>,
    request: Request,
    next: Next,
) -> Response {
    // The size hint follows hyper's framing rather than the raw header: exact for a body
    // delimited by `Content-Length`, absent for a chunked one.
    let Some(size) = request.body().size_hint().exact() else {
        return charge_as_read(budget, request, next).await;
    };
    let reserved = usize::try_from(size).unwrap_or(usize::MAX);
    // Permits are counted in `u32`; the per-request cap is far below `u32::MAX`, so a size
    // that does not convert is over the cap anyway.
    let permits = match u32::try_from(reserved) {
        Ok(permits) if reserved <= budget.max_body_size => permits,
        _ => {
            let error = RpcErr::InvalidRequest(format!(
                "request body exceeds the {} byte limit",
                budget.max_body_size
            ));
            warn!("Rejected Auth-RPC request of {reserved} body bytes: {error}");
            return (StatusCode::PAYLOAD_TOO_LARGE, Json(null_id_error(error))).into_response();
        }
    };
    let mut request = request;
    // Fast path: acquire immediately without registering a Tokio timer-wheel entry when
    // permits are already available (99.99% of Auth-RPC calls).
    let reservation = match budget.available.clone().try_acquire_many_owned(permits) {
        Ok(permit) => permit,
        Err(_) => {
            let reservation = timeout(
                budget.wait_timeout,
                budget.available.clone().acquire_many_owned(permits),
            )
            .await;
            let Ok(Ok(permit)) = reservation else {
                warn!(
                    "Rejected Auth-RPC request: no room for {permits} body bytes in the in-flight budget after waiting {} seconds. Raise --authrpc.max-inflight-body-size if this repeats",
                    budget.wait_timeout.as_secs_f64()
                );
                return no_room_in_budget();
            };
            permit
        }
    };
    let permit_slot = BodyBudgetPermit(Arc::new(Mutex::new(Some(reservation))));
    request.extensions_mut().insert(permit_slot.clone());
    let response = next.run(request).await;
    drop(permit_slot);
    response
}

/// Runs a request whose body has no declared length (chunked). Reserving the per-request
/// cap for it up front would let a few such requests hold the whole budget with only a
/// few bytes each, and keep every request queued behind them waiting, so each chunk is
/// charged as it arrives instead. A chunk that finds no room within the wait timeout
/// fails the body, and the request gets the same 503 as one refused up front.
async fn charge_as_read(budget: BodyBudget, request: Request, next: Next) -> Response {
    let charge = Arc::new(Mutex::new(ChunkedCharge::default()));
    let body_charge = charge.clone();
    let request = request.map(|body| {
        Body::from_stream(body.into_data_stream().then(move |chunk| {
            let (budget, charge) = (budget.clone(), body_charge.clone());
            async move {
                let chunk = chunk?;
                budget.charge_chunk(&charge, chunk.len()).await?;
                Ok::<_, BoxError>(chunk)
            }
        }))
    });
    let response = next.run(request).await;
    // The handler already logged the failed body read, with the reason.
    if lock_charge(&charge).ran_out {
        return no_room_in_budget();
    }
    response
}

/// RPC listeners bound and ready to serve. Produced by [`bind_api`] and consumed by
/// [`BoundRpc::serve`]. Splitting bind from serve lets a bind failure be surfaced and fail
/// fast in the foreground, before any server task is spawned.
pub struct BoundRpc {
    http: (TcpListener, Router),
    authrpc: (TcpListener, Router),
    /// Present only when WebSocket runs on its own listener (i.e. not merged onto HTTP).
    ws: Option<(TcpListener, Router)>,
    /// Gates and tracks detached `engine_newPayload` classification tasks so Auth-RPC
    /// shutdown drains them instead of cancelling bad-block/sync side effects.
    authrpc_classifier_gate: AuthRpcClassifierGate,
    /// Cancelled as soon as Auth-RPC has finished draining connections, handlers,
    /// classifiers, and runtime teardown — independent of public HTTP/WS server shutdown.
    authrpc_done: CancellationToken,
    /// Receiver for the consensus-liveness monitor; its sender lives in the Auth-RPC
    /// handler state and drops when the servers stop.
    consensus_receiver: tokio::sync::watch::Receiver<()>,
    /// Observed by graceful shutdown and the background tasks so a node-wide cancellation
    /// (Ctrl+C or a fatal subsystem) tears the RPC servers down cleanly.
    cancel_token: CancellationToken,
}

impl BoundRpc {
    /// Returns a token cancelled once the Auth-RPC server has finished draining
    /// connections, handlers, detached payload classifiers, and dedicated runtime
    /// teardown — independent of public HTTP/WS connections.
    pub fn authrpc_done(&self) -> CancellationToken {
        self.authrpc_done.clone()
    }

    /// Serves every bound listener until graceful shutdown, returning the first serve
    /// error so the caller can treat a runtime serve failure as fatal.
    pub async fn serve(self) -> Result<(), RpcErr> {
        // Warn when the consensus layer goes silent; stop cleanly (no busy-loop) once the
        // Auth-RPC handler's sender drops at shutdown.
        let cancel_token = self.cancel_token;
        let mut timer_receiver = self.consensus_receiver;
        let consensus_cancel = cancel_token.clone();
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    result = timeout(Duration::from_secs(30), timer_receiver.changed()) => {
                        match result {
                            Err(_elapsed) => {
                                warn!(
                                    "No messages from the consensus layer. Is the consensus client running?"
                                );
                            }
                            Ok(Ok(())) => {}
                            Ok(Err(_)) => break,
                        }
                    }
                    _ = consensus_cancel.cancelled() => break,
                }
            }
        });

        let (http_listener, http_router) = self.http;
        let http_server = axum::serve(http_listener, http_router)
            .with_graceful_shutdown(shutdown_signal(cancel_token.clone()))
            .into_future();

        let (authrpc_listener, authrpc_router) = self.authrpc;
        let authrpc_done = self.authrpc_done;
        let authrpc_classifier_gate = self.authrpc_classifier_gate;
        let authrpc_cancel = cancel_token.clone();
        let authrpc_server = async move {
            let _done_guard = authrpc_done.drop_guard();
            serve_authrpc_isolated(
                authrpc_listener,
                authrpc_router,
                authrpc_cancel,
                authrpc_classifier_gate,
            )
            .await
        };

        if let Some((ws_listener, ws_router)) = self.ws {
            let ws_server = axum::serve(ws_listener, ws_router)
                .with_graceful_shutdown(shutdown_signal(cancel_token.clone()))
                .into_future();
            tokio::try_join!(authrpc_server, http_server, ws_server)
                .map_err(|e| RpcErr::Internal(e.to_string()))?;
        } else {
            tokio::try_join!(authrpc_server, http_server)
                .map_err(|e| RpcErr::Internal(e.to_string()))?;
        }
        Ok(())
    }
}

/// Worker count for the dedicated Auth-RPC Tokio runtime. Engine API traffic is low-QPS
/// (`engine_getBlobs`, `engine_newPayload`, `engine_forkchoiceUpdated`) and delegates block
/// execution to `block_executor`, so two workers give full concurrency between concurrent
/// `getBlobs` and `newPayload` calls while isolating Auth-RPC from P2P and public RPC load.
const AUTHRPC_RUNTIME_WORKERS: usize = 2;

/// Maximum time `axum::serve` on Auth-RPC may spend draining open HTTP connections after
/// shutdown is signalled before cancelling remaining handlers and forcing teardown.
const AUTHRPC_DRAIN_TIMEOUT: Duration = Duration::from_secs(5);

/// Grace period after cancelling in-flight Auth-RPC handlers on drain timeout to confirm
/// handler futures have dropped before closing the classifier gate.
const AUTHRPC_HANDLER_CANCEL_GRACE: Duration = Duration::from_secs(1);

/// Maximum time Auth-RPC waits for detached `engine_newPayload` classification tasks to
/// finish after HTTP connections have drained.
const AUTHRPC_CLASSIFIER_DRAIN_TIMEOUT: Duration = Duration::from_secs(10);

/// Maximum extra time Auth-RPC shutdown waits, after cancelling classifier tasks, for the
/// ones holding an admitted store write (which ignore cancellation) to land before the
/// node runs its final database flush.
const AUTHRPC_ADMITTED_WRITE_DRAIN_TIMEOUT: Duration = Duration::from_secs(15);

/// Maximum time the dedicated Auth-RPC runtime waits for in-flight blocking tasks during
/// shutdown after `axum::serve` and classifier tasks finish draining.
const AUTHRPC_RUNTIME_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(5);

/// Upper bound on total Auth-RPC shutdown time (connection drain + handler cancel grace +
/// classifier drain + classifier cancel grace + admitted write drain + runtime blocking
/// shutdown + margin). Used
/// by node shutdown so the database is not flushed/closed while Auth-RPC classifiers or
/// handlers are still running.
pub const AUTHRPC_MAX_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(
    AUTHRPC_DRAIN_TIMEOUT.as_secs()
        + AUTHRPC_HANDLER_CANCEL_GRACE.as_secs()
        + AUTHRPC_CLASSIFIER_DRAIN_TIMEOUT.as_secs()
        + AUTHRPC_HANDLER_CANCEL_GRACE.as_secs()
        + AUTHRPC_ADMITTED_WRITE_DRAIN_TIMEOUT.as_secs()
        + AUTHRPC_RUNTIME_SHUTDOWN_TIMEOUT.as_secs()
        + 1,
);

/// Startup handshake result from the dedicated Auth-RPC runtime OS thread.
enum AuthRpcStartup {
    /// Dedicated runtime started and registered the TCP listener cleanly.
    Ready,
    /// Runtime build failed or panicked while `(std_listener, authrpc_router)` is still
    /// available in the shared payload slot for fallback onto the shared Tokio runtime.
    Fallback(String),
    /// Listener registration failed after taking ownership of `std_listener`; surface the
    /// underlying `io::Error` directly.
    Fatal(std::io::Error),
}

/// Aborts a spawned helper task when dropped so early returns or future cancellation never
/// leave detached tasks behind.
struct AbortOnDrop(tokio::task::JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

async fn serve_axum_with_bounded_drain(
    listener: TcpListener,
    router: Router,
    shutdown: CancellationToken,
    drain_timeout: Duration,
    label: &str,
) -> Result<(), std::io::Error> {
    let force_cancel = CancellationToken::new();
    let active_requests = TaskTracker::new();
    let layer_cancel = force_cancel.clone();
    let layer_requests = active_requests.clone();
    // Wrap the router so that if graceful draining hits `drain_timeout`, cancelling
    // `force_cancel` immediately aborts every active request handler (including on the
    // shared-runtime fallback) and prevents any late keep-alive request from reaching
    // `next.run(req)` or writing to the store after shutdown returns.
    let router = router.layer(middleware::from_fn(move |req: Request, next: Next| {
        let cancel = layer_cancel.clone();
        let requests = layer_requests.clone();
        async move {
            // Acquire the request token *before* checking `cancel` so shutdown's
            // `cancel() -> close() -> wait()` ordering guarantees no handler can enter
            // `next.run(req)` after `active_requests.wait()` returns.
            let _req_token = requests.token();
            if cancel.is_cancelled() {
                return StatusCode::SERVICE_UNAVAILABLE.into_response();
            }
            tokio::select! {
                biased;
                () = cancel.cancelled() => StatusCode::SERVICE_UNAVAILABLE.into_response(),
                resp = next.run(req) => resp,
            }
        }
    }));

    let drain_shutdown = shutdown.clone();
    let serve_fut = axum::serve(listener, router)
        .with_graceful_shutdown(shutdown.cancelled_owned())
        .into_future();
    let drain_deadline = async move {
        drain_shutdown.cancelled().await;
        tokio::time::sleep(drain_timeout).await;
    };
    let serve_res = tokio::select! {
        res = serve_fut => res,
        () = drain_deadline => {
            warn!(
                timeout_secs = drain_timeout.as_secs(),
                "{label} did not finish draining connections before deadline; cancelling remaining handlers"
            );
            Ok(())
        }
    };
    force_cancel.cancel();
    active_requests.close();
    if timeout(AUTHRPC_HANDLER_CANCEL_GRACE, active_requests.wait())
        .await
        .is_err()
    {
        warn!(
            remaining = active_requests.len(),
            "{label} still had active request handlers after cancel grace period"
        );
    }
    serve_res
}

async fn serve_authrpc_fallback(
    std_listener: std::net::TcpListener,
    authrpc_router: Router,
    cancel_token: CancellationToken,
    classifier_gate: AuthRpcClassifierGate,
    drain_timeout: Duration,
    classifier_drain_timeouts: ClassifierDrainTimeouts,
) -> Result<(), std::io::Error> {
    let listener = TcpListener::from_std(std_listener)?;
    let fallback_shutdown = CancellationToken::new();
    let _shutdown_guard = fallback_shutdown.clone().drop_guard();
    let signal_shutdown = fallback_shutdown.clone();
    let _signal_forwarder = AbortOnDrop(tokio::spawn(async move {
        shutdown_signal(cancel_token).await;
        signal_shutdown.cancel();
    }));
    let res = serve_axum_with_bounded_drain(
        listener,
        authrpc_router,
        fallback_shutdown,
        drain_timeout,
        "Auth-RPC fallback server",
    )
    .await;
    classifier_gate
        .close_and_drain(classifier_drain_timeouts)
        .await;
    res
}

/// Serves Auth-RPC on its own dedicated Tokio runtime and OS epoll IO driver so P2P gossip,
/// public HTTP/WS RPC, or Tokio LIFO-slot scheduling on the main runtime can never stall
/// `engine_newPayload` or `engine_getBlobs`.
///
/// Falls back cleanly to serving on the current Tokio runtime if spawning the dedicated
/// runtime thread or building its Tokio runtime fails or panics.
async fn serve_authrpc_isolated(
    authrpc_listener: TcpListener,
    authrpc_router: Router,
    cancel_token: CancellationToken,
    classifier_gate: AuthRpcClassifierGate,
) -> Result<(), std::io::Error> {
    serve_authrpc_isolated_with_timeouts(
        authrpc_listener,
        authrpc_router,
        cancel_token,
        classifier_gate,
        AUTHRPC_DRAIN_TIMEOUT,
        ClassifierDrainTimeouts::DEFAULT,
        AUTHRPC_RUNTIME_SHUTDOWN_TIMEOUT,
    )
    .await
}

async fn serve_authrpc_isolated_with_timeouts(
    authrpc_listener: TcpListener,
    authrpc_router: Router,
    cancel_token: CancellationToken,
    classifier_gate: AuthRpcClassifierGate,
    drain_timeout: Duration,
    classifier_drain_timeouts: ClassifierDrainTimeouts,
    runtime_shutdown_timeout: Duration,
) -> Result<(), std::io::Error> {
    let std_listener = authrpc_listener.into_std()?;
    std_listener.set_nonblocking(true)?;

    let authrpc_shutdown = CancellationToken::new();
    let _shutdown_guard = authrpc_shutdown.clone().drop_guard();

    let payload = Arc::new(Mutex::new(Some((std_listener, authrpc_router))));
    let thread_payload = Arc::clone(&payload);
    let thread_shutdown = authrpc_shutdown.clone();
    let thread_classifiers = classifier_gate.clone();
    let (startup_tx, startup_rx) = tokio::sync::oneshot::channel::<AuthRpcStartup>();
    let (result_tx, result_rx) = tokio::sync::oneshot::channel::<Result<(), std::io::Error>>();

    let spawn_res = std::thread::Builder::new()
        .name("authrpc-runtime".to_string())
        .spawn(move || {
            // Tokio's multi-thread Builder::build() can panic if the OS refuses worker
            // thread creation; catch that so the caller can recover `payload` and fall
            // back to the shared Tokio runtime.
            let rt = match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                tokio::runtime::Builder::new_multi_thread()
                    .worker_threads(AUTHRPC_RUNTIME_WORKERS)
                    .thread_name("authrpc-worker")
                    .enable_all()
                    .build()
            })) {
                Ok(Ok(rt)) => rt,
                Ok(Err(err)) => {
                    let _ = startup_tx.send(AuthRpcStartup::Fallback(err.to_string()));
                    return;
                }
                Err(panic_payload) => {
                    let reason = panic_payload
                        .downcast_ref::<&str>()
                        .copied()
                        .or_else(|| panic_payload.downcast_ref::<String>().map(String::as_str))
                        .unwrap_or("runtime builder panicked");
                    let _ = startup_tx.send(AuthRpcStartup::Fallback(reason.to_string()));
                    return;
                }
            };

            let taken = thread_payload
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .take();
            let Some((std_listener, authrpc_router)) = taken else {
                let _ = startup_tx.send(AuthRpcStartup::Fatal(std::io::Error::other(
                    "Auth-RPC listener missing during runtime startup",
                )));
                rt.shutdown_timeout(runtime_shutdown_timeout);
                return;
            };

            let serve_result = rt.block_on(async move {
                let listener = match TcpListener::from_std(std_listener) {
                    Ok(listener) => listener,
                    Err(err) => {
                        let _ = startup_tx.send(AuthRpcStartup::Fatal(err));
                        return Ok(());
                    }
                };
                let _ = startup_tx.send(AuthRpcStartup::Ready);

                // Bound connection draining inside the dedicated runtime so a stalled
                // client (or a dropped outer serving future) cannot keep this OS thread
                // alive indefinitely.
                let serve_res = serve_axum_with_bounded_drain(
                    listener,
                    authrpc_router,
                    thread_shutdown,
                    drain_timeout,
                    "Dedicated Auth-RPC server",
                )
                .await;
                // Atomically close new classifier admission and drain all in-flight
                // `engine_newPayload` classifier tasks before tearing down the runtime so
                // bad-block recording and sync triggers complete cleanly.
                thread_classifiers
                    .close_and_drain(classifier_drain_timeouts)
                    .await;
                serve_res
            });
            // Shut down the dedicated runtime on this non-Tokio OS thread *before*
            // signalling completion (dropping a Tokio runtime on another runtime's worker
            // thread panics, and signalling after shutdown avoids needing `spawn_blocking`
            // to join the OS thread under thread exhaustion).
            rt.shutdown_timeout(runtime_shutdown_timeout);
            let _ = result_tx.send(serve_result);
        });

    match spawn_res {
        Ok(handle) => match startup_rx.await {
            Ok(AuthRpcStartup::Ready) => {
                // Keep the handle alive until completion; dropping it after `result_rx`
                // resolves avoids spawning a blocking join thread under OS thread limits
                // while `rt.shutdown_timeout` has already completed before `result_tx.send`.
                let _thread_handle = handle;
                // Forward main-runtime shutdown (Ctrl+C or cancel_token) into the
                // dedicated Auth-RPC runtime so only the main runtime registers
                // process-wide Ctrl+C handlers.
                let signal_shutdown = authrpc_shutdown.clone();
                let _signal_forwarder = AbortOnDrop(tokio::spawn(async move {
                    shutdown_signal(cancel_token).await;
                    signal_shutdown.cancel();
                }));

                match result_rx.await {
                    Ok(res) => res,
                    Err(_) => Err(std::io::Error::other(
                        "Auth-RPC runtime thread exited unexpectedly",
                    )),
                }
            }
            Ok(AuthRpcStartup::Fatal(err)) => {
                drop(handle);
                Err(err)
            }
            Ok(AuthRpcStartup::Fallback(reason)) => {
                // Do not call `spawn_blocking(handle.join)` here: if the OS refused thread
                // creation during runtime build, spawning a blocking join thread on the
                // main runtime could itself panic under thread exhaustion. The startup
                // thread returns immediately after sending `Fallback`.
                drop(handle);
                warn!(
                    "Failed to build dedicated Auth-RPC runtime ({reason}); falling back to shared Tokio runtime"
                );
                let (std_listener, authrpc_router) = payload
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .take()
                    .ok_or_else(|| {
                        std::io::Error::other("Auth-RPC listener unavailable for fallback")
                    })?;
                serve_authrpc_fallback(
                    std_listener,
                    authrpc_router,
                    cancel_token,
                    classifier_gate,
                    drain_timeout,
                    classifier_drain_timeouts,
                )
                .await
            }
            Err(_) => {
                drop(handle);
                let fallback = payload.lock().unwrap_or_else(|e| e.into_inner()).take();
                if let Some((std_listener, authrpc_router)) = fallback {
                    warn!(
                        "Dedicated Auth-RPC runtime thread exited before taking listener; falling back to shared Tokio runtime"
                    );
                    return serve_authrpc_fallback(
                        std_listener,
                        authrpc_router,
                        cancel_token,
                        classifier_gate,
                        drain_timeout,
                        classifier_drain_timeouts,
                    )
                    .await;
                }
                Err(std::io::Error::other(
                    "Auth-RPC runtime thread exited before startup completed",
                ))
            }
        },
        Err(err) => {
            warn!(
                "Failed to spawn dedicated Auth-RPC runtime thread ({err}); falling back to shared Tokio runtime"
            );
            let (std_listener, authrpc_router) = payload
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .take()
                .ok_or_else(|| {
                    std::io::Error::other("Auth-RPC listener unavailable for fallback")
                })?;
            serve_authrpc_fallback(
                std_listener,
                authrpc_router,
                cancel_token,
                classifier_gate,
                drain_timeout,
                classifier_drain_timeouts,
            )
            .await
        }
    }
}

/// Binds and serves the RPC API until shutdown. Compatibility wrapper over [`bind_api`] +
/// [`BoundRpc::serve`] for embedders; the node itself uses `bind_api` directly so a bind
/// failure fails fast in the foreground. Log queries get [`LogQueryLimits::default`].
///
/// # Shutdown
///
/// The servers shut down when `cancel_token` is cancelled or on SIGINT (Ctrl+C); see
/// [`shutdown_signal`]. `bind_api` gives finer control (typed bind errors, deferred serve).
#[allow(clippy::too_many_arguments)]
pub async fn start_api(
    http_addr: SocketAddr,
    ws: Option<WebSocketConfig>,
    authrpc_addr: SocketAddr,
    storage: Store,
    blockchain: Arc<Blockchain>,
    jwt_secret: Bytes,
    shared_local_node: SharedLocalNode,
    syncer: SyncManager,
    peer_handler: PeerHandler,
    client_version: ClientVersion,
    log_filter_handler: Option<reload::Handle<EnvFilter, Registry>>,
    gas_ceil: u64,
    rpc_gas_cap: u64,
    extra_data: String,
    allowed_namespaces: HashSet<RpcNamespace>,
    authrpc_max_inflight_body_size: usize,
    cancel_token: CancellationToken,
) -> Result<(), RpcErr> {
    bind_api(
        cancel_token,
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
        log_filter_handler,
        gas_ceil,
        rpc_gas_cap,
        extra_data,
        allowed_namespaces,
        LogQueryLimits::default(),
        authrpc_max_inflight_body_size,
    )
    .await?
    .serve()
    .await
}

/// Role of an RPC listener, used to produce actionable startup diagnostics.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RpcRole {
    Http,
    Ws,
    AuthRpc,
}

impl std::fmt::Display for RpcRole {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            RpcRole::Http => "HTTP-RPC server",
            RpcRole::Ws => "WebSocket server",
            RpcRole::AuthRpc => "Auth-RPC server",
        })
    }
}

impl RpcRole {
    /// CLI flags an operator can change to resolve a bind conflict for this role.
    pub fn flags(&self) -> &'static str {
        match self {
            RpcRole::Http => "--http.port (or --http.addr)",
            RpcRole::Ws => "--ws.port (or --ws.addr)",
            RpcRole::AuthRpc => "--authrpc.port (or --authrpc.addr)",
        }
    }
}

/// A fatal error binding an RPC listener at startup. Deliberately distinct from [`RpcErr`]:
/// startup/bind failures are process-level and must not be rendered through the per-request
/// JSON-RPC error machinery, nor leak an `io::Error` into a JSON-RPC response.
#[derive(Debug, thiserror::Error)]
#[error("failed to bind {role} to {addr}: {source}. {hint}")]
pub struct RpcStartupError {
    pub role: RpcRole,
    pub addr: SocketAddr,
    #[source]
    pub source: std::io::Error,
    pub hint: String,
}

impl From<RpcStartupError> for RpcErr {
    fn from(err: RpcStartupError) -> Self {
        // Only used by the `start_api` compatibility wrapper; the fail-fast path keeps the
        // typed `RpcStartupError` all the way to the top-level handler.
        RpcErr::Internal(err.to_string())
    }
}

/// Binds a TCP listener for the given role, mapping any failure to an actionable
/// [`RpcStartupError`] that names the role, the address, and the flag to change.
pub async fn bind_listener(
    role: RpcRole,
    addr: SocketAddr,
) -> Result<TcpListener, RpcStartupError> {
    TcpListener::bind(addr)
        .await
        .map_err(|source| RpcStartupError {
            role,
            addr,
            source,
            hint: format!("Change {} to a free port.", role.flags()),
        })
}

/// WebSocket upgrade handler. Shared by the merged HTTP listener (as the `GET` route) and
/// the standalone WebSocket listener. A `GET` without a valid upgrade is rejected by
/// [`WebSocketUpgrade`] with a 4xx status (`400` for missing/invalid upgrade headers).
async fn ws_upgrade_handler(
    ws: WebSocketUpgrade,
    State(ctx): State<RpcApiContext>,
) -> axum::response::Response {
    ws.on_upgrade(|mut socket| async move {
        handle_websocket(&mut socket, &ctx, |req| {
            let c = ctx.clone();
            async move { map_http_requests(&req, c).await }
        })
        .await;
    })
}

/// Graceful-shutdown future for the RPC servers: completes on SIGINT (Ctrl+C) or when
/// `cancel_token` is cancelled.
///
/// `server_shutdown` cancels the token on both SIGINT and SIGTERM, so keying on the token
/// (not just Ctrl+C) is what makes the servers — the Engine API in particular — stop
/// accepting requests on SIGTERM (e.g. `docker stop`) before the store is flushed, and lets
/// a fatal subsystem abort the node.
pub async fn shutdown_signal(cancel_token: CancellationToken) {
    tokio::select! {
        result = tokio::signal::ctrl_c() => {
            if let Err(error) = result {
                // Installing the Ctrl+C handler failed (rare). Do NOT panic here: a panic
                // in a spawned server task could be misread as a serve failure. Fall back
                // to cancellation-driven shutdown only. The select! has already resolved
                // (its cancelled() arm was dropped), so await the token again here rather
                // than park on a pending future.
                warn!(
                    "Failed to install Ctrl+C handler: {error}; relying on the cancellation token"
                );
                cancel_token.cancelled().await;
            }
        }
        _ = cancel_token.cancelled() => {}
    }
}

/// Maximum number of requests accepted in a single JSON-RPC batch on either
/// the public HTTP port or the engine auth port. Matches geth's
/// `--engine.batchitemlimit` default. Larger batches are rejected up front
/// with `-32600 InvalidRequest` before any per-request work runs.
const MAX_BATCH_SIZE: usize = 1000;

/// JSON-RPC 2.0 §5.1: when the request body is not a valid Request object the
/// response id MUST be null. Build these transport-level errors directly so we
/// don't have to encode "no id" through `RpcRequestId`.
fn null_id_error(err: RpcErr) -> Value {
    let meta: RpcErrorMetadata = err.into();
    serde_json::json!({
        "jsonrpc": "2.0",
        "id": Value::Null,
        "error": meta,
    })
}

/// Validate a batch envelope. Returns `Some(error_value)` for empty or
/// oversize batches (short-circuits dispatch), `None` if the request is
/// ok to process. Every consumer of a parsed [`RpcRequestWrapper`] must call
/// this: an oversize batch is parsed only up to `MAX_BATCH_SIZE + 1` requests.
pub fn validate_batch(wrapper: &RpcRequestWrapper) -> Option<Value> {
    let RpcRequestWrapper::Multiple(requests) = wrapper else {
        return None;
    };
    if requests.is_empty() {
        return Some(null_id_error(RpcErr::InvalidRequest(
            "empty batch is not a valid Request".to_string(),
        )));
    }
    if requests.len() > MAX_BATCH_SIZE {
        return Some(null_id_error(RpcErr::InvalidRequest(format!(
            "batch too large: more than {MAX_BATCH_SIZE} requests"
        ))));
    }
    batch_proof_keys_error(requests).map(null_id_error)
}

/// The error for a batch whose `eth_getProof` calls ask for more storage keys in total
/// than one call may. Each call is held to the cap on its own, but a batch runs every
/// call and keeps every response, so without this one batch of individually valid calls
/// could still ask for hundreds of thousands of proofs. A call over the cap on its own
/// is left out of the total: its parser refuses it with -32602 and its own id before
/// any trie work, so it costs the batch nothing.
fn batch_proof_keys_error(requests: &[RpcRequest]) -> Option<RpcErr> {
    let keys = requests
        .iter()
        .map(eth::account::proof_storage_key_count)
        .filter(|&keys| keys <= eth::account::MAX_PROOF_STORAGE_KEYS)
        .fold(0usize, usize::saturating_add);
    (keys > eth::account::MAX_PROOF_STORAGE_KEYS).then(|| {
        RpcErr::LimitExceeded(format!(
            "too many eth_getProof storage keys in one batch (max {} in total)",
            eth::account::MAX_PROOF_STORAGE_KEYS
        ))
    })
}

pub(crate) async fn handle_http_request(
    State(service_context): State<RpcApiContext>,
    body: String,
) -> Result<Json<Value>, StatusCode> {
    let wrapper: RpcRequestWrapper = match serde_json::from_str(&body) {
        Ok(w) => w,
        Err(_) => {
            return Ok(Json(
                rpc_response(
                    RpcRequestId::String("".to_string()),
                    Err(RpcErr::ServerError("Invalid request body".to_string())),
                )
                .map_err(|_| StatusCode::BAD_REQUEST)?,
            ));
        }
    };

    if let Some(err) = validate_batch(&wrapper) {
        return Ok(Json(err));
    }

    let res = match wrapper {
        RpcRequestWrapper::Single(request) => {
            let res = map_http_requests(&request, service_context).await;
            rpc_response(request.id, res).map_err(|_| StatusCode::BAD_REQUEST)?
        }
        RpcRequestWrapper::Multiple(requests) => {
            let mut responses = Vec::with_capacity(requests.len());
            for req in requests {
                let res = map_http_requests(&req, service_context.clone()).await;
                responses.push(rpc_response(req.id, res).map_err(|_| StatusCode::BAD_REQUEST)?);
            }
            serde_json::to_value(responses).map_err(|_| StatusCode::BAD_REQUEST)?
        }
    };
    Ok(Json(res))
}

/// Serves an Auth-RPC request. The JWT check and the body budget run before this as
/// router layers (see [`authrpc_router`]), so only authenticated requests that fit the
/// budget get their body read and parsed. Crate-private so it can only be served behind
/// those layers.
pub(crate) async fn handle_authrpc_request(
    State(service_context): State<RpcApiContext>,
    body: String,
    body_permit: Option<BodyBudgetPermit>,
) -> Result<Response, StatusCode> {
    enum AuthDispatch {
        NewPayload {
            id: RpcRequestId,
            method: &'static str,
            is_v4: bool,
            param_ranges: Option<Vec<std::ops::Range<usize>>>,
            detached_permit: tokio::sync::OwnedSemaphorePermit,
        },
        Single(RpcRequest),
        Multiple(Vec<RpcRequest>),
    }

    let dispatch = {
        let wrapper: BorrowedRpcRequestWrapper<'_> = match serde_json::from_str(&body) {
            Ok(w) => w,
            Err(_) => {
                return Ok(Json(null_id_error(RpcErr::InvalidRequest(
                    "could not parse JSON-RPC request body".to_string(),
                )))
                .into_response());
            }
        };
        match wrapper {
            BorrowedRpcRequestWrapper::Single(req) => {
                if let Some((method, is_v4)) = match req.method.as_ref() {
                    "engine_newPayloadV3" => Some(("engine_newPayloadV3", false)),
                    "engine_newPayloadV4" => Some(("engine_newPayloadV4", true)),
                    _ => None,
                } {
                    let param_ranges = match &req.params {
                        None => Some(None),
                        Some(params) => params
                            .iter()
                            .map(|raw| slice_range_in_body(&body, raw.get()))
                            .collect::<Option<Vec<_>>>()
                            .map(Some),
                    };
                    if let (Some(param_ranges), Some(detached_permit)) = (
                        param_ranges,
                        body_permit.as_ref().and_then(BodyBudgetPermit::take),
                    ) {
                        AuthDispatch::NewPayload {
                            id: req.id,
                            method,
                            is_v4,
                            param_ranges,
                            detached_permit,
                        }
                    } else {
                        AuthDispatch::Single(req.into_owned())
                    }
                } else {
                    AuthDispatch::Single(req.into_owned())
                }
            }
            BorrowedRpcRequestWrapper::Multiple(requests) => AuthDispatch::Multiple(requests),
        }
    };

    if let AuthDispatch::NewPayload {
        id,
        method,
        is_v4,
        param_ranges,
        detached_permit,
    } = dispatch
    {
        let raw_res = record_async_duration(
            "engine",
            method,
            Box::pin(crate::engine::payload::handle_new_payload_v3_v4_raw_json(
                id.clone(),
                is_v4,
                body,
                param_ranges,
                detached_permit,
                service_context,
            )),
        )
        .await;
        let outcome = match &raw_res {
            Ok(_) => RpcOutcome::Success,
            Err(err) => RpcOutcome::Error(get_error_kind(err)),
        };
        record_rpc_outcome("engine", method, outcome);
        return match raw_res {
            Ok(json_bytes) => Ok((
                StatusCode::OK,
                [(axum::http::header::CONTENT_TYPE, "application/json")],
                json_bytes,
            )
                .into_response()),
            Err(err) => Ok(
                Json(rpc_response(id, Err(err)).map_err(|_| StatusCode::BAD_REQUEST)?)
                    .into_response(),
            ),
        };
    }

    // All non-newPayload paths own their parsed params, so release the raw HTTP body now.
    drop(body);

    let wrapper = match dispatch {
        AuthDispatch::Single(req) => RpcRequestWrapper::Single(req),
        AuthDispatch::Multiple(requests) => RpcRequestWrapper::Multiple(requests),
        AuthDispatch::NewPayload { .. } => unreachable!(),
    };

    // Reject empty / oversize batches before any dispatch work.
    if let Some(err) = validate_batch(&wrapper) {
        return Ok(Json(err).into_response());
    }

    let res = match wrapper {
        RpcRequestWrapper::Single(req) => {
            if matches!(
                req.method.as_str(),
                "engine_getBlobsV1" | "engine_getBlobsV2" | "engine_getBlobsV3"
            ) && let Some(raw_res) = record_async_duration(
                "engine",
                req.method.as_str(),
                Box::pin(async {
                    crate::engine::blobs::try_handle_get_blobs_raw_json(&req, &service_context)
                }),
            )
            .await
            {
                let outcome = match &raw_res {
                    Ok(_) => RpcOutcome::Success,
                    Err(err) => RpcOutcome::Error(get_error_kind(err)),
                };
                record_rpc_outcome("engine", req.method.as_str(), outcome);
                return match raw_res {
                    Ok(json_bytes) => Ok((
                        StatusCode::OK,
                        [(axum::http::header::CONTENT_TYPE, "application/json")],
                        json_bytes,
                    )
                        .into_response()),
                    Err(err) => Ok(Json(
                        rpc_response(req.id, Err(err)).map_err(|_| StatusCode::BAD_REQUEST)?,
                    )
                    .into_response()),
                };
            }
            let res = map_authrpc_requests(&req, service_context).await;
            rpc_response(req.id, res).map_err(|_| StatusCode::BAD_REQUEST)?
        }
        RpcRequestWrapper::Multiple(requests) => {
            let mut responses = Vec::with_capacity(requests.len());
            for req in requests {
                let res = map_authrpc_requests(&req, service_context.clone()).await;
                responses.push(rpc_response(req.id, res).map_err(|_| StatusCode::BAD_REQUEST)?);
            }
            serde_json::to_value(responses).map_err(|_| StatusCode::BAD_REQUEST)?
        }
    };
    Ok(Json(res).into_response())
}

/// Handle a WebSocket connection.
///
/// Supports eth_subscribe / eth_unsubscribe (see [`handle_eth_subscribe`]) in addition to
/// regular JSON-RPC request-response calls that work the same as over HTTP.
///
/// The `route_request` closure handles non-subscription JSON-RPC methods.
/// L1 passes its own `map_http_requests`; L2 passes its variant so that
/// L2-specific methods (e.g. `ethrexL2_*`) are reachable over WebSocket.
pub async fn handle_websocket<F, Fut, E>(
    socket: &mut WebSocket,
    context: &RpcApiContext,
    route_request: F,
) where
    F: Fn(RpcRequest) -> Fut,
    Fut: std::future::Future<Output = Result<Value, E>>,
    E: Into<RpcErrorMetadata>,
{
    let (out_tx, mut out_rx) = tokio::sync::mpsc::channel::<String>(
        crate::subscription_manager::SUBSCRIBER_CHANNEL_CAPACITY,
    );
    // The IDs of this connection's subscriptions, of every type: the manager
    // tells the types apart by ID.
    let mut subscription_ids: Vec<String> = Vec::new();

    'conn: loop {
        tokio::select! {
            msg = socket.recv() => {
                let Some(msg) = msg else { break };
                let body = match msg {
                    Ok(Message::Text(text)) => text.to_string(),
                    Ok(Message::Close(_)) => break,
                    Ok(_) => continue,
                    Err(_) => break,
                };

                let response = handle_ws_request(
                    &body, context, &out_tx, &mut subscription_ids, &route_request,
                ).await;
                if let Some(resp) = response
                    && socket.send(Message::Text(resp.into())).await.is_err()
                {
                    break;
                }
            }

            Some(msg) = out_rx.recv() => {
                // One entry can hold several notifications, one per line.
                for notification in msg.split('\n') {
                    if socket.send(Message::Text(notification.into())).await.is_err() {
                        break 'conn;
                    }
                }
            }
        }
    }

    if let Some(ws) = &context.ws {
        for id in subscription_ids {
            let _ = ws.subscription_manager.unsubscribe(id).await;
        }
    }
}

async fn handle_ws_request<F, Fut, E>(
    body: &str,
    context: &RpcApiContext,
    out_tx: &tokio::sync::mpsc::Sender<String>,
    subscription_ids: &mut Vec<String>,
    route_request: &F,
) -> Option<String>
where
    F: Fn(RpcRequest) -> Fut,
    Fut: std::future::Future<Output = Result<Value, E>>,
    E: Into<RpcErrorMetadata>,
{
    // Accept both a single request and a batch (array), matching HTTP behavior.
    let wrapper: RpcRequestWrapper = match serde_json::from_str(body) {
        Ok(w) => w,
        // Tell -32700 Parse error (malformed JSON) from -32600 Invalid Request (valid JSON,
        // but not a JSON-RPC request) by checking the syntax, without allocating. The
        // parse error alone cannot: it stops at the first problem, and a value of the wrong
        // type can come before a syntax error.
        Err(_) if serde_json::from_str::<IgnoredAny>(body).is_err() => {
            return Some(ws_error_response(None, -32700, "Parse error"));
        }
        Err(_) => return Some(ws_error_response(None, -32600, "Invalid Request")),
    };

    match wrapper {
        RpcRequestWrapper::Single(req) => {
            let resp =
                process_ws_request(req, context, out_tx, subscription_ids, route_request).await?;
            Some(resp.to_string())
        }
        RpcRequestWrapper::Multiple(reqs) => {
            // Per JSON-RPC 2.0 spec, an empty batch is an invalid request. An oversize
            // one was only parsed up to `MAX_BATCH_SIZE + 1` requests, so it must be
            // rejected rather than served partially.
            if reqs.is_empty() || reqs.len() > MAX_BATCH_SIZE {
                return Some(ws_error_response(None, -32600, "Invalid Request"));
            }
            if let Some(err) = batch_proof_keys_error(&reqs) {
                let error = RpcErrorMetadata::from(err);
                return Some(ws_error_response(None, error.code, &error.message));
            }
            let mut responses = Vec::with_capacity(reqs.len());
            for req in reqs {
                if let Some(resp) =
                    process_ws_request(req, context, out_tx, subscription_ids, route_request).await
                {
                    responses.push(resp);
                }
            }
            if responses.is_empty() {
                None
            } else {
                serde_json::to_string(&responses).ok()
            }
        }
    }
}

async fn process_ws_request<F, Fut, E>(
    req: RpcRequest,
    context: &RpcApiContext,
    out_tx: &tokio::sync::mpsc::Sender<String>,
    subscription_ids: &mut Vec<String>,
    route_request: &F,
) -> Option<Value>
where
    F: Fn(RpcRequest) -> Fut,
    Fut: std::future::Future<Output = Result<Value, E>>,
    E: Into<RpcErrorMetadata>,
{
    match req.method.as_str() {
        "eth_subscribe" | "eth_unsubscribe" => {
            // Subscriptions are part of the `eth` namespace and must obey the
            // same `--http.api` allowlist as regular `eth_*` requests; otherwise
            // a node started with e.g. `--http.api web3` would still expose
            // `eth_subscribe("newHeads")` over WS.
            if !context.allowed_namespaces.contains(&RpcNamespace::Eth) {
                let err: Result<Value, RpcErr> =
                    Err(namespace_not_enabled(&req.method, RpcNamespace::Eth));
                return rpc_response(req.id, err).ok();
            }
            let result = if req.method == "eth_subscribe" {
                handle_eth_subscribe(&req, context, out_tx, subscription_ids).await
            } else {
                handle_eth_unsubscribe(&req, context, subscription_ids).await
            };
            rpc_response(req.id, result).ok()
        }
        _ => {
            let id = req.id.clone();
            let res = route_request(req).await;
            rpc_response(id, res).ok()
        }
    }
}

/// Build a JSON-RPC 2.0 error response. Used for transport-level errors
/// (parse error, invalid request) where the request ID is unknown.
fn ws_error_response(id: Option<RpcRequestId>, code: i32, message: &str) -> String {
    let id = match id {
        Some(id) => serde_json::to_value(id).unwrap_or(Value::Null),
        None => Value::Null,
    };
    serde_json::json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": { "code": code, "message": message },
    })
    .to_string()
}

/// Handle `eth_subscribe`.
///
/// Supports `"newHeads"`, `"newPendingTransactions"` (hashes only), `"logs"` and
/// `"syncing"`. Registers this connection with the `SubscriptionManager` actor and returns the
/// subscription ID.
pub async fn handle_eth_subscribe(
    req: &crate::utils::RpcRequest,
    context: &RpcApiContext,
    out_tx: &tokio::sync::mpsc::Sender<String>,
    subscription_ids: &mut Vec<String>,
) -> Result<Value, RpcErr> {
    use crate::subscription_manager::MAX_SUBSCRIPTIONS_PER_CONNECTION;

    let params = req.params.as_deref().unwrap_or(&[]);
    let sub_type = params
        .first()
        .and_then(|v| serde_json::from_str::<String>(v.get()).ok())
        .ok_or_else(|| {
            RpcErr::BadParams("eth_subscribe requires a subscription type parameter".to_string())
        })?;

    if subscription_ids.len() >= MAX_SUBSCRIPTIONS_PER_CONNECTION {
        return Err(RpcErr::ServerError(format!(
            "Too many subscriptions (max {MAX_SUBSCRIPTIONS_PER_CONNECTION})"
        )));
    }

    let ws = context
        .ws
        .as_ref()
        .ok_or_else(|| RpcErr::Internal("WebSocket server not enabled".to_string()))?;
    let subscribed = match sub_type.as_str() {
        "newHeads" => ws.subscription_manager.subscribe(out_tx.clone()).await,
        "syncing" => {
            if context.syncer.is_none() {
                return Err(RpcErr::Internal(
                    "Syncing status requested but syncer is not initialized".to_string(),
                ));
            }
            let subscribed = ws
                .subscription_manager
                .subscribe_syncing(out_tx.clone())
                .await;
            // Has the syncing feed send the new subscriber its initial status.
            context.storage.notify_sync_status_changed();
            subscribed
        }
        "newPendingTransactions" => {
            // geth's optional second param asks for full transaction objects.
            let full_txs = crate::eth::filter::parse_pending_full_txs(params.get(1).map(|v| &**v))?;
            ws.subscription_manager
                .subscribe_pending_transactions(out_tx.clone(), full_txs)
                .await
        }
        "logs" => {
            let filter = parse_log_subscription_filter(params.get(1).map(|v| &**v))?;
            ws.subscription_manager
                .subscribe_logs(out_tx.clone(), filter)
                .await
        }
        other => {
            return Err(RpcErr::BadParams(format!(
                "Unsupported subscription type: {other}"
            )));
        }
    };
    let id = subscribed
        .map_err(|e| RpcErr::Internal(format!("Subscription failed: {e}")))?
        .ok_or_else(|| RpcErr::Internal("Global subscription cap reached".to_string()))?;

    subscription_ids.push(id.clone());
    Ok(Value::String(id))
}

/// geth's limits on a logs filter.
const MAX_LOG_SUBSCRIPTION_TOPICS: usize = 4;
const MAX_LOG_SUBSCRIPTION_VALUES: usize = 1000;

fn parse_log_subscription_filter(
    param: Option<&serde_json::value::RawValue>,
) -> Result<crate::subscription_manager::LogSubscriptionFilter, RpcErr> {
    use crate::types::block_identifier::{BlockIdentifier, BlockTag};
    let Some(param) = param.filter(|param| param.get() != "null") else {
        return Ok(Default::default());
    };
    let filter = crate::eth::logs::LogsFilter::parse(&Some(vec![param.to_owned()]))?;
    if filter.block_hash.is_some() {
        return Err(RpcErr::BadParams(
            "logs subscriptions do not take blockHash".to_string(),
        ));
    }
    let pending =
        |block: &BlockIdentifier| matches!(block, BlockIdentifier::Tag(BlockTag::Pending));
    if pending(&filter.from_block) || pending(&filter.to_block) {
        return Err(RpcErr::BadParams(
            "pending logs are not supported".to_string(),
        ));
    }
    // As geth: numeric bounds, `latest` for none, `earliest` for block 0.
    let bound = |block: &BlockIdentifier| match block {
        BlockIdentifier::Number(number) => Ok(Some(*number)),
        BlockIdentifier::Tag(BlockTag::Earliest) => Ok(Some(0)),
        BlockIdentifier::Tag(BlockTag::Latest) => Ok(None),
        _ => Err(()),
    };
    let (from_block, to_block) = match (bound(&filter.from_block), bound(&filter.to_block)) {
        (Ok(None), Ok(None)) => (None, None),
        (Ok(Some(from)), Ok(to)) if to.is_none_or(|to| to >= from) => (Some(from), to),
        _ => {
            return Err(RpcErr::BadParams("invalid block range params".to_string()));
        }
    };
    let addresses = filter
        .address_filters
        .as_ref()
        .map_or(0, |addresses| addresses.as_ref().len());
    if filter.topics.len() > MAX_LOG_SUBSCRIPTION_TOPICS {
        return Err(RpcErr::BadParams("exceed max topics".to_string()));
    }
    let mut alternatives = filter.topics.iter().map(|topic| match topic {
        crate::eth::logs::TopicFilter::Topic(_) => 1,
        crate::eth::logs::TopicFilter::Topics(topics) => topics.len(),
    });
    if addresses > MAX_LOG_SUBSCRIPTION_VALUES
        || alternatives.any(|n| n > MAX_LOG_SUBSCRIPTION_VALUES)
    {
        return Err(RpcErr::BadParams(
            "exceed max addresses or topics per search position".to_string(),
        ));
    }
    Ok(crate::subscription_manager::LogSubscriptionFilter {
        addresses: filter
            .address_filters
            .map(|addresses| addresses.as_ref().iter().copied().collect())
            .unwrap_or_default(),
        topics: filter.topics,
        from_block,
        to_block,
    })
}

/// Handle `eth_unsubscribe`.
///
/// Delegates to the [`SubscriptionManager`] actor and returns `true` if the
/// subscription was found and removed, `false` otherwise.
pub async fn handle_eth_unsubscribe(
    req: &crate::utils::RpcRequest,
    context: &RpcApiContext,
    subscription_ids: &mut Vec<String>,
) -> Result<Value, RpcErr> {
    let params = req.params.as_deref().unwrap_or(&[]);
    let sub_id = params
        .first()
        .and_then(|v| serde_json::from_str::<String>(v.get()).ok())
        .ok_or_else(|| {
            RpcErr::BadParams("eth_unsubscribe requires a subscription ID parameter".to_string())
        })?;

    // Only unsubscribe if the requested ID belongs to this connection.
    let Some(pos) = subscription_ids.iter().position(|id| id == &sub_id) else {
        return Ok(Value::Bool(false));
    };

    let removed = if let Some(ref ws) = context.ws {
        ws.subscription_manager
            .unsubscribe(sub_id)
            .await
            .unwrap_or(false)
    } else {
        false
    };

    if removed {
        subscription_ids.swap_remove(pos);
    }

    Ok(Value::Bool(removed))
}

/// `-32601` for a method whose namespace ethrex implements but this endpoint is
/// not configured to serve. Naming the namespace and the flag keeps a disabled
/// allowlist from reading like an unimplemented method.
fn namespace_not_enabled(method: &str, namespace: RpcNamespace) -> RpcErr {
    RpcErr::MethodNotServedHere {
        method: method.to_string(),
        reason: format!(
            "the '{}' namespace is not enabled on this endpoint; add it to --http.api",
            namespace.as_prefix()
        ),
    }
}

/// `-32601` for `engine_*` reaching the public HTTP port. Distinct from
/// [`namespace_not_enabled`]: `--http.api` refuses `engine` outright, so telling
/// the caller to add it there would send them down a dead end.
fn engine_not_on_http(method: &str) -> RpcErr {
    RpcErr::MethodNotServedHere {
        method: method.to_string(),
        reason: "the 'engine' namespace is served on the authenticated RPC port \
                 (--authrpc.port), not on the public HTTP port"
            .to_string(),
    }
}

/// Handle requests that can come from either clients or other users
pub async fn map_http_requests(req: &RpcRequest, context: RpcApiContext) -> Result<Value, RpcErr> {
    let namespace = match req.namespace() {
        Ok(ns) => ns,
        Err(rpc_err) => return Err(rpc_err),
    };
    // Engine is served on the authenticated port only. The CLI parser already
    // rejects `--http.api engine`, but `allowed_namespaces` can also be built
    // programmatically (e.g. in tests or future call sites), so HTTP dispatch
    // must refuse Engine even if it ends up in the set. This runs *before* the
    // allowlist check because `engine` is never in the allowlist on a real node:
    // otherwise every `engine_*` call over HTTP would be told to add `engine` to
    // a flag that rejects it.
    if namespace == RpcNamespace::Engine {
        return Err(engine_not_on_http(&req.method));
    }
    if !context.allowed_namespaces.contains(&namespace) {
        return Err(namespace_not_enabled(&req.method, namespace));
    }
    match namespace {
        RpcNamespace::Eth => map_eth_requests(req, context).await,
        RpcNamespace::Admin => map_admin_requests(req, context).await,
        RpcNamespace::Debug => map_debug_requests(req, context).await,
        RpcNamespace::Web3 => map_web3_requests(req, context),
        RpcNamespace::Net => map_net_requests(req, context).await,
        RpcNamespace::Mempool => map_mempool_requests(req, context),
        RpcNamespace::Testing => map_testing_requests(req, context).await,
        // Unreachable: the guard above already returned. Kept so the match stays
        // exhaustive without a catch-all arm that would silently route a
        // namespace added later.
        RpcNamespace::Engine => Err(engine_not_on_http(&req.method)),
    }
}

/// Handle requests from consensus client
pub async fn map_authrpc_requests(
    req: &RpcRequest,
    context: RpcApiContext,
) -> Result<Value, RpcErr> {
    match req.namespace() {
        Ok(RpcNamespace::Engine) => map_engine_requests(req, context).await,
        Ok(RpcNamespace::Eth) => map_eth_requests(req, context).await,
        // A known namespace that this port does not serve is not the same as an
        // unparseable method name, which `namespace()` already rejects.
        Ok(_) => Err(RpcErr::MethodNotServedHere {
            method: req.method.clone(),
            reason: "the authenticated RPC port only serves the 'engine' and 'eth' namespaces"
                .to_string(),
        }),
        Err(rpc_err) => Err(rpc_err),
    }
}

/// Routes `eth_*` namespace requests to their handlers.
///
/// Handles all standard Ethereum JSON-RPC methods including:
/// - Account queries: `eth_getBalance`, `eth_getCode`, `eth_getStorageAt`, `eth_getStorageValues`, `eth_getTransactionCount`
/// - Block queries: `eth_getBlockByNumber`, `eth_getBlockByHash`, `eth_blockNumber`
/// - Transaction operations: `eth_sendRawTransaction`, `eth_getTransactionByHash`, `eth_getTransactionReceipt`
/// - Gas estimation: `eth_estimateGas`, `eth_gasPrice`, `eth_maxPriorityFeePerGas`, `eth_feeHistory`
/// - Filters: `eth_newFilter`, `eth_getFilterChanges`, `eth_uninstallFilter`, `eth_getLogs`
/// - Misc: `eth_chainId`, `eth_syncing`, `eth_createAccessList`, `eth_getProof`
pub async fn map_eth_requests(req: &RpcRequest, context: RpcApiContext) -> Result<Value, RpcErr> {
    match req.method.as_str() {
        "eth_chainId" => ChainId::call(req, context).await,
        "eth_syncing" => Syncing::call(req, context).await,
        "eth_getBlockByNumber" => GetBlockByNumberRequest::call(req, context).await,
        "eth_getBlockByHash" => GetBlockByHashRequest::call(req, context).await,
        "eth_getHeaderByNumber" => GetHeaderByNumberRequest::call(req, context).await,
        "eth_getHeaderByHash" => GetHeaderByHashRequest::call(req, context).await,
        "eth_getBalance" => GetBalanceRequest::call(req, context).await,
        "eth_getCode" => GetCodeRequest::call(req, context).await,
        "eth_getStorageAt" => GetStorageAtRequest::call(req, context).await,
        "eth_getStorageValues" => GetStorageValuesRequest::call(req, context).await,
        "eth_getBlockTransactionCountByNumber" => {
            GetBlockTransactionCountRequest::call(req, context).await
        }
        "eth_getBlockTransactionCountByHash" => {
            GetBlockTransactionCountRequest::call(req, context).await
        }
        "eth_getUncleCountByBlockNumber" => GetUncleCountRequest::call(req, context).await,
        "eth_getUncleCountByBlockHash" => GetUncleCountRequest::call(req, context).await,
        // `eth_`-namespace spellings of the raw-transaction getters. geth,
        // nethermind, reth and erigon all serve these; only the `debug_` form
        // existed here, so tooling probing the `eth_` names saw them as missing.
        "eth_getRawTransactionByHash" => GetRawTransaction::call(req, context).await,
        "eth_getRawTransactionByBlockHashAndIndex" => {
            GetRawTransactionByBlockAndIndex::call(req, context).await
        }
        "eth_getRawTransactionByBlockNumberAndIndex" => {
            GetRawTransactionByBlockAndIndex::call(req, context).await
        }
        "eth_getTransactionByBlockNumberAndIndex" => {
            GetTransactionByBlockNumberAndIndexRequest::call(req, context).await
        }
        "eth_getTransactionByBlockHashAndIndex" => {
            GetTransactionByBlockHashAndIndexRequest::call(req, context).await
        }
        "eth_getBlockReceipts" => GetBlockReceiptsRequest::call(req, context).await,
        "eth_getBlockAccessList" => BlockAccessListRequest::call(req, context).await,
        "eth_getTransactionByHash" => GetTransactionByHashRequest::call(req, context).await,
        "eth_getTransactionReceipt" => GetTransactionReceiptRequest::call(req, context).await,
        "eth_createAccessList" => CreateAccessListRequest::call(req, context).await,
        "eth_blockNumber" => BlockNumberRequest::call(req, context).await,
        "eth_call" => CallRequest::call(req, context).await,
        "eth_simulateV1" => EthSimulateRequest::call(req, context).await,
        "eth_callBundle" => CallBundleRequest::call(req, context).await,
        "eth_blobBaseFee" => GetBlobBaseFee::call(req, context).await,
        "eth_getTransactionCount" => GetTransactionCountRequest::call(req, context).await,
        "eth_feeHistory" => FeeHistoryRequest::call(req, context).await,
        "eth_estimateGas" => EstimateGasRequest::call(req, context).await,
        "eth_getLogs" => LogsFilter::call(req, context).await,
        "eth_newFilter" => {
            NewFilterRequest::stateful_call(
                req,
                context.storage,
                context.active_filters,
                &context.log_query_limits,
            )
            .await
        }
        "eth_newBlockFilter" => {
            NewBlockFilterRequest::stateful_call(req, context.storage, context.active_filters).await
        }
        "eth_newPendingTransactionFilter" => NewPendingTransactionFilterRequest::stateful_call(
            req,
            context.storage,
            context.active_filters,
            &context.blockchain.mempool,
        ),
        "eth_uninstallFilter" => {
            DeleteFilterRequest::stateful_call(req, context.storage, context.active_filters)
        }
        "eth_getFilterChanges" => {
            FilterChangesRequest::stateful_call(
                req,
                context.storage,
                context.active_filters,
                &context.log_query_limits,
            )
            .await
        }
        "eth_getFilterLogs" => {
            FilterLogsRequest::stateful_call(
                req,
                context.storage,
                context.active_filters,
                &context.log_query_limits,
            )
            .await
        }
        "eth_sendRawTransaction" => SendRawTransactionRequest::call(req, context).await,
        "eth_getProof" => GetProofRequest::call(req, context).await,
        "eth_gasPrice" => GasPrice::call(req, context).await,
        "eth_maxPriorityFeePerGas" => {
            eth::max_priority_fee::MaxPriorityFee::call(req, context).await
        }
        "eth_config" => Config::call(req, context).await,
        "eth_capabilities" => CapabilitiesRequest::call(req, context).await,
        unknown_eth_method => Err(RpcErr::MethodNotFound(unknown_eth_method.to_owned())),
    }
}

/// Routes `testing_*` namespace requests to their handlers.
///
/// Testing-only methods for fixture generation. This namespace is disabled by
/// default and must never be exposed on public-facing RPC APIs.
pub async fn map_testing_requests(
    req: &RpcRequest,
    context: RpcApiContext,
) -> Result<Value, RpcErr> {
    match req.method.as_str() {
        "testing_buildBlockV1" => BuildBlockV1Request::call(req, context).await,
        unknown_testing_method => Err(RpcErr::MethodNotFound(unknown_testing_method.to_owned())),
    }
}

/// Routes `debug_*` namespace requests to their handlers.
///
/// Handles debugging and introspection methods:
/// - Raw data: `debug_getRawHeader`, `debug_getRawBlock`, `debug_getRawTransaction`, `debug_getRawReceipts`, `debug_getRawBlockAccessList`
/// - Execution witness: `debug_executionWitness` (for stateless validation)
/// - Tracing: `debug_traceTransaction`, `debug_traceBlockByNumber`, `debug_traceBlockByHash`, `debug_traceCall`
pub async fn map_debug_requests(req: &RpcRequest, context: RpcApiContext) -> Result<Value, RpcErr> {
    match req.method.as_str() {
        "debug_getRawHeader" => GetRawHeaderRequest::call(req, context).await,
        "debug_getRawBlock" => GetRawBlockRequest::call(req, context).await,
        "debug_getRawTransaction" => GetRawTransaction::call(req, context).await,
        "debug_getRawReceipts" => GetRawReceipts::call(req, context).await,
        "debug_getRawBlockAccessList" => RawBlockAccessListRequest::call(req, context).await,
        "debug_executionWitness" => ExecutionWitnessRequest::call(req, context).await,
        "debug_executionWitnessByBlockHash" => {
            ExecutionWitnessByBlockHashRequest::call(req, context).await
        }
        "debug_chainConfig" => ChainConfigRequest::call(req, context).await,
        "debug_getBadBlocks" => GetBadBlocksRequest::call(req, context).await,
        "debug_setHead" => SetHeadRequest::call(req, context).await,
        "debug_traceTransaction" => TraceTransactionRequest::call(req, context).await,
        "debug_traceBlockByNumber" => TraceBlockByNumberRequest::call(req, context).await,
        "debug_traceBlockByHash" => TraceBlockByHashRequest::call(req, context).await,
        "debug_traceCall" => TraceCallRequest::call(req, context).await,
        unknown_debug_method => Err(RpcErr::MethodNotFound(unknown_debug_method.to_owned())),
    }
}

/// Routes `engine_*` namespace requests to their handlers.
///
/// These are Engine API methods used by consensus clients (e.g., Lighthouse, Prysm)
/// to communicate with the execution layer. All methods require JWT authentication.
///
/// Handles:
/// - Fork choice: `engine_forkchoiceUpdatedV1/V2/V3`
/// - Payload submission: `engine_newPayloadV1/V2/V3/V4/V5`, `engine_newPayloadWithWitnessV4/V5`
/// - Payload retrieval: `engine_getPayloadV1/V2/V3/V4/V5/V6`
/// - Payload bodies: `engine_getPayloadBodiesByHashV1`, `engine_getPayloadBodiesByRangeV1`
/// - Blob retrieval: `engine_getBlobsV1/V2/V3/V4`
/// - Capabilities: `engine_exchangeCapabilities`, `engine_exchangeTransitionConfigurationV1`
pub async fn map_engine_requests(
    req: &RpcRequest,
    context: RpcApiContext,
) -> Result<Value, RpcErr> {
    match req.method.as_str() {
        "engine_exchangeCapabilities" => ExchangeCapabilitiesRequest::call(req, context).await,
        "engine_forkchoiceUpdatedV1" => Box::pin(ForkChoiceUpdatedV1::call(req, context)).await,
        "engine_forkchoiceUpdatedV2" => Box::pin(ForkChoiceUpdatedV2::call(req, context)).await,
        "engine_forkchoiceUpdatedV3" => Box::pin(ForkChoiceUpdatedV3::call(req, context)).await,
        "engine_forkchoiceUpdatedV4" => Box::pin(ForkChoiceUpdatedV4::call(req, context)).await,
        // The newPayload handlers carry the largest futures of any engine arm
        // (block execution + optional witness collection). Because this `match`
        // awaits each arm inline, the future of `map_engine_requests` is sized to
        // its largest arm and shared by every engine request. Box these arms so
        // they live on the heap instead of inflating the stack frame that even a
        // lightweight `forkchoiceUpdated` poll must reserve — otherwise a single
        // poll overflows the 2 MB tokio worker stack in unoptimized debug builds.
        "engine_newPayloadWithWitnessV5" => {
            Box::pin(NewPayloadWithWitnessV5Request::call(req, context)).await
        }
        "engine_newPayloadWithWitnessV4" => {
            Box::pin(NewPayloadWithWitnessV4Request::call(req, context)).await
        }
        "engine_newPayloadV5" => Box::pin(NewPayloadV5Request::call(req, context)).await,
        "engine_newPayloadV4" => Box::pin(NewPayloadV4Request::call(req, context)).await,
        "engine_newPayloadV3" => Box::pin(NewPayloadV3Request::call(req, context)).await,
        "engine_newPayloadV2" => NewPayloadV2Request::call(req, context).await,
        "engine_newPayloadV1" => NewPayloadV1Request::call(req, context).await,
        "engine_exchangeTransitionConfigurationV1" => {
            ExchangeTransitionConfigV1Req::call(req, context).await
        }
        "engine_getPayloadV6" => GetPayloadV6Request::call(req, context).await,
        "engine_getPayloadV5" => GetPayloadV5Request::call(req, context).await,
        "engine_getPayloadV4" => GetPayloadV4Request::call(req, context).await,
        "engine_getPayloadV3" => GetPayloadV3Request::call(req, context).await,
        "engine_getPayloadV2" => GetPayloadV2Request::call(req, context).await,
        "engine_getPayloadV1" => GetPayloadV1Request::call(req, context).await,
        "engine_getPayloadBodiesByHashV1" => {
            GetPayloadBodiesByHashV1Request::call(req, context).await
        }
        "engine_getPayloadBodiesByRangeV1" => {
            GetPayloadBodiesByRangeV1Request::call(req, context).await
        }
        "engine_getPayloadBodiesByHashV2" => {
            GetPayloadBodiesByHashV2Request::call(req, context).await
        }
        "engine_getPayloadBodiesByRangeV2" => {
            GetPayloadBodiesByRangeV2Request::call(req, context).await
        }
        "engine_getBlobsV1" => BlobsV1Request::call(req, context).await,
        "engine_getBlobsV2" => BlobsV2Request::call(req, context).await,
        "engine_getBlobsV3" => BlobsV3Request::call(req, context).await,
        "engine_getBlobsV4" => BlobsV4Request::call(req, context).await,
        "engine_getClientVersionV1" => GetClientVersionV1Request::call(req, context).await,
        unknown_engine_method => Err(RpcErr::MethodNotFound(unknown_engine_method.to_owned())),
    }
}

pub async fn map_admin_requests(
    req: &RpcRequest,
    mut context: RpcApiContext,
) -> Result<Value, RpcErr> {
    match req.method.as_str() {
        "admin_nodeInfo" => admin::node_info(context.storage, &context.node_data).await,
        "admin_peers" => admin::peers(&mut context).await,
        "admin_peerScores" => admin::peer_scores(&mut context).await,
        "admin_syncStatus" => admin::sync_status(&mut context).await,
        "admin_setLogLevel" => admin::set_log_level(req, &context.log_filter_handler),
        "admin_addPeer" => admin::add_peer(&mut context, req).await,
        unknown_admin_method => Err(RpcErr::MethodNotFound(unknown_admin_method.to_owned())),
    }
}

pub fn map_web3_requests(req: &RpcRequest, context: RpcApiContext) -> Result<Value, RpcErr> {
    match req.method.as_str() {
        "web3_clientVersion" => Ok(Value::String(context.node_data.client_version.to_string())),
        "web3_sha3" => web3_sha3(req),
        unknown_web3_method => Err(RpcErr::MethodNotFound(unknown_web3_method.to_owned())),
    }
}

/// `web3_sha3`: the Keccak-256 hash (not the standardized SHA3-256) of the given
/// `0x`-prefixed hex data.
fn web3_sha3(req: &RpcRequest) -> Result<Value, RpcErr> {
    let [param] = req.params.as_deref().unwrap_or_default() else {
        return Err(RpcErr::InvalidParams(
            "web3_sha3 expects exactly 1 param".to_owned(),
        ));
    };
    let invalid = |reason: String| RpcErr::InvalidParams(format!("invalid argument 0: {reason}"));
    let data: String = serde_json::from_str(param.get()).map_err(|e| invalid(e.to_string()))?;
    let digits = data
        .strip_prefix("0x")
        .ok_or_else(|| invalid("hex string without 0x prefix".to_owned()))?;
    let data = hex::decode(digits).map_err(|e| invalid(e.to_string()))?;
    Ok(Value::String(format!(
        "0x{}",
        hex::encode(ethrex_crypto::keccak::keccak_hash(&data))
    )))
}

pub async fn map_net_requests(req: &RpcRequest, contex: RpcApiContext) -> Result<Value, RpcErr> {
    match req.method.as_str() {
        "net_version" => net::version(req, contex),
        "net_listening" => net::listening(req, contex),
        "net_peerCount" => net::peer_count(req, contex).await,
        unknown_net_method => Err(RpcErr::MethodNotFound(unknown_net_method.to_owned())),
    }
}

pub fn map_mempool_requests(req: &RpcRequest, contex: RpcApiContext) -> Result<Value, RpcErr> {
    match req.method.as_str() {
        // TODO: The endpoint name matches geth's endpoint for compatibility, consider changing it in the future
        "txpool_content" => mempool::content(contex),
        "txpool_contentFrom" => mempool::content_from(&req.params, contex),
        "txpool_status" => mempool::status(contex),
        "txpool_inspect" => mempool::inspect(contex),
        unknown_mempool_method => Err(RpcErr::MethodNotFound(unknown_mempool_method.to_owned())),
    }
}

/// Formats a handler result into a JSON-RPC 2.0 response.
///
/// Wraps the result in either a success response (with `result` field) or
/// an error response (with `error` field containing code and message).
///
/// # Arguments
///
/// * `id` - The request ID to include in the response (must match the request)
/// * `res` - The handler result, either success value or error
///
/// # Returns
///
/// A JSON value representing the complete JSON-RPC 2.0 response object.
pub fn rpc_response<E>(id: RpcRequestId, res: Result<Value, E>) -> Result<Value, RpcErr>
where
    E: Into<RpcErrorMetadata>,
{
    Ok(match res {
        Ok(result) => serde_json::to_value(RpcSuccessResponse {
            id,
            jsonrpc: "2.0".to_string(),
            result,
        }),
        Err(error) => serde_json::to_value(RpcErrorResponse {
            id,
            jsonrpc: "2.0".to_string(),
            error: error.into(),
        }),
    }?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_utils::default_context_with_storage;
    use ethrex_common::{
        H160, H256,
        types::{BlockHeader, ChainConfig, Genesis},
    };
    use ethrex_crypto::keccak::keccak_hash;
    use ethrex_storage::{EngineType, Store};
    use std::io::BufReader;
    use std::str::FromStr;
    use std::{fs::File, path::Path};

    /// With the default `--http.api` allowlist (`eth,net,web3`), requests for
    /// disabled namespaces like `debug_*` must be refused before the handler and
    /// must say *why*: a bare "Method not found" reads as "ethrex does not
    /// implement `debug_traceTransaction`", which is what operators kept
    /// concluding.
    #[tokio::test]
    async fn http_api_allowlist_blocks_debug_namespace_by_default() {
        let body = r#"{"jsonrpc":"2.0","method":"debug_traceTransaction","params":["0x0"],"id":1}"#;
        let request: RpcRequest = serde_json::from_str(body).unwrap();
        let mut storage =
            Store::new("temp.db", EngineType::InMemory).expect("Failed to create test DB");
        storage
            .set_chain_config(&example_chain_config())
            .await
            .unwrap();
        let mut context = default_context_with_storage(storage).await;
        context.allowed_namespaces = Arc::new(crate::DEFAULT_HTTP_API.iter().copied().collect());

        let result = map_http_requests(&request, context.clone()).await;
        match result {
            Err(RpcErr::MethodNotServedHere { method, reason }) => {
                assert_eq!(method, "debug_traceTransaction");
                assert!(reason.contains("'debug'"), "names the namespace: {reason}");
                assert!(reason.contains("--http.api"), "names the flag: {reason}");
            }
            other => panic!("expected MethodNotServedHere, got {other:?}"),
        }
    }

    /// The reason must reach the wire under the spec's `-32601`, so a client that
    /// keys on the code is unaffected while a human (or an agent) reading the
    /// message learns the method exists.
    #[test]
    fn namespace_not_enabled_serializes_as_method_not_found() {
        let meta: RpcErrorMetadata =
            namespace_not_enabled("txpool_content", RpcNamespace::Mempool).into();
        assert_eq!(meta.code, -32601);
        assert!(
            meta.message.contains("txpool_content"),
            "names the method: {}",
            meta.message
        );
        // The CLI spelling, not the enum variant name: `--http.api txpool`.
        assert!(
            meta.message.contains("'txpool'"),
            "names the CLI namespace: {}",
            meta.message
        );
        assert!(
            meta.message.contains("--http.api"),
            "names the flag: {}",
            meta.message
        );
    }

    /// A bind conflict must surface as a typed `RpcStartupError` naming the role and the
    /// exact flag to change — the diagnostic that was missing during the port-collision
    /// incident (a swallowed `EADDRINUSE`).
    #[tokio::test]
    async fn bind_listener_reports_conflict_with_role_and_flag() {
        let occupied = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind ephemeral port");
        let addr = occupied.local_addr().unwrap();

        let err = bind_listener(RpcRole::Ws, addr)
            .await
            .expect_err("binding an already-occupied port must fail");
        assert_eq!(err.role, RpcRole::Ws);
        assert_eq!(err.addr, addr);
        let msg = err.to_string();
        assert!(msg.contains("WebSocket server"), "names the role: {msg}");
        assert!(msg.contains("--ws.port"), "names the flag: {msg}");
    }

    /// The default allowlist must keep `eth_*`, `net_*`, and `web3_*` reachable.
    #[tokio::test]
    async fn http_api_allowlist_default_routes_standard_namespaces() {
        let mut storage =
            Store::new("temp.db", EngineType::InMemory).expect("Failed to create test DB");
        storage
            .set_chain_config(&example_chain_config())
            .await
            .unwrap();
        let mut context = default_context_with_storage(storage).await;
        context.allowed_namespaces = Arc::new(crate::DEFAULT_HTTP_API.iter().copied().collect());

        for method in ["eth_chainId", "net_version", "web3_clientVersion"] {
            let body = format!(r#"{{"jsonrpc":"2.0","method":"{method}","params":[],"id":1}}"#);
            let request: RpcRequest = serde_json::from_str(&body).unwrap();
            let result = map_http_requests(&request, context.clone()).await;
            assert!(
                !matches!(
                    result,
                    Err(RpcErr::MethodNotFound(_) | RpcErr::MethodNotServedHere { .. })
                ),
                "default allowlist should route {method}, got {result:?}"
            );
        }
    }

    /// eth_getHeaderBy* returns the header with its hash and no size or body
    /// fields, and null for unknown blocks, the pending tag, and safe or
    /// finalized tags that no forkchoice update has set yet.
    #[tokio::test]
    async fn eth_get_header_by_number_and_hash() {
        let storage = crate::test_utils::setup_store().await;
        crate::test_utils::add_empty_blocks(&storage, 2).await;
        let context = default_context_with_storage(storage).await;

        let request: RpcRequest = serde_json::from_str(
            r#"{"jsonrpc":"2.0","method":"eth_getHeaderByNumber","params":["latest"],"id":1}"#,
        )
        .unwrap();
        let header = map_http_requests(&request, context.clone()).await.unwrap();
        assert_eq!(header["number"], "0x2");
        assert!(header.get("hash").is_some());
        assert!(header.get("size").is_none());
        assert!(header.get("transactions").is_none());
        assert!(header.get("uncles").is_none());

        let hash = header["hash"].as_str().unwrap().to_owned();
        let request: RpcRequest = serde_json::from_str(&format!(
            r#"{{"jsonrpc":"2.0","method":"eth_getHeaderByHash","params":["{hash}"],"id":1}}"#
        ))
        .unwrap();
        let by_hash = map_http_requests(&request, context.clone()).await.unwrap();
        assert_eq!(by_hash, header);

        for (method, param) in [
            ("eth_getHeaderByNumber", r#""0x3e8""#),
            ("eth_getHeaderByNumber", r#""pending""#),
            ("eth_getHeaderByNumber", r#""safe""#),
            ("eth_getHeaderByNumber", r#""finalized""#),
            (
                "eth_getHeaderByHash",
                r#""0x0000000000000000000000000000000000000000000000000000000000000000""#,
            ),
        ] {
            let request: RpcRequest = serde_json::from_str(&format!(
                r#"{{"jsonrpc":"2.0","method":"{method}","params":[{param}],"id":1}}"#
            ))
            .unwrap();
            let result = map_http_requests(&request, context.clone()).await.unwrap();
            assert_eq!(result, Value::Null, "{method} {param}");
        }
    }

    const CHAIN_ID_REQUEST: &str = r#"{"jsonrpc":"2.0","method":"eth_chainId","params":[],"id":1}"#;

    /// One object parses as a single request and an array as a batch. An oversize batch
    /// is materialized only up to `MAX_BATCH_SIZE + 1` requests, which `validate_batch`
    /// then rejects.
    #[test]
    fn request_wrapper_parses_single_and_batched_requests() {
        assert!(matches!(
            serde_json::from_str::<RpcRequestWrapper>(CHAIN_ID_REQUEST),
            Ok(RpcRequestWrapper::Single(_))
        ));
        let batch = format!("[{CHAIN_ID_REQUEST},{CHAIN_ID_REQUEST}]");
        assert!(matches!(
            serde_json::from_str::<RpcRequestWrapper>(&batch),
            Ok(RpcRequestWrapper::Multiple(requests)) if requests.len() == 2
        ));

        let oversize = format!("[{}]", vec![CHAIN_ID_REQUEST; 3 * MAX_BATCH_SIZE].join(","));
        let wrapper: RpcRequestWrapper = serde_json::from_str(&oversize).unwrap();
        let RpcRequestWrapper::Multiple(requests) = &wrapper else {
            panic!("an array must parse as a batch");
        };
        assert_eq!(requests.len(), MAX_BATCH_SIZE + 1);
        let error = validate_batch(&wrapper).expect("an oversize batch must be rejected");
        assert_eq!(error["error"]["code"], -32600);
        assert!(error["id"].is_null());

        for invalid in ["1", r#""x""#, "null", "[1]", "{}", "[{}]"] {
            assert!(
                serde_json::from_str::<RpcRequestWrapper>(invalid).is_err(),
                "{invalid} is not a JSON-RPC request"
            );
        }
    }

    /// WebSocket batches obey the same size limit as HTTP: an oversize one is rejected
    /// whole rather than served for the requests that were parsed.
    #[tokio::test]
    async fn ws_rejects_oversize_batch() {
        let storage = Store::new("temp.db", EngineType::InMemory).expect("in-memory store");
        let context = default_context_with_storage(storage).await;
        let (out_tx, _out_rx) = tokio::sync::mpsc::channel::<String>(1);
        let mut subscription_ids: Vec<String> = Vec::new();
        let route_request = |_req: RpcRequest| async move {
            panic!("an oversize batch must not be dispatched");
            #[allow(unreachable_code)]
            Ok::<Value, RpcErr>(Value::Null)
        };

        let body = format!("[{}]", vec![CHAIN_ID_REQUEST; MAX_BATCH_SIZE + 1].join(","));
        let response = handle_ws_request(
            &body,
            &context,
            &out_tx,
            &mut subscription_ids,
            &route_request,
        )
        .await
        .expect("an oversize batch must get an error response");
        let response: Value = serde_json::from_str(&response).unwrap();
        assert_eq!(response["error"]["code"], -32600);
    }

    /// A JSON-RPC batch of `eth_getProof` calls, one per entry of `keys_per_call`, each
    /// asking for that many storage keys.
    fn proof_batch(keys_per_call: &[usize]) -> String {
        let calls: Vec<Value> = keys_per_call
            .iter()
            .enumerate()
            .map(|(id, &keys)| {
                serde_json::json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "method": "eth_getProof",
                    "params": ["0x0000000000000000000000000000000000000001", vec!["0x"; keys], "latest"],
                })
            })
            .collect();
        Value::Array(calls).to_string()
    }

    /// Each call within the per-call cap, but more keys than the cap in total: the batch is
    /// refused before any call runs. Exactly the cap in total still goes through.
    #[test]
    fn batch_of_get_proofs_is_held_to_the_key_cap_in_total() {
        use crate::eth::account::MAX_PROOF_STORAGE_KEYS;
        let half = MAX_PROOF_STORAGE_KEYS / 2;
        let over: RpcRequestWrapper =
            serde_json::from_str(&proof_batch(&[half + 1, half])).unwrap();
        let error = validate_batch(&over).expect("over the cap in total");
        assert_eq!(error["error"]["code"], -32005, "{error}");

        let at_cap: RpcRequestWrapper = serde_json::from_str(&proof_batch(&[half, half])).unwrap();
        assert!(validate_batch(&at_cap).is_none());
    }

    /// A call over the per-call cap is left to its own parser, so it does not count
    /// towards the batch total; the calls within the cap are still held to it together.
    #[test]
    fn batch_key_total_leaves_out_get_proofs_over_the_cap_on_their_own() {
        use crate::eth::account::MAX_PROOF_STORAGE_KEYS;
        let half = MAX_PROOF_STORAGE_KEYS / 2;
        let alone: RpcRequestWrapper =
            serde_json::from_str(&proof_batch(&[MAX_PROOF_STORAGE_KEYS + 1])).unwrap();
        assert!(validate_batch(&alone).is_none());

        let within: RpcRequestWrapper =
            serde_json::from_str(&proof_batch(&[MAX_PROOF_STORAGE_KEYS + 1, half, half])).unwrap();
        assert!(validate_batch(&within).is_none());

        let over: RpcRequestWrapper =
            serde_json::from_str(&proof_batch(&[MAX_PROOF_STORAGE_KEYS + 1, half + 1, half]))
                .unwrap();
        let error = validate_batch(&over).expect("over the cap in total");
        assert_eq!(error["error"]["code"], -32005, "{error}");
    }

    /// A one-call batch over the per-call cap gets the same -32602 as the call on its
    /// own, answered under the call's id.
    #[tokio::test]
    async fn http_batch_of_one_get_proof_over_the_key_cap_gets_invalid_params() {
        use crate::eth::account::MAX_PROOF_STORAGE_KEYS;
        let storage = Store::new("temp.db", EngineType::InMemory).expect("in-memory store");
        let context = default_context_with_storage(storage).await;
        let body = proof_batch(&[MAX_PROOF_STORAGE_KEYS + 1]);
        let Json(response) = handle_http_request(State(context.clone()), body)
            .await
            .unwrap();
        let responses = response.as_array().expect("a batch gets an array");
        assert_eq!(responses.len(), 1, "{response}");
        assert_eq!(responses[0]["id"], 0, "{response}");
        assert_eq!(responses[0]["error"]["code"], -32602, "{response}");
    }

    #[tokio::test]
    async fn http_batch_over_the_proof_key_cap_is_refused() {
        use crate::eth::account::MAX_PROOF_STORAGE_KEYS;
        let storage = Store::new("temp.db", EngineType::InMemory).expect("in-memory store");
        let context = default_context_with_storage(storage).await;
        let body = proof_batch(&[MAX_PROOF_STORAGE_KEYS, 1]);
        let Json(response) = handle_http_request(State(context.clone()), body)
            .await
            .unwrap();
        assert_eq!(response["error"]["code"], -32005, "{response}");
    }

    #[tokio::test]
    async fn ws_batch_over_the_proof_key_cap_is_refused() {
        use crate::eth::account::MAX_PROOF_STORAGE_KEYS;
        let storage = Store::new("temp.db", EngineType::InMemory).expect("in-memory store");
        let context = default_context_with_storage(storage).await;
        let (out_tx, _out_rx) = tokio::sync::mpsc::channel::<String>(1);
        let mut subscription_ids: Vec<String> = Vec::new();
        let route_request = |_req: RpcRequest| async move {
            panic!("no call of a refused batch may run");
            #[allow(unreachable_code)]
            Ok::<Value, RpcErr>(Value::Null)
        };
        let body = proof_batch(&[MAX_PROOF_STORAGE_KEYS, 1]);
        let response = handle_ws_request(
            &body,
            &context,
            &out_tx,
            &mut subscription_ids,
            &route_request,
        )
        .await
        .expect("a refused batch gets an error response");
        let response: Value = serde_json::from_str(&response).unwrap();
        assert_eq!(response["error"]["code"], -32005, "{response}");
    }

    /// Malformed JSON gets -32700 and valid JSON that is not a request gets -32600, also
    /// when a value of the wrong type comes before the syntax error.
    #[tokio::test]
    async fn ws_tells_parse_errors_from_invalid_requests() {
        let storage = Store::new("temp.db", EngineType::InMemory).expect("in-memory store");
        let context = default_context_with_storage(storage).await;
        let (out_tx, _out_rx) = tokio::sync::mpsc::channel::<String>(1);
        let mut subscription_ids: Vec<String> = Vec::new();
        let route_request = |_req: RpcRequest| async move {
            panic!("an invalid request must not be dispatched");
            #[allow(unreachable_code)]
            Ok::<Value, RpcErr>(Value::Null)
        };

        // Parsing the request stops at the type error, so its error kind alone would
        // call this an invalid request rather than malformed JSON.
        let wrong_type_then_truncated = r#"{"jsonrpc":"2.0","method":5,"#;
        assert!(
            serde_json::from_str::<RpcRequestWrapper>(wrong_type_then_truncated)
                .err()
                .is_some_and(|error| error.is_data())
        );

        for (body, code) in [
            (wrong_type_then_truncated, -32700),
            ("[1,", -32700),
            ("{", -32700),
            (r#"{"jsonrpc":"2.0","method":5,"id":1}"#, -32600),
            ("[1]", -32600),
        ] {
            let response = handle_ws_request(
                body,
                &context,
                &out_tx,
                &mut subscription_ids,
                &route_request,
            )
            .await
            .expect("an invalid message must get an error response");
            let response: Value = serde_json::from_str(&response).unwrap();
            assert_eq!(response["error"]["code"], code, "for {body}");
        }
    }

    #[tokio::test]
    async fn ws_subscribe_syncing_reports_status_changes() {
        let route_request = |_req: RpcRequest| async move {
            panic!("eth_subscribe must not be routed");
            #[allow(unreachable_code)]
            Ok::<Value, RpcErr>(Value::Null)
        };
        let request = |method: &str, params: &str| -> RpcRequest {
            serde_json::from_str(&format!(
                r#"{{"jsonrpc":"2.0","method":"{method}","params":{params},"id":1}}"#
            ))
            .unwrap()
        };
        let (out_tx, mut out_rx) = tokio::sync::mpsc::channel::<String>(16);
        let mut subscription_ids: Vec<String> = Vec::new();

        let storage = Store::new("temp.db", EngineType::InMemory).expect("in-memory store");
        let mut no_syncer = crate::test_utils::context_without_p2p(storage.clone());
        no_syncer.ws = Some(WebSocketConfig {
            addr: "127.0.0.1:0".parse().unwrap(),
            subscription_manager: SubscriptionManager::spawn(storage),
        });
        let response = process_ws_request(
            request("eth_subscribe", r#"["syncing"]"#),
            &no_syncer,
            &out_tx,
            &mut subscription_ids,
            &route_request,
        )
        .await
        .unwrap();
        assert!(response.get("error").is_some(), "{response}");

        let mut context =
            default_context_with_storage(crate::test_utils::setup_store().await).await;
        let subscription_manager = SubscriptionManager::spawn(context.storage.clone());
        context.ws = Some(WebSocketConfig {
            addr: "127.0.0.1:0".parse().unwrap(),
            subscription_manager: subscription_manager.clone(),
        });
        let cancel_token = CancellationToken::new();
        crate::subscription_manager::spawn_syncing_feed(
            &context,
            subscription_manager,
            cancel_token.clone(),
        );

        let mut subscribe = async |out_tx: &tokio::sync::mpsc::Sender<String>| -> Value {
            let response = process_ws_request(
                request("eth_subscribe", r#"["syncing"]"#),
                &context,
                out_tx,
                &mut subscription_ids,
                &route_request,
            )
            .await
            .unwrap();
            assert!(response["result"].is_string(), "{response}");
            response["result"].clone()
        };
        let next_result = async |out_rx: &mut tokio::sync::mpsc::Receiver<String>, id: &Value| {
            let notification = tokio::time::timeout(Duration::from_secs(10), out_rx.recv())
                .await
                .expect("timed out waiting for the notification")
                .unwrap();
            let notification: Value = serde_json::from_str(&notification).unwrap();
            assert_eq!(notification["method"], "eth_subscription");
            assert_eq!(&notification["params"]["subscription"], id);
            notification["params"]["result"].clone()
        };
        let syncing = |current_block: &str, highest_block: &str| {
            serde_json::json!({
                "syncing": true,
                "startingBlock": "0x0",
                "currentBlock": current_block,
                "highestBlock": highest_block,
            })
        };

        let id = subscribe(&out_tx).await;
        assert_eq!(next_result(&mut out_rx, &id).await, syncing("0x0", "0x0"));
        context.blockchain.set_synced();
        assert_eq!(next_result(&mut out_rx, &id).await, Value::Bool(false));

        // A canonical head without state makes the executed head the current block.
        let head = BlockHeader {
            number: 40,
            state_root: H256::repeat_byte(1),
            ..Default::default()
        };
        let head_hash = head.hash();
        context.storage.add_block_headers(vec![head]).await.unwrap();
        let set_executed_head = async |number: u64| {
            let syncer = context.syncer.as_ref().unwrap();
            syncer.diagnostics().write().await.executed_head = number;
            context.storage.notify_sync_status_changed();
        };
        set_executed_head(20).await;
        context
            .storage
            .forkchoice_update(vec![(40, head_hash)], 40, head_hash, None, None)
            .await
            .unwrap();

        // 20 blocks behind is within the tolerance for staying synced...
        let (late_tx, mut late_rx) = tokio::sync::mpsc::channel::<String>(16);
        let late_id = subscribe(&late_tx).await;
        assert_eq!(
            next_result(&mut late_rx, &late_id).await,
            Value::Bool(false)
        );
        set_executed_head(5).await;
        assert_eq!(next_result(&mut out_rx, &id).await, syncing("0x5", "0x28"));
        // ...but not for becoming synced again.
        set_executed_head(20).await;
        let (late_tx, mut late_rx) = tokio::sync::mpsc::channel::<String>(16);
        let late_id = subscribe(&late_tx).await;
        assert_eq!(
            next_result(&mut late_rx, &late_id).await,
            syncing("0x14", "0x28")
        );
        set_executed_head(36).await;
        assert_eq!(next_result(&mut out_rx, &id).await, Value::Bool(false));
        assert!(out_rx.try_recv().is_err());

        let response = process_ws_request(
            request("eth_unsubscribe", &format!("[{id}]")),
            &context,
            &out_tx,
            &mut subscription_ids,
            &route_request,
        )
        .await
        .unwrap();
        assert_eq!(response["result"], true, "{response}");
        cancel_token.cancel();
    }

    /// `newPendingTransactions` delivers each transaction the mempool admits: its
    /// hash, or with `true` the object `eth_getTransactionByHash` returns for it.
    #[tokio::test]
    async fn ws_subscribe_new_pending_transactions_delivers_hashes_or_full_txs() {
        use ethrex_common::{
            U256,
            types::{EIP1559Transaction, EIP4844Transaction, MempoolTransaction, Transaction},
        };
        use ethrex_crypto::{Crypto, NativeCrypto};
        let storage = Store::new("temp.db", EngineType::InMemory).expect("in-memory store");
        let mut context = default_context_with_storage(storage).await;
        let subscription_manager = SubscriptionManager::spawn(context.storage.clone());
        context.ws = Some(WebSocketConfig {
            addr: "127.0.0.1:0".parse().unwrap(),
            subscription_manager: subscription_manager.clone(),
        });
        let cancel_token = CancellationToken::new();
        crate::subscription_manager::spawn_pending_transactions_feed(
            context.blockchain.mempool.subscribe_new_transactions(),
            subscription_manager,
            cancel_token.clone(),
        );
        let mut subscription_ids: Vec<String> = Vec::new();
        let route_request = |_req: RpcRequest| async move {
            panic!("eth_subscribe must not be routed");
            #[allow(unreachable_code)]
            Ok::<Value, RpcErr>(Value::Null)
        };
        let mut subscribe = async |params: &str, out_tx: &tokio::sync::mpsc::Sender<String>| {
            let request = serde_json::from_str(&format!(
                r#"{{"jsonrpc":"2.0","method":"eth_subscribe","params":{params},"id":1}}"#
            ))
            .unwrap();
            process_ws_request(
                request,
                &context,
                out_tx,
                &mut subscription_ids,
                &route_request,
            )
            .await
            .unwrap()
        };

        let (out_tx, mut out_rx) = tokio::sync::mpsc::channel::<String>(16);
        let malformed = subscribe(r#"["newPendingTransactions","x"]"#, &out_tx).await;
        assert_eq!(malformed["error"]["code"], -32602, "{malformed}");
        let mut hash_ids = Vec::new();
        for params in [
            r#"["newPendingTransactions"]"#,
            r#"["newPendingTransactions",false]"#,
            r#"["newPendingTransactions",null]"#,
        ] {
            let response = subscribe(params, &out_tx).await;
            assert!(response["result"].is_string(), "{response}");
            hash_ids.push(response["result"].clone());
        }
        let (full_out_tx, mut full_out_rx) = tokio::sync::mpsc::channel::<String>(16);
        let response = subscribe(r#"["newPendingTransactions",true]"#, &full_out_tx).await;
        let full_id = response["result"].clone();
        assert!(full_id.is_string(), "{response}");

        let secret = secp256k1::SecretKey::from_byte_array(&[0x11; 32]).unwrap();
        let sign = |mut tx: Transaction| {
            let (payload, _) = tx.signing_payload().unwrap().unwrap();
            let message = secp256k1::Message::from_digest(NativeCrypto.keccak256(&payload));
            let (recovery_id, signature) = secp256k1::SECP256K1
                .sign_ecdsa_recoverable(&message, &secret)
                .serialize_compact();
            let (r, s) = (
                U256::from_big_endian(&signature[..32]),
                U256::from_big_endian(&signature[32..]),
            );
            let y_parity = U256::from(u8::from(i32::from(recovery_id) != 0));
            match &mut tx {
                Transaction::EIP1559Transaction(tx) => {
                    (tx.signature_r, tx.signature_s, tx.signature_y_parity) = (r, s, y_parity);
                }
                Transaction::EIP4844Transaction(tx) => {
                    (tx.signature_r, tx.signature_s, tx.signature_y_parity) = (r, s, y_parity);
                }
                _ => unreachable!("only EIP-1559 and EIP-4844 test transactions"),
            }
            tx
        };
        let transactions = [
            sign(Transaction::EIP1559Transaction(EIP1559Transaction {
                chain_id: 1,
                nonce: 0,
                max_priority_fee_per_gas: 1,
                max_fee_per_gas: 2,
                gas_limit: 21_000,
                value: U256::from(3),
                ..Default::default()
            })),
            sign(Transaction::EIP4844Transaction(EIP4844Transaction {
                chain_id: 1,
                nonce: 1,
                max_priority_fee_per_gas: 1,
                max_fee_per_gas: 2,
                gas: 21_000,
                max_fee_per_blob_gas: U256::from(4),
                blob_versioned_hashes: vec![H256::repeat_byte(1)],
                ..Default::default()
            })),
        ];

        for tx in transactions {
            let hash = tx.hash(&NativeCrypto);
            let sender = tx.sender(&NativeCrypto).unwrap();
            context
                .blockchain
                .mempool
                .add_transaction(
                    hash,
                    sender,
                    MempoolTransaction::new(tx, sender),
                    None,
                    None,
                )
                .unwrap();

            let mut notified = Vec::new();
            for _ in &hash_ids {
                let notification = tokio::time::timeout(Duration::from_secs(2), out_rx.recv())
                    .await
                    .expect("timed out waiting for the notification")
                    .unwrap();
                let notification: Value = serde_json::from_str(&notification).unwrap();
                assert_eq!(notification["method"], "eth_subscription");
                assert_eq!(notification["params"]["result"], format!("{hash:#x}"));
                notified.push(notification["params"]["subscription"].clone());
            }
            for id in &hash_ids {
                assert!(notified.contains(id), "{id} not notified");
            }

            let notification = tokio::time::timeout(Duration::from_secs(2), full_out_rx.recv())
                .await
                .expect("timed out waiting for the notification")
                .unwrap();
            let notification: Value = serde_json::from_str(&notification).unwrap();
            assert_eq!(notification["params"]["subscription"], full_id);
            let by_hash = map_http_requests(
                &serde_json::from_value(serde_json::json!({
                    "jsonrpc": "2.0",
                    "id": 1,
                    "method": "eth_getTransactionByHash",
                    "params": [hash],
                }))
                .unwrap(),
                context.clone(),
            )
            .await
            .unwrap();
            assert_eq!(notification["params"]["result"], by_hash);
            assert_eq!(by_hash["hash"], format!("{hash:#x}"));
            for field in ["blockHash", "blockNumber", "transactionIndex"] {
                assert!(by_hash[field].is_null(), "{field} in {by_hash}");
            }
        }
        assert!(out_rx.try_recv().is_err());
        assert!(full_out_rx.try_recv().is_err());
        cancel_token.cancel();
    }

    #[tokio::test]
    async fn ws_subscribe_logs_filters_and_delivers() {
        use ethrex_common::types::{
            Block, BlockBody, BlockHeader, Log, Receipt, Transaction, TxType, bloom_from_logs,
        };
        let storage = Store::new("temp.db", EngineType::InMemory).expect("in-memory store");
        let mut context = default_context_with_storage(storage).await;
        let subscription_manager = SubscriptionManager::spawn(context.storage.clone());
        context.ws = Some(WebSocketConfig {
            addr: "127.0.0.1:0".parse().unwrap(),
            subscription_manager: subscription_manager.clone(),
        });
        let (out_tx, mut out_rx) = tokio::sync::mpsc::channel::<String>(16);
        let mut subscription_ids: Vec<String> = Vec::new();
        let route_request = |_req: RpcRequest| async move {
            panic!("eth_subscribe must not be routed");
            #[allow(unreachable_code)]
            Ok::<Value, RpcErr>(Value::Null)
        };
        let mut subscribe = async |params: &str| -> Value {
            let request = serde_json::from_str(&format!(
                r#"{{"jsonrpc":"2.0","method":"eth_subscribe","params":{params},"id":1}}"#
            ))
            .unwrap();
            process_ws_request(
                request,
                &context,
                &out_tx,
                &mut subscription_ids,
                &route_request,
            )
            .await
            .unwrap()
        };

        for refused in [
            r#"["logs",{"fromBlock":"pending"}]"#,
            r#"["logs",{"fromBlock":"0x0","toBlock":"pending"}]"#,
            r#"["logs",{"fromBlock":"safe"}]"#,
            r#"["logs",{"fromBlock":"0x1","toBlock":"finalized"}]"#,
            r#"["logs",{"fromBlock":"0x2","toBlock":"0x1"}]"#,
            r#"["logs",{"toBlock":"0x1"}]"#,
            r#"["logs",{"blockHash":"0x0000000000000000000000000000000000000000000000000000000000000001"}]"#,
            r#"["logs",{"address":"0x12"}]"#,
            r#"["logs","0x1"]"#,
            r#"["logs",{"topics":[null,null,null,null,null]}]"#,
        ] {
            let response = subscribe(refused).await;
            assert_eq!(
                response["error"]["code"], -32602,
                "for {refused}: {response}"
            );
        }
        for accepted in [
            r#"["logs"]"#,
            r#"["logs",null]"#,
            r#"["logs",{}]"#,
            r#"["logs",{"fromBlock":"earliest","toBlock":"latest"}]"#,
            r#"["logs",{"fromBlock":"0x1","toBlock":"0x1"}]"#,
        ] {
            let response = subscribe(accepted).await;
            assert!(response["result"].is_string(), "for {accepted}: {response}");
        }
        // go-ethereum's `ethclient` sends an unset range as fromBlock 0x0, toBlock latest.
        let response = subscribe(
            r#"["logs",{"fromBlock":"0x0","toBlock":"latest","address":["0x0000000000000000000000000000000000000002"],"topics":[null,["0x0000000000000000000000000000000000000000000000000000000000000007"]]}]"#,
        )
        .await;
        let id = response["result"].clone();
        assert!(id.is_string(), "{response}");
        let response = subscribe(r#"["logs",{"fromBlock":"0x2"}]"#).await;
        let later_id = response["result"].clone();
        assert!(later_id.is_string(), "{response}");

        let log = |address: u64, topics: &[u64]| Log {
            address: H160::from_low_u64_be(address),
            topics: topics
                .iter()
                .map(|t| ethrex_common::H256::from_low_u64_be(*t))
                .collect(),
            data: Default::default(),
        };
        let logs = vec![log(1, &[0, 7]), log(2, &[0, 8]), log(2, &[0, 7])];
        let block = Block::new(
            BlockHeader {
                number: 1,
                logs_bloom: bloom_from_logs(&logs, &ethrex_crypto::NativeCrypto),
                ..Default::default()
            },
            BlockBody {
                transactions: vec![Transaction::LegacyTransaction(Default::default())],
                ommers: Default::default(),
                withdrawals: Default::default(),
            },
        );
        let header = block.header.clone();
        context.storage.add_block(block).await.unwrap();
        context
            .storage
            .add_receipts(
                header.hash(),
                vec![Receipt::new(TxType::Legacy, true, 21_000, logs)],
            )
            .await
            .unwrap();
        subscription_manager.new_head(header.clone()).unwrap();

        // Waits for the actor to handle the head.
        subscription_manager
            .unsubscribe(String::new())
            .await
            .unwrap();
        let mut matched = Vec::new();
        while let Ok(entry) = out_rx.try_recv() {
            for notification in entry.split('\n') {
                let notification: Value = serde_json::from_str(notification).unwrap();
                if notification["params"]["subscription"] == id {
                    matched.push(notification["params"]["result"].clone());
                }
                assert_ne!(notification["params"]["subscription"], later_id);
            }
        }
        assert_eq!(matched.len(), 1, "{matched:?}");
        assert_eq!(matched[0]["logIndex"], "0x2");
        assert_eq!(matched[0]["blockHash"], format!("{:#x}", header.hash()));
        assert_eq!(matched[0]["removed"], false);
    }

    /// WebSocket subscriptions live in the `eth` namespace and must obey the
    /// same `--http.api` allowlist as regular `eth_*` requests. A node started
    /// without `eth` in the allowlist must not serve `eth_subscribe` over WS.
    #[tokio::test]
    async fn ws_subscribe_blocked_when_eth_namespace_disabled() {
        let body = r#"{"jsonrpc":"2.0","method":"eth_subscribe","params":["newHeads"],"id":1}"#;
        let request: RpcRequest = serde_json::from_str(body).unwrap();
        let mut storage =
            Store::new("temp.db", EngineType::InMemory).expect("Failed to create test DB");
        storage
            .set_chain_config(&example_chain_config())
            .await
            .unwrap();
        let mut context = default_context_with_storage(storage).await;
        // Allow everything except `eth` so the WS path is the only thing under test.
        let mut without_eth: HashSet<RpcNamespace> = crate::test_utils::all_namespaces_for_tests();
        without_eth.remove(&RpcNamespace::Eth);
        context.allowed_namespaces = Arc::new(without_eth);

        let (out_tx, _out_rx) = tokio::sync::mpsc::channel::<String>(1);
        let mut subscription_ids: Vec<String> = Vec::new();
        let route_request = |_req: RpcRequest| async move {
            panic!(
                "route_request must not be called for eth_subscribe when the namespace is disabled"
            );
            #[allow(unreachable_code)]
            Ok::<Value, RpcErr>(Value::Null)
        };

        let response = process_ws_request(
            request,
            &context,
            &out_tx,
            &mut subscription_ids,
            &route_request,
        )
        .await
        .expect("process_ws_request should return an error response");

        let err = response.get("error").expect("expected error field");
        assert_eq!(
            err.get("code").and_then(|v| v.as_i64()),
            Some(-32601),
            "expected MethodNotFound (-32601), got {response}"
        );
        assert!(
            subscription_ids.is_empty(),
            "no subscription should have been registered"
        );
    }

    /// On a normally-configured node `engine` is simply absent from the
    /// allowlist, so this is the path every real `engine_*` call over HTTP takes.
    /// It must point at the authenticated port rather than at `--http.api`, which
    /// refuses `engine`.
    #[tokio::test]
    async fn engine_namespace_on_http_points_at_the_authenticated_port() {
        let body = r#"{"jsonrpc":"2.0","method":"engine_forkchoiceUpdatedV3","params":[],"id":1}"#;
        let request: RpcRequest = serde_json::from_str(body).unwrap();
        let mut storage =
            Store::new("temp.db", EngineType::InMemory).expect("Failed to create test DB");
        storage
            .set_chain_config(&example_chain_config())
            .await
            .unwrap();
        let mut context = default_context_with_storage(storage).await;
        context.allowed_namespaces = Arc::new(crate::DEFAULT_HTTP_API.iter().copied().collect());

        let result = map_http_requests(&request, context.clone()).await;
        match result {
            Err(RpcErr::MethodNotServedHere { method, reason }) => {
                assert_eq!(method, "engine_forkchoiceUpdatedV3");
                assert!(
                    reason.contains("--authrpc.port"),
                    "points at the authenticated port: {reason}"
                );
                assert!(
                    !reason.contains("--http.api"),
                    "must not send the caller to a flag that rejects `engine`: {reason}"
                );
            }
            other => panic!("expected MethodNotServedHere, got {other:?}"),
        }
    }

    /// The Engine namespace must never be served over the public HTTP endpoint,
    /// even if an operator passes `engine` to `--http.api` (the CLI rejects it,
    /// but defense-in-depth: the dispatcher still refuses).
    #[tokio::test]
    async fn engine_namespace_rejected_on_http() {
        let body = r#"{"jsonrpc":"2.0","method":"engine_forkchoiceUpdatedV3","params":[],"id":1}"#;
        let request: RpcRequest = serde_json::from_str(body).unwrap();
        let mut storage =
            Store::new("temp.db", EngineType::InMemory).expect("Failed to create test DB");
        storage
            .set_chain_config(&example_chain_config())
            .await
            .unwrap();
        let mut context = default_context_with_storage(storage).await;
        let mut all_with_engine: HashSet<RpcNamespace> =
            crate::test_utils::all_namespaces_for_tests();
        all_with_engine.insert(RpcNamespace::Engine);
        context.allowed_namespaces = Arc::new(all_with_engine);

        let result = map_http_requests(&request, context.clone()).await;
        match result {
            Err(RpcErr::MethodNotServedHere { method, reason }) => {
                assert_eq!(method, "engine_forkchoiceUpdatedV3");
                assert!(
                    reason.contains("--authrpc.port"),
                    "points at the authenticated port: {reason}"
                );
            }
            other => panic!("expected MethodNotServedHere, got {other:?}"),
        }
    }

    // Maps string rpc response to RpcSuccessResponse as serde Value
    // This is used to avoid failures due to field order and allow easier string comparisons for responses
    fn to_rpc_response_success_value(str: &str) -> serde_json::Value {
        serde_json::to_value(serde_json::from_str::<RpcSuccessResponse>(str).unwrap()).unwrap()
    }

    #[tokio::test]
    async fn admin_nodeinfo_request() {
        let body = r#"{"jsonrpc":"2.0", "method":"admin_nodeInfo", "params":[], "id":1}"#;
        let request: RpcRequest = serde_json::from_str(body).unwrap();
        let mut storage =
            Store::new("temp.db", EngineType::InMemory).expect("Failed to create test DB");
        storage
            .set_chain_config(&example_chain_config())
            .await
            .unwrap();
        let context = default_context_with_storage(storage).await;
        let (local_p2p_node, enr_url) = {
            let guard = context.node_data.shared_local_node.read().unwrap();
            let node = guard.node.clone();
            let enr_url = guard.record.enr_url().unwrap();
            (node, enr_url)
        };
        let result = map_http_requests(&request, context.clone()).await;
        let rpc_response = rpc_response(request.id, result).unwrap();
        let blob_schedule = serde_json::json!({
            "cancun": { "baseFeeUpdateFraction": 3338477, "max": 6, "target": 3,  },
            "prague": { "baseFeeUpdateFraction": 5007716, "max": 9, "target": 6,  },
            "osaka": { "baseFeeUpdateFraction": 5007716, "max": 9, "target": 6,  },
            "bpo1": { "baseFeeUpdateFraction": 8346193, "max": 15, "target": 10,  },
            "bpo2": { "baseFeeUpdateFraction": 11684671, "max": 21, "target": 14,  },
        });
        // Both genesis and head resolve to the default BlockHeader (number 0).
        let default_hash = BlockHeader::default().hash();
        let json = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 1,
            "result": {
                "enode": "enode://d860a01f9722d78051619d1e2351aba3f43f943f6f00718d1b9baa4101932a1f5011f16bb2b1bb35db20d6fe28fa0bf09636d26a87d31de9ec6203eeedb1f666@127.0.0.1:30303",
                "enr": enr_url,
                "id": hex::encode(keccak_hash(local_p2p_node.public_key)),
                "ip": "127.0.0.1",
                "listenAddr": "127.0.0.1:30303",
                "name": "ethrex/v0.1.0-test-abcd1234/x86_64-unknown-linux/rustc-v1.70.0",
                "ports": {
                    "discovery": 30303,
                    "listener": 30303
                },
                "protocols": {
                    "eth": {
                        "network": 3151908,
                        "genesis": default_hash,
                        "config": {
                            "chainId": 3151908,
                            "homesteadBlock": 0,
                            "daoForkBlock": null,
                            "daoForkSupport": false,
                            "eip150Block": 0,
                            "eip155Block": 0,
                            "eip158Block": 0,
                            "byzantiumBlock": 0,
                            "constantinopleBlock": 0,
                            "petersburgBlock": 0,
                            "istanbulBlock": 0,
                            "muirGlacierBlock": null,
                            "berlinBlock": 0,
                            "londonBlock": 0,
                            "arrowGlacierBlock": null,
                            "grayGlacierBlock": null,
                            "mergeNetsplitBlock": 0,
                            "shanghaiTime": 0,
                            "cancunTime": 0,
                            "pragueTime": 1718232101,
                            "verkleTime": null,
                            "osakaTime": null,
                            "bpo1Time": null,
                            "bpo2Time": null,
                            "bpo3Time": null,
                            "bpo4Time": null,
                            "bpo5Time": null,
                            "amsterdamTime": null,
                            "hegotaTime": null,
                            "lstarTime": null,
                            "terminalTotalDifficulty": "0x0",
                            "terminalTotalDifficultyPassed": true,
                            "blobSchedule": blob_schedule,
                            "depositContractAddress": H160::from_str("0x00000000219ab540356cbb839cbe05303d7705fa").unwrap(),
                            "enableVerkleAtGenesis": false,
                        },
                        "head": default_hash,
                    }
                },
            }
        });
        let expected_response = to_rpc_response_success_value(&json.to_string());
        assert_eq!(rpc_response.to_string(), expected_response.to_string())
    }

    // Reads genesis file taken from https://github.com/ethereum/execution-apis/blob/main/tests/genesis.json
    fn read_execution_api_genesis_file() -> Genesis {
        let file = File::open("../../../fixtures/genesis/execution-api.json")
            .expect("Failed to open genesis file");
        let reader = BufReader::new(file);
        serde_json::from_reader(reader).expect("Failed to deserialize genesis file")
    }

    #[tokio::test]
    async fn create_access_list_simple_transfer() {
        // Create Request
        // Request taken from https://github.com/ethereum/execution-apis/blob/main/tests/eth_createAccessList/create-al-value-transfer.io
        let body = r#"{"jsonrpc":"2.0","id":1,"method":"eth_createAccessList","params":[{"from":"0x0c2c51a0990aee1d73c1228de158688341557508","nonce":"0x0","to":"0x0100000000000000000000000000000000000000","value":"0xa"},"0x00"]}"#;
        let request: RpcRequest = serde_json::from_str(body).unwrap();
        // Setup initial storage
        let mut storage =
            Store::new("temp.db", EngineType::InMemory).expect("Failed to create test DB");
        let genesis = read_execution_api_genesis_file();
        storage
            .add_initial_state(genesis)
            .await
            .expect("Failed to add genesis block to DB");
        // Process request
        let context = default_context_with_storage(storage).await;
        let result = map_http_requests(&request, context.clone()).await;
        let response = rpc_response(request.id, result).unwrap();
        let expected_response = to_rpc_response_success_value(
            r#"{"jsonrpc":"2.0","id":1,"result":{"accessList":[],"gasUsed":"0x5208"}}"#,
        );
        assert_eq!(response.to_string(), expected_response.to_string());
    }

    fn example_chain_config() -> ChainConfig {
        ChainConfig {
            chain_id: 3151908_u64,
            homestead_block: Some(0),
            eip150_block: Some(0),
            eip155_block: Some(0),
            eip158_block: Some(0),
            byzantium_block: Some(0),
            constantinople_block: Some(0),
            petersburg_block: Some(0),
            istanbul_block: Some(0),
            berlin_block: Some(0),
            london_block: Some(0),
            merge_netsplit_block: Some(0),
            shanghai_time: Some(0),
            cancun_time: Some(0),
            prague_time: Some(1718232101),
            terminal_total_difficulty: Some(0),
            terminal_total_difficulty_passed: true,
            deposit_contract_address: H160::from_str("0x00000000219ab540356cbb839cbe05303d7705fa")
                .unwrap(),
            ..Default::default()
        }
    }

    /// Tests that admin_nodeInfo doesn't fail when terminal_total_difficulty
    /// exceeds u64::MAX. Before the fix, serde_json::to_value() would return
    /// "number out of range" because Value::Number can only hold u64/i64/f64.
    #[tokio::test]
    async fn admin_nodeinfo_large_terminal_total_difficulty() {
        // Mainnet's terminal_total_difficulty: 58_750_000_000_000_000_000_000
        // This exceeds u64::MAX (~1.8e19) and triggers the bug with serde_json::to_value().
        let mainnet_ttd: u128 = 58_750_000_000_000_000_000_000;

        let body = r#"{"jsonrpc":"2.0", "method":"admin_nodeInfo", "params":[], "id":1}"#;
        let request: RpcRequest = serde_json::from_str(body).unwrap();
        let mut storage =
            Store::new("temp.db", EngineType::InMemory).expect("Failed to create test DB");
        let mut config = example_chain_config();
        config.terminal_total_difficulty = Some(mainnet_ttd);
        storage.set_chain_config(&config).await.unwrap();
        let context = default_context_with_storage(storage).await;

        let result = map_http_requests(&request, context.clone()).await;
        assert!(
            result.is_ok(),
            "admin_nodeInfo should not fail with large terminal_total_difficulty"
        );

        let value = result.unwrap();
        let ttd = value
            .pointer("/protocols/eth/config/terminalTotalDifficulty")
            .expect("terminalTotalDifficulty should be present in response");
        // Serialized as a hex string to avoid serde_json Value::Number u64 limitation.
        assert_eq!(ttd.as_str().unwrap(), "0xc70d808a128d7380000");
    }

    #[tokio::test]
    async fn net_version_test() {
        let body = r#"{"jsonrpc":"2.0","method":"net_version","params":[],"id":67}"#;
        let request: RpcRequest = serde_json::from_str(body).expect("serde serialization failed");
        // Setup initial storage
        let mut storage =
            Store::new("temp.db", EngineType::InMemory).expect("Failed to create test DB");
        storage
            .set_chain_config(&example_chain_config())
            .await
            .unwrap();
        let chain_id = storage.get_chain_config().chain_id.to_string();
        let context = default_context_with_storage(storage).await;
        // Process request
        let result = map_http_requests(&request, context.clone()).await;
        let response = rpc_response(request.id, result).unwrap();
        let expected_response_string =
            format!(r#"{{"id":67,"jsonrpc": "2.0","result": "{chain_id}"}}"#);
        let expected_response = to_rpc_response_success_value(&expected_response_string);
        assert_eq!(response.to_string(), expected_response.to_string());
    }

    #[tokio::test]
    async fn net_listening_test() {
        let body = r#"{"jsonrpc":"2.0","method":"net_listening","params":[],"id":67}"#;
        let request: RpcRequest = serde_json::from_str(body).expect("serde serialization failed");
        let mut storage =
            Store::new("temp.db", EngineType::InMemory).expect("Failed to create test DB");
        storage
            .set_chain_config(&example_chain_config())
            .await
            .unwrap();
        let context = default_context_with_storage(storage).await;
        let result = map_http_requests(&request, context.clone()).await;
        let response = rpc_response(request.id, result).unwrap();
        let expected_response =
            to_rpc_response_success_value(r#"{"id":67,"jsonrpc": "2.0","result": true}"#);
        assert_eq!(response.to_string(), expected_response.to_string());
    }

    #[tokio::test]
    async fn eth_config_request_cancun_with_prague_scheduled() {
        let body = r#"{"jsonrpc":"2.0", "method":"eth_config", "params":[], "id":1}"#;
        let request: RpcRequest = serde_json::from_str(body).unwrap();
        let storage = Store::new_from_genesis(
            Path::new("temp.db"),
            EngineType::InMemory,
            "../../../cmd/ethrex/networks/hoodi/genesis.json",
        )
        .await
        .expect("Failed to create test DB");
        let context = default_context_with_storage(storage).await;
        let result = map_http_requests(&request, context.clone()).await;
        let rpc_response = rpc_response(request.id, result).unwrap();
        let json = serde_json::json!({
            "id": 1,
            "jsonrpc": "2.0",
            "result": {
                "current": {
                    "activationTime": 0,
                    "blobSchedule": {
                        "baseFeeUpdateFraction": 3338477,
                        "max": 6,
                        "target": 3
                    },
                    "chainId": "0x88bb0",
                    "forkId": "0xbef71d30",
                    "precompiles": {
                        "BLAKE2F": "0x0000000000000000000000000000000000000009",
                        "BN254_ADD": "0x0000000000000000000000000000000000000006",
                        "BN254_MUL": "0x0000000000000000000000000000000000000007",
                        "BN254_PAIRING": "0x0000000000000000000000000000000000000008",
                        "ECREC": "0x0000000000000000000000000000000000000001",
                        "ID": "0x0000000000000000000000000000000000000004",
                        "KZG_POINT_EVALUATION": "0x000000000000000000000000000000000000000a",
                        "MODEXP": "0x0000000000000000000000000000000000000005",
                        "RIPEMD160": "0x0000000000000000000000000000000000000003",
                        "SHA256": "0x0000000000000000000000000000000000000002"
                    },
                    "systemContracts": {
                        "BEACON_ROOTS_ADDRESS": "0x000f3df6d732807ef1319fb7b8bb8522d0beac02"
                    }
                },
                "next": {
                    "activationTime": 1742999832,
                    "blobSchedule": {
                        "baseFeeUpdateFraction": 5007716,
                        "max": 9,
                        "target": 6
                    },
                    "chainId": "0x88bb0",
                    "forkId": "0x0929e24e",
                    "precompiles": {
                        "BLAKE2F": "0x0000000000000000000000000000000000000009",
                        "BLS12_G1ADD": "0x000000000000000000000000000000000000000b",
                        "BLS12_G1MSM": "0x000000000000000000000000000000000000000c",
                        "BLS12_G2ADD": "0x000000000000000000000000000000000000000d",
                        "BLS12_G2MSM": "0x000000000000000000000000000000000000000e",
                        "BLS12_MAP_FP2_TO_G2": "0x0000000000000000000000000000000000000011",
                        "BLS12_MAP_FP_TO_G1": "0x0000000000000000000000000000000000000010",
                        "BLS12_PAIRING_CHECK": "0x000000000000000000000000000000000000000f",
                        "BN254_ADD": "0x0000000000000000000000000000000000000006",
                        "BN254_MUL": "0x0000000000000000000000000000000000000007",
                        "BN254_PAIRING": "0x0000000000000000000000000000000000000008",
                        "ECREC": "0x0000000000000000000000000000000000000001",
                        "ID": "0x0000000000000000000000000000000000000004",
                        "KZG_POINT_EVALUATION": "0x000000000000000000000000000000000000000a",
                        "MODEXP": "0x0000000000000000000000000000000000000005",
                        "RIPEMD160": "0x0000000000000000000000000000000000000003",
                        "SHA256": "0x0000000000000000000000000000000000000002"
                    },
                    "systemContracts": {
                        "BEACON_ROOTS_ADDRESS": "0x000f3df6d732807ef1319fb7b8bb8522d0beac02",
                        "CONSOLIDATION_REQUEST_PREDEPLOY_ADDRESS": "0x0000bbddc7ce488642fb579f8b00f3a590007251",
                        "DEPOSIT_CONTRACT_ADDRESS": "0x00000000219ab540356cbb839cbe05303d7705fa",
                        "HISTORY_STORAGE_ADDRESS": "0x0000f90827f1c53a10cb7a02335b175320002935",
                        "WITHDRAWAL_REQUEST_PREDEPLOY_ADDRESS": "0x00000961ef480eb55e80d19ad83579a64c007002"
                    }
                },
                "last": {
                    "activationTime": 1797361944,
                    "blobSchedule": {
                        "baseFeeUpdateFraction": 11684671,
                        "max": 21,
                        "target": 14,
                    },
                    "chainId": "0x88bb0",
                    "forkId": "0x3ae0b2e6",
                    "precompiles": {
                        "BLAKE2F": "0x0000000000000000000000000000000000000009",
                        "BLS12_G1ADD": "0x000000000000000000000000000000000000000b",
                        "BLS12_G1MSM": "0x000000000000000000000000000000000000000c",
                        "BLS12_G2ADD": "0x000000000000000000000000000000000000000d",
                        "BLS12_G2MSM": "0x000000000000000000000000000000000000000e",
                        "BLS12_MAP_FP2_TO_G2": "0x0000000000000000000000000000000000000011",
                        "BLS12_MAP_FP_TO_G1": "0x0000000000000000000000000000000000000010",
                        "BLS12_PAIRING_CHECK": "0x000000000000000000000000000000000000000f",
                        "BN254_ADD": "0x0000000000000000000000000000000000000006",
                        "BN254_MUL": "0x0000000000000000000000000000000000000007",
                        "BN254_PAIRING": "0x0000000000000000000000000000000000000008",
                        "ECREC": "0x0000000000000000000000000000000000000001",
                        "ID": "0x0000000000000000000000000000000000000004",
                        "KZG_POINT_EVALUATION": "0x000000000000000000000000000000000000000a",
                        "MODEXP": "0x0000000000000000000000000000000000000005",
                        "P256VERIFY":"0x0000000000000000000000000000000000000100",
                        "RIPEMD160": "0x0000000000000000000000000000000000000003",
                        "SHA256": "0x0000000000000000000000000000000000000002"
                    },
                    "systemContracts": {
                        "BEACON_ROOTS_ADDRESS": "0x000f3df6d732807ef1319fb7b8bb8522d0beac02",
                        "BUILDER_DEPOSIT_CONTRACT_ADDRESS": "0x0000bff46984e3725691fa540a8c7589300d8282",
                        "BUILDER_EXIT_CONTRACT_ADDRESS": "0x000064d678505ad48f8ccb093bc65613800e8282",
                        "CONSOLIDATION_REQUEST_PREDEPLOY_ADDRESS": "0x0000bbddc7ce488642fb579f8b00f3a590007251",
                        "DEPOSIT_CONTRACT_ADDRESS": "0x00000000219ab540356cbb839cbe05303d7705fa",
                        "HISTORY_STORAGE_ADDRESS": "0x0000f90827f1c53a10cb7a02335b175320002935",
                        "WITHDRAWAL_REQUEST_PREDEPLOY_ADDRESS": "0x00000961ef480eb55e80d19ad83579a64c007002"
                    }
                },
            }
        });
        let expected_response = to_rpc_response_success_value(&json.to_string());
        assert_eq!(rpc_response.to_string(), expected_response.to_string())
    }

    fn web3_sha3_request(params: &str) -> RpcRequest {
        serde_json::from_str(&format!(
            r#"{{"jsonrpc":"2.0","method":"web3_sha3","params":{params},"id":1}}"#
        ))
        .unwrap()
    }

    #[test]
    fn web3_sha3_hashes_with_keccak() {
        for (params, hash) in [
            (
                r#"["0x68656c6c6f20776f726c64"]"#,
                "0x47173285a8d7341e5e972fc677286384f802f8ef42a5ec5f03bbfa254cb01fad",
            ),
            (
                r#"["0x"]"#,
                "0xc5d2460186f7233c927e7db2dcc703c0e500b653ca82273b7bfad8045d85a470",
            ),
        ] {
            assert_eq!(
                web3_sha3(&web3_sha3_request(params)).unwrap(),
                Value::String(hash.to_owned()),
                "{params}"
            );
        }
    }

    #[test]
    fn web3_sha3_rejects_invalid_params() {
        for params in [
            "[]",
            r#"["0x00","0x00"]"#,
            r#"["68656c6c6f"]"#,
            r#"["0x123"]"#,
            r#"["0xzz"]"#,
            "[1]",
        ] {
            let result = web3_sha3(&web3_sha3_request(params));
            assert!(
                matches!(result, Err(RpcErr::InvalidParams(_))),
                "{params} gave {result:?}"
            );
        }
    }

    fn http_get_ping(addr: SocketAddr, io_timeout: Duration) -> std::io::Result<String> {
        use std::io::{Read, Write};

        let mut stream = std::net::TcpStream::connect_timeout(&addr, io_timeout)?;
        stream.set_read_timeout(Some(io_timeout))?;
        stream.set_write_timeout(Some(io_timeout))?;
        stream.write_all(b"GET /ping HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")?;
        let mut resp = String::new();
        stream.read_to_string(&mut resp)?;
        Ok(resp)
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn serve_authrpc_isolated_stays_responsive_when_main_runtime_is_blocked() {
        use std::sync::Barrier;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let router = Router::new().route(
            "/ping",
            axum::routing::get(|| async {
                let name = std::thread::current()
                    .name()
                    .unwrap_or_default()
                    .to_string();
                assert!(
                    name.starts_with("authrpc-worker"),
                    "Auth-RPC handler ran on unexpected thread: {name}"
                );
                "ok"
            }),
        );
        let cancel = CancellationToken::new();
        let server_task = tokio::spawn(serve_authrpc_isolated(
            listener,
            router,
            cancel.clone(),
            AuthRpcClassifierGate::new(),
        ));

        // Wait until the dedicated Auth-RPC runtime has actually handled an HTTP request,
        // not merely bound the socket.
        let mut ready = false;
        for _ in 0..50 {
            let probe = tokio::task::spawn_blocking(move || {
                http_get_ping(addr, Duration::from_millis(100))
            })
            .await
            .unwrap();
            if let Ok(resp) = probe
                && resp.starts_with("HTTP/1.1 200 OK")
                && resp.ends_with("ok")
            {
                ready = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(ready, "isolated Auth-RPC server did not serve HTTP /ping");

        // Saturate every worker on the main 2-thread Tokio runtime for 300 ms while an
        // external probe sends an HTTP request to Auth-RPC.
        let barrier = Arc::new(Barrier::new(3));
        let mut blockers = Vec::new();
        for _ in 0..2 {
            let b = Arc::clone(&barrier);
            blockers.push(tokio::spawn(async move {
                b.wait();
                std::thread::sleep(Duration::from_millis(300));
            }));
        }

        let probe_barrier = Arc::clone(&barrier);
        let probe = std::thread::spawn(move || {
            probe_barrier.wait();
            let start = std::time::Instant::now();
            let resp = http_get_ping(addr, Duration::from_millis(150)).unwrap();
            (start.elapsed(), resp)
        });

        let (elapsed, resp) = tokio::task::spawn_blocking(move || probe.join().unwrap())
            .await
            .unwrap();
        for b in blockers {
            b.await.unwrap();
        }
        assert!(
            resp.starts_with("HTTP/1.1 200 OK") && resp.ends_with("ok"),
            "unexpected Auth-RPC response: {resp:?}"
        );
        assert!(
            elapsed < Duration::from_millis(150),
            "Auth-RPC stalled behind blocked main Tokio runtime: {elapsed:?}"
        );

        cancel.cancel();
        let res = tokio::time::timeout(Duration::from_secs(5), server_task)
            .await
            .expect("Auth-RPC server did not shut down cleanly")
            .expect("server task panicked");
        assert!(
            res.is_ok(),
            "serve_authrpc_isolated returned error: {res:?}"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn serve_authrpc_isolated_forces_shutdown_when_client_stalls() {
        use std::io::Write;
        use std::sync::atomic::{AtomicBool, Ordering};

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handler_entered = Arc::new(AtomicBool::new(false));
        let entered_clone = Arc::clone(&handler_entered);
        let router = Router::new()
            .route("/ping", axum::routing::get(|| async { "ok" }))
            .route(
                "/stall",
                axum::routing::get(move || {
                    let entered = Arc::clone(&entered_clone);
                    async move {
                        entered.store(true, Ordering::Release);
                        std::future::pending::<&'static str>().await
                    }
                }),
            );

        let cancel = CancellationToken::new();
        let server_task = tokio::spawn(serve_authrpc_isolated_with_timeouts(
            listener,
            router,
            cancel.clone(),
            AuthRpcClassifierGate::new(),
            Duration::from_millis(150),
            ClassifierDrainTimeouts::with_drain(Duration::from_millis(150)),
            Duration::from_millis(500),
        ));

        // Confirm HTTP readiness before opening the stalled request.
        for _ in 0..50 {
            if let Ok(resp) =
                tokio::task::spawn_blocking(move || http_get_ping(addr, Duration::from_millis(100)))
                    .await
                    .unwrap()
                && resp.starts_with("HTTP/1.1 200 OK")
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        // Open an in-flight HTTP request that never finishes.
        let mut stalled_client =
            std::net::TcpStream::connect_timeout(&addr, Duration::from_millis(100)).unwrap();
        stalled_client
            .write_all(b"GET /stall HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .unwrap();
        for _ in 0..50 {
            if handler_entered.load(Ordering::Acquire) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(
            handler_entered.load(Ordering::Acquire),
            "stalled handler never started"
        );

        cancel.cancel();
        let res = tokio::time::timeout(Duration::from_secs(2), server_task)
            .await
            .expect("Auth-RPC shutdown hung on stalled client")
            .expect("server task panicked");
        assert!(res.is_ok());
        drop(stalled_client);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn serve_authrpc_isolated_drains_classifier_tasks_before_exit() {
        use std::sync::atomic::{AtomicBool, Ordering};

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let classifier_gate = AuthRpcClassifierGate::new();
        let classifier_finished = Arc::new(AtomicBool::new(false));
        let (release_tx, release_rx) = oneshot::channel::<()>();
        let release_rx = Arc::new(Mutex::new(Some(release_rx)));

        let handler_gate = classifier_gate.clone();
        let handler_finished = Arc::clone(&classifier_finished);
        let router = Router::new().route(
            "/ping",
            axum::routing::get(move || {
                let gate = handler_gate.clone();
                let finished = Arc::clone(&handler_finished);
                let rx_slot = Arc::clone(&release_rx);
                async move {
                    if let Some(rx) = rx_slot.lock().unwrap().take() {
                        let (token, force_cancel) = gate
                            .try_reserve()
                            .expect("classifier gate open during request");
                        tokio::spawn(async move {
                            let _token = token;
                            tokio::select! {
                                biased;
                                () = force_cancel.cancelled() => {}
                                _ = rx => {
                                    finished.store(true, Ordering::Release);
                                }
                            }
                        });
                    }
                    "ok"
                }
            }),
        );

        let cancel = CancellationToken::new();
        let post_shutdown_gate = classifier_gate.clone();
        let server_task = tokio::spawn(serve_authrpc_isolated_with_timeouts(
            listener,
            router,
            cancel.clone(),
            classifier_gate,
            Duration::from_secs(1),
            ClassifierDrainTimeouts::with_drain(Duration::from_secs(2)),
            Duration::from_secs(1),
        ));

        let mut served = false;
        for _ in 0..50 {
            if let Ok(resp) =
                tokio::task::spawn_blocking(move || http_get_ping(addr, Duration::from_millis(100)))
                    .await
                    .unwrap()
                && resp.starts_with("HTTP/1.1 200 OK")
            {
                served = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(served, "Auth-RPC server did not serve /ping");

        // Signal shutdown after the HTTP request has completed, while the detached
        // classifier task is still waiting on its simulated block executor.
        cancel.cancel();
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(
            !server_task.is_finished(),
            "Auth-RPC exited before draining tracked classifier task"
        );
        // Once Auth-RPC closes its gate for draining, late handlers must not be able to
        // reserve new classifier slots.
        assert!(
            post_shutdown_gate.try_reserve().is_none(),
            "classifier gate must reject new reservations during shutdown drain"
        );

        // Complete the simulated block execution and verify the classifier runs to
        // completion before the dedicated Auth-RPC runtime shuts down.
        let _ = release_tx.send(());
        let res = tokio::time::timeout(Duration::from_secs(2), server_task)
            .await
            .expect("Auth-RPC server did not finish after classifier completed")
            .expect("server task panicked");
        assert!(res.is_ok());
        assert!(
            classifier_finished.load(Ordering::Acquire),
            "tracked classifier task did not complete before Auth-RPC shutdown"
        );
    }

    /// Shared state of [`HeldWriteBackend`].
    #[derive(Default)]
    struct HeldWrite {
        /// Key of the `HEADERS` row whose write batch is held at commit.
        target_header_key: Mutex<Option<Vec<u8>>>,
        /// Told when the held commit is reached; the commit then waits on the receiver.
        hold: Mutex<Option<(oneshot::Sender<()>, std::sync::mpsc::Receiver<()>)>>,
        /// Told when the final flush starts.
        flush_entered: Mutex<Option<oneshot::Sender<()>>>,
        /// Ordering of the held write landing and the final flush.
        events: Mutex<Vec<&'static str>>,
    }

    impl fmt::Debug for HeldWrite {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("HeldWrite")
        }
    }

    /// In-memory backend whose write of one chosen block is held at commit until the
    /// test releases it, and whose `flush` (the last step of `Store::shutdown`) is
    /// recorded, so a test can order a real store write against the final flush.
    #[derive(Debug)]
    struct HeldWriteBackend {
        inner: ethrex_storage::backend::in_memory::InMemoryBackend,
        state: Arc<HeldWrite>,
    }

    struct HeldWriteBatch {
        inner: Box<dyn ethrex_storage::api::StorageWriteBatch + 'static>,
        state: Arc<HeldWrite>,
        writes_target: bool,
    }

    impl ethrex_storage::api::StorageWriteBatch for HeldWriteBatch {
        fn put_batch(
            &mut self,
            table: &'static str,
            batch: Vec<(Vec<u8>, Vec<u8>)>,
        ) -> Result<(), ethrex_storage::error::StoreError> {
            if table == ethrex_storage::api::tables::HEADERS {
                let target = self.state.target_header_key.lock().unwrap();
                if let Some(target) = target.as_ref() {
                    self.writes_target |= batch.iter().any(|(key, _)| key == target);
                }
            }
            self.inner.put_batch(table, batch)
        }

        fn delete(
            &mut self,
            table: &'static str,
            key: &[u8],
        ) -> Result<(), ethrex_storage::error::StoreError> {
            self.inner.delete(table, key)
        }

        fn delete_range(
            &mut self,
            table: &'static str,
            start: &[u8],
            end: &[u8],
        ) -> Result<(), ethrex_storage::error::StoreError> {
            self.inner.delete_range(table, start, end)
        }

        fn merge(
            &mut self,
            table: &'static str,
            key: &[u8],
            operand: &[u8],
        ) -> Result<(), ethrex_storage::error::StoreError> {
            self.inner.merge(table, key, operand)
        }

        fn commit(&mut self) -> Result<(), ethrex_storage::error::StoreError> {
            if !self.writes_target {
                return self.inner.commit();
            }
            let hold = self.state.hold.lock().unwrap().take();
            if let Some((entered, release)) = hold {
                let _ = entered.send(());
                let _ = release.recv();
            }
            self.inner.commit()?;
            self.state.events.lock().unwrap().push("stash write landed");
            Ok(())
        }
    }

    impl ethrex_storage::api::StorageBackend for HeldWriteBackend {
        fn clear_table(
            &self,
            table: &'static str,
        ) -> Result<(), ethrex_storage::error::StoreError> {
            self.inner.clear_table(table)
        }

        fn begin_read(
            &self,
        ) -> Result<Arc<dyn ethrex_storage::api::StorageReadView>, ethrex_storage::error::StoreError>
        {
            self.inner.begin_read()
        }

        fn begin_write(
            &self,
        ) -> Result<
            Box<dyn ethrex_storage::api::StorageWriteBatch + 'static>,
            ethrex_storage::error::StoreError,
        > {
            Ok(Box::new(HeldWriteBatch {
                inner: self.inner.begin_write()?,
                state: Arc::clone(&self.state),
                writes_target: false,
            }))
        }

        fn begin_locked(
            &self,
            table_name: &'static str,
        ) -> Result<
            Box<dyn ethrex_storage::api::StorageLockedView + 'static>,
            ethrex_storage::error::StoreError,
        > {
            self.inner.begin_locked(table_name)
        }

        fn create_checkpoint(
            &self,
            path: &std::path::Path,
        ) -> Result<(), ethrex_storage::error::StoreError> {
            self.inner.create_checkpoint(path)
        }

        fn flush(&self) -> Result<(), ethrex_storage::error::StoreError> {
            self.state.events.lock().unwrap().push("final flush");
            if let Some(entered) = self.state.flush_entered.lock().unwrap().take() {
                let _ = entered.send(());
            }
            self.inner.flush()
        }
    }

    #[derive(Clone, Copy, Debug)]
    enum AuthRpcRuntimeKind {
        Dedicated,
        Fallback,
    }

    /// Sends one request and reads until the server answers or closes the connection.
    fn http_post_and_drain(addr: SocketAddr, path: &str) {
        use std::io::{Read, Write};

        let Ok(mut stream) = std::net::TcpStream::connect(addr) else {
            return;
        };
        let request = format!(
            "POST {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\nContent-Length: 0\r\n\r\n"
        );
        if stream.write_all(request.as_bytes()).is_err() {
            return;
        }
        let mut resp = Vec::new();
        let _ = stream.read_to_end(&mut resp);
    }

    /// An ACCEPTED payload stash ignores cancellation, so on shutdown its write can still
    /// be in flight after the classifier drain has hit its deadline and its cancel grace.
    /// Auth-RPC must not report itself done (which lets the node run its final
    /// `store.shutdown()` flush) until that admitted write has landed.
    ///
    /// The write is held inside the store's backend commit, past every Auth-RPC
    /// deadline, then exactly one of two things happens first: the final flush starts
    /// (the bug) or the drain announces it is waiting for admitted writes (the fix).
    async fn admitted_stash_write_lands_before_final_flush(kind: AuthRpcRuntimeKind) {
        use ethrex_rlp::encode::RLPEncode;

        let state = Arc::new(HeldWrite::default());
        let backend = Arc::new(HeldWriteBackend {
            inner: ethrex_storage::backend::in_memory::InMemoryBackend::open().unwrap(),
            state: Arc::clone(&state),
        });
        let store = Store::from_backend_for_test(backend, "memory").unwrap();

        let block = Block::default();
        let block_hash = block.hash();
        let (write_entered_tx, write_entered_rx) = oneshot::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let (flush_entered_tx, flush_entered_rx) = oneshot::channel();
        *state.target_header_key.lock().unwrap() = Some(block_hash.encode_to_vec());
        *state.hold.lock().unwrap() = Some((write_entered_tx, release_rx));
        *state.flush_entered.lock().unwrap() = Some(flush_entered_tx);

        let gate = AuthRpcClassifierGate::new();
        let (admitted_wait_tx, admitted_wait_rx) = oneshot::channel();
        *gate.admitted_write_wait_hook.lock().unwrap() = Some(admitted_wait_tx);

        let handler_gate = gate.clone();
        let handler_store = store.clone();
        let router = Router::new().route(
            "/stash",
            post(move || {
                let gate = handler_gate.clone();
                let store = handler_store.clone();
                let block = block.clone();
                async move {
                    match crate::engine::payload::stash_accepted_block(&gate, &store, block).await {
                        Ok(()) => StatusCode::OK,
                        Err(_) => StatusCode::INTERNAL_SERVER_ERROR,
                    }
                }
            }),
        );

        // Every Auth-RPC deadline is tiny except the wait for admitted writes, which the
        // test ends by releasing the write.
        let timeouts = ClassifierDrainTimeouts {
            drain: Duration::from_millis(1),
            cancel_grace: Duration::from_millis(1),
            admitted_writes: Duration::from_secs(3600),
        };
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let cancel = CancellationToken::new();
        let server = match kind {
            AuthRpcRuntimeKind::Dedicated => tokio::spawn(serve_authrpc_isolated_with_timeouts(
                listener,
                router,
                cancel.clone(),
                gate,
                Duration::from_millis(1),
                timeouts,
                Duration::from_millis(1),
            )),
            AuthRpcRuntimeKind::Fallback => tokio::spawn(serve_authrpc_fallback(
                listener.into_std().unwrap(),
                router,
                cancel.clone(),
                gate,
                Duration::from_millis(1),
                timeouts,
            )),
        };
        // What `server_shutdown` does: wait for Auth-RPC, then the final store flush.
        let flush_store = store.clone();
        let node_shutdown = tokio::spawn(async move {
            let served = server.await.expect("Auth-RPC server task panicked");
            flush_store.shutdown().await.expect("final store flush");
            served
        });

        let client = tokio::task::spawn_blocking(move || http_post_and_drain(addr, "/stash"));
        write_entered_rx
            .await
            .expect("payload stash never reached the store commit");

        cancel.cancel();
        let mut flush_entered_rx = flush_entered_rx;
        let flush_won = tokio::select! {
            entered = &mut flush_entered_rx => {
                entered.expect("flush hook dropped");
                true
            }
            waiting = admitted_wait_rx => match waiting {
                Ok(()) => false,
                // The drain returned without waiting and dropped the gate with its hook;
                // the final flush follows.
                Err(_) => {
                    flush_entered_rx.await.expect("flush hook dropped");
                    true
                }
            },
        };

        release_tx.send(()).unwrap();
        let served = node_shutdown.await.expect("node shutdown task panicked");
        client.await.unwrap();

        assert!(
            !flush_won,
            "{kind:?} Auth-RPC: the final store flush ran while an admitted payload stash write was still outstanding"
        );
        assert!(served.is_ok(), "Auth-RPC returned error: {served:?}");
        assert_eq!(
            *state.events.lock().unwrap(),
            ["stash write landed", "final flush"],
            "{kind:?} Auth-RPC: stash write and final flush out of order"
        );
        assert!(
            store
                .get_block_header_by_hash(block_hash)
                .unwrap()
                .is_some(),
            "stashed block missing after shutdown"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn admitted_stash_write_lands_before_final_flush_on_dedicated_runtime() {
        admitted_stash_write_lands_before_final_flush(AuthRpcRuntimeKind::Dedicated).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn admitted_stash_write_lands_before_final_flush_on_fallback_runtime() {
        admitted_stash_write_lands_before_final_flush(AuthRpcRuntimeKind::Fallback).await;
    }
}
