//! # ethrex RPC
//!
//! This crate implements the Ethereum JSON-RPC API for the ethrex node.
//!
//! ## Overview
//!
//! The RPC server provides three interfaces:
//! - **HTTP API**: Public JSON-RPC endpoint for client requests (`eth_*`, `debug_*`, `net_*`, etc.)
//! - **WebSocket API**: Optional WebSocket endpoint for subscriptions and real-time updates
//! - **Auth RPC API**: Authenticated endpoint for consensus client communication (`engine_*` methods)
//!
//! ## Supported Namespaces
//!
//! - `eth`: Standard Ethereum methods (blocks, transactions, accounts, gas estimation)
//! - `engine`: Consensus layer methods for block building and fork choice
//! - `debug`: Debugging methods (raw blocks, execution witnesses, tracing)
//! - `net`: Network information methods
//! - `admin`: Node administration methods
//! - `web3`: Web3 utility methods
//! - `txpool`: Transaction pool inspection methods
//!
//! ## Usage
//!
//! ```ignore
//! use ethrex_rpc::{start_api, RpcApiContext};
//!
//! // Start the RPC server
//! start_api(
//!     http_addr,
//!     ws_addr,
//!     authrpc_addr,
//!     storage,
//!     blockchain,
//!     jwt_secret,
//!     // ... other parameters
//! ).await?;
//! ```
//!
//! ## Implementing Custom RPC Handlers
//!
//! Implement the [`RpcHandler`] trait to create custom RPC endpoints:
//!
//! ```ignore
//! use ethrex_rpc::{RpcHandler, RpcApiContext, RpcErr};
//! use serde_json::value::RawValue;
//!
//! struct MyHandler { /* fields */ }
//!
//! impl RpcHandler for MyHandler {
//!     fn parse(params: &Option<Vec<Box<RawValue>>>) -> Result<Self, RpcErr> {
//!         // Parse JSON-RPC parameters
//!     }
//!
//!     async fn handle(&self, context: RpcApiContext) -> Result<Value, RpcErr> {
//!         // Handle the request
//!     }
//! }
//! ```

// This is added because otherwise some tests would fail due to reaching the recursion limit
#![recursion_limit = "400"]

mod admin;
mod authentication;
mod cache;
mod connection;
pub mod debug;
pub mod engine;
mod eth;
#[cfg(feature = "quote")]
mod euclid;
#[cfg(unix)]
pub mod ipc;
#[cfg(not(unix))]
#[path = "ipc_unsupported.rs"]
pub mod ipc;
#[cfg(feature = "quote")]
mod makers;
mod mempool;
mod net;
pub mod pgo_train;
#[cfg(feature = "quote")]
mod quote;
mod response;
pub mod rpc;
mod server;
pub mod streams;
pub mod subscription_manager;
pub mod testing;
pub mod tracing;

pub mod clients;
pub mod types;
pub mod utils;
pub use cache::RpcResultCache;
pub use clients::{EngineClient, EthClient};
#[cfg(feature = "quote")]
pub use euclid::Euclid;
#[cfg(feature = "quote")]
pub use makers::follow_makers;

pub use ipc::{IpcBindError, IpcListener};
pub use rpc::{
    AUTHRPC_MAX_BODY_SIZE, AUTHRPC_MAX_SHUTDOWN_TIMEOUT, AuthRpcShutdownHandle, BlockWorkerChannel,
    BoundRpc, DEFAULT_AUTHRPC_MAX_INFLIGHT_BODY_SIZE, DEFAULT_RPC_GAS_CAP, PreboundRpcListeners,
    RpcRole, RpcStartupError, bind_api, bind_api_with_listeners, bind_listener,
    probe_listener_available, serve_read_only_http_request, serve_read_only_http_request_with,
    start_api, start_block_executor,
};
pub use server::{
    HttpServerConfig, serve as serve_http,
    serve_with_drain_timeout as serve_http_with_drain_timeout,
};

#[cfg(any(test, feature = "test-utils"))]
pub mod test_utils;

// TODO: These exports are needed by ethrex-l2-rpc, but we do not want to
// export them in the public API of this crate.
pub use eth::logs::{
    DEFAULT_LOG_QUERY_WORK_BUDGET, DEFAULT_MAX_BLOCKS_PER_FILTER, DEFAULT_MAX_LOG_QUERY_WORK,
    DEFAULT_MAX_LOGS_PER_RESPONSE, LogQueryLimits,
};
pub use eth::{
    fee_market::{
        FeeHistoryRequest, OperatorFeeLookup, rewards_at_percentiles, sorted_priority_fees,
    },
    filter::{ActiveFilters, clean_outdated_filters},
    gas_price::GasPrice,
    gas_tip_estimator::GasTipEstimator,
    transaction::EstimateGasRequest,
};
pub use rpc::{
    ClientVersion, ClientVersionParts, NodeData, RpcApiContext, RpcHandler, RpcRequestWrapper,
    WS_MAX_MESSAGE_SIZE, WebSocketConfig, handle_eth_subscribe, handle_eth_unsubscribe,
    handle_websocket, limit_websocket_messages, map_debug_requests, map_eth_requests,
    map_http_requests, rpc_response, serve_websocket, shutdown_signal, validate_batch,
};
pub use subscription_manager::{
    NotificationSinks, SubscriptionManager, SubscriptionManagerProtocol,
    spawn_pending_transactions_feed, spawn_syncing_feed,
};
pub use utils::{RpcErr, RpcErrorMetadata, RpcNamespace};

/// Default namespaces enabled on the public HTTP/WS RPC endpoint.
///
/// Operators who need `admin`, `debug` or `txpool` must enable them explicitly
/// via `--http.api`.
pub const DEFAULT_HTTP_API: &[RpcNamespace] =
    &[RpcNamespace::Eth, RpcNamespace::Net, RpcNamespace::Web3];
