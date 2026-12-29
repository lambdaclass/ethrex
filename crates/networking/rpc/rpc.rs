use crate::authentication::require_jwt;
use crate::connection::{MessageTransport, run_connection};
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
use crate::ipc::IpcListener;
#[cfg(feature = "quote")]
use crate::quote::{ExactInputRequest, PoolsRequest, RouteRequest, SwapRequest};
use crate::response::{
    ResponseBytes, RpcOutput, json_http_response, json_http_response_bytes, null_id_error_bytes,
    response_parts, write_batch, write_batch_vectored, write_response,
};
use crate::server::{self, HttpServerConfig};
use crate::subscription_manager::{
    NotificationSinks, SubscriptionManager, SubscriptionManagerProtocol,
};
use crate::testing::BuildBlockV1Request;
use crate::tracing::{
    TraceBlockByHashRequest, TraceBlockByNumberRequest, TraceCallRequest, TraceTransactionRequest,
};
use crate::types::payload::{ExpectedBlobVersionedHashes, ParentBeaconBlockRoot};
use crate::types::transaction::SendRawTransactionRequest;
use crate::utils::{
    BorrowedRpcRequest, CappedSeqVisitor, RpcErr, RpcErrorMetadata, RpcErrorResponse, RpcNamespace,
    RpcRequest, RpcRequestId, RpcSuccessResponse, deserialize_borrowed_params,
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
use ethrex_common::types::BlockHeader;
use ethrex_common::types::block_access_list::BlockAccessList;
use ethrex_common::types::block_execution_witness::ExecutionWitness;
use ethrex_metrics::rpc::{RpcOutcome, record_async_duration, record_rpc_outcome};
use ethrex_p2p::peer_handler::PeerHandler;
use ethrex_p2p::sync_manager::SyncManager;
use ethrex_p2p::types::SharedLocalNode;
use ethrex_storage::Store;
use futures::StreamExt;
use serde::{
    Deserialize, Deserializer, Serialize,
    de::{
        DeserializeSeed, IgnoredAny, MapAccess, SeqAccess, Visitor, value::MapAccessDeserializer,
    },
};
use serde_json::{Value, value::RawValue};
use spawned_concurrency::tasks::ActorRef;
use std::{
    collections::{HashMap, HashSet},
    fmt,
    marker::PhantomData,
    net::SocketAddr,
    sync::{
        Arc, Mutex, MutexGuard, PoisonError,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::Duration,
};
use tokio::net::{TcpListener, TcpSocket};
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
/// intermediate `Box<RawValue>` buffers, and can stream-deserialize `engine_newPayloadV3`
/// and `engine_newPayloadV4` parameters in a single JSON pass when `"method"` precedes
/// `"params"`.
pub(crate) enum BorrowedRpcRequestWrapper<'a> {
    Single(BorrowedRpcRequest<'a>),
    PreparsedNewPayload {
        id: RpcRequestId,
        method: &'static str,
        payload: Box<crate::engine::payload::PreparsedNewPayload<'a>>,
    },
    Multiple(Vec<RpcRequest>),
}

/// Deserializes a JSON string as `Cow::Borrowed` when unescaped, falling back to
/// `Cow::Owned` only when the string contains JSON escape sequences.
struct BorrowedCowStr<'a>(std::borrow::Cow<'a, str>);

impl<'de> Deserialize<'de> for BorrowedCowStr<'de> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct CowStrVisitor;

        impl<'de> Visitor<'de> for CowStrVisitor {
            type Value = BorrowedCowStr<'de>;

            fn expecting(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
                formatter.write_str("a string")
            }

            fn visit_borrowed_str<E: serde::de::Error>(
                self,
                v: &'de str,
            ) -> Result<Self::Value, E> {
                Ok(BorrowedCowStr(std::borrow::Cow::Borrowed(v)))
            }

            fn visit_str<E: serde::de::Error>(self, v: &str) -> Result<Self::Value, E> {
                Ok(BorrowedCowStr(std::borrow::Cow::Owned(v.to_owned())))
            }

            fn visit_string<E: serde::de::Error>(self, v: String) -> Result<Self::Value, E> {
                Ok(BorrowedCowStr(std::borrow::Cow::Owned(v)))
            }
        }

        deserializer.deserialize_str(CowStrVisitor)
    }
}

struct RawBorrowedParams<'a>(Option<Vec<&'a RawValue>>);

impl<'de> Deserialize<'de> for RawBorrowedParams<'de> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserialize_borrowed_params(deserializer).map(Self)
    }
}

/// `T` read from a JSON object only. A derived `Deserialize` for a struct also reads a
/// positional array, which the engine API's payload parameter must not be (cancun.md,
/// `engine_newPayloadV3` specification 1: `-32602` for parameters that do not match the
/// expected structure). The object is read in the same single pass, its strings still
/// borrowed from the body.
struct ObjectOnly<T>(T);

impl<'de, T: Deserialize<'de>> Deserialize<'de> for ObjectOnly<T> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct ObjectVisitor<T>(std::marker::PhantomData<T>);

        impl<'de, T: Deserialize<'de>> Visitor<'de> for ObjectVisitor<T> {
            type Value = ObjectOnly<T>;

            fn expecting(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
                formatter.write_str("an object")
            }

            fn visit_map<A: MapAccess<'de>>(self, map: A) -> Result<Self::Value, A::Error> {
                T::deserialize(MapAccessDeserializer::new(map)).map(ObjectOnly)
            }
        }

        deserializer.deserialize_map(ObjectVisitor(std::marker::PhantomData))
    }
}

struct PreparsedNewPayloadParamsSeed<'a> {
    is_v4: bool,
    params_parse_failed: &'a mut bool,
}

impl<'de> DeserializeSeed<'de> for PreparsedNewPayloadParamsSeed<'_> {
    type Value = Option<Box<crate::engine::payload::PreparsedNewPayload<'de>>>;

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<Self::Value, D::Error> {
        struct OptVisitor {
            is_v4: bool,
        }

        impl<'de> Visitor<'de> for OptVisitor {
            type Value = Option<Box<crate::engine::payload::PreparsedNewPayload<'de>>>;

            fn expecting(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
                formatter.write_str("null or an engine_newPayloadV3/V4 params array")
            }

            fn visit_none<E: serde::de::Error>(self) -> Result<Self::Value, E> {
                Ok(None)
            }

            fn visit_unit<E: serde::de::Error>(self) -> Result<Self::Value, E> {
                Ok(None)
            }

            fn visit_some<D: Deserializer<'de>>(
                self,
                deserializer: D,
            ) -> Result<Self::Value, D::Error> {
                struct SeqPayloadVisitor {
                    is_v4: bool,
                }

                impl<'de> Visitor<'de> for SeqPayloadVisitor {
                    type Value = Box<crate::engine::payload::PreparsedNewPayload<'de>>;

                    fn expecting(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
                        if self.is_v4 {
                            formatter.write_str("a 4-element engine_newPayloadV4 params array")
                        } else {
                            formatter.write_str("a 3-element engine_newPayloadV3 params array")
                        }
                    }

                    fn visit_seq<A: SeqAccess<'de>>(
                        self,
                        mut seq: A,
                    ) -> Result<Self::Value, A::Error> {
                        let expected = if self.is_v4 { 4 } else { 3 };
                        let ObjectOnly(payload): ObjectOnly<
                            crate::types::payload::BorrowedExecutionPayload<'de>,
                        > = seq
                            .next_element()?
                            .ok_or_else(|| serde::de::Error::invalid_length(0, &self))?;
                        let ExpectedBlobVersionedHashes(expected_blob_versioned_hashes) = seq
                            .next_element()?
                            .ok_or_else(|| serde::de::Error::invalid_length(1, &self))?;
                        let ParentBeaconBlockRoot(parent_beacon_block_root) =
                            seq.next_element()?
                                .ok_or_else(|| serde::de::Error::invalid_length(2, &self))?;
                        let execution_requests = if self.is_v4 {
                            let reqs: Vec<ethrex_common::types::requests::EncodedRequests> = seq
                                .next_element()?
                                .ok_or_else(|| serde::de::Error::invalid_length(3, &self))?;
                            Some(reqs)
                        } else {
                            None
                        };
                        if seq.next_element::<IgnoredAny>()?.is_some() {
                            return Err(serde::de::Error::invalid_length(expected + 1, &self));
                        }
                        Ok(Box::new(crate::engine::payload::PreparsedNewPayload {
                            is_v4: self.is_v4,
                            payload,
                            expected_blob_versioned_hashes,
                            parent_beacon_block_root,
                            execution_requests,
                        }))
                    }
                }

                deserializer
                    .deserialize_seq(SeqPayloadVisitor { is_v4: self.is_v4 })
                    .map(Some)
            }
        }

        deserializer
            .deserialize_option(OptVisitor { is_v4: self.is_v4 })
            .inspect_err(|_| {
                *self.params_parse_failed = true;
            })
    }
}

/// Maximum Auth-RPC request body size eligible for single-pass streaming
/// `engine_newPayloadV3/V4` parameter parsing before the JSON-RPC envelope and
/// parameter arity have been validated.
///
/// Covers all normal L1 execution payloads (150 KB–2 MB) while routing oversized
/// bodies through the capped raw `&RawValue` path so a malformed envelope or wrong-arity
/// oversized request cannot allocate large typed vectors before rejection.
pub(crate) const MAX_STREAMING_NEW_PAYLOAD_BODY_BYTES: usize = 4 * 1024 * 1024;

pub(crate) struct AuthRpcRequestWrapperSeed<'a> {
    pub(crate) stream_new_payload: bool,
    pub(crate) params_parse_failed: &'a mut bool,
}

impl<'de> DeserializeSeed<'de> for AuthRpcRequestWrapperSeed<'_> {
    type Value = BorrowedRpcRequestWrapper<'de>;

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<Self::Value, D::Error> {
        struct BorrowedWrapperVisitor<'a> {
            stream_new_payload: bool,
            params_parse_failed: &'a mut bool,
        }

        impl<'de> Visitor<'de> for BorrowedWrapperVisitor<'_> {
            type Value = BorrowedRpcRequestWrapper<'de>;

            fn expecting(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
                formatter.write_str("a JSON-RPC request object or an array of them")
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut id: Option<RpcRequestId> = None;
                let mut jsonrpc: Option<std::borrow::Cow<'de, str>> = None;
                let mut method: Option<std::borrow::Cow<'de, str>> = None;
                let mut raw_params: Option<Option<Vec<&'de RawValue>>> = None;
                let mut preparsed_params: Option<
                    Option<Box<crate::engine::payload::PreparsedNewPayload<'de>>>,
                > = None;

                while let Some(BorrowedCowStr(key)) = map.next_key::<BorrowedCowStr<'de>>()? {
                    match key.as_ref() {
                        "id" => {
                            if id.is_some() {
                                return Err(serde::de::Error::duplicate_field("id"));
                            }
                            id = Some(map.next_value()?);
                        }
                        "jsonrpc" => {
                            if jsonrpc.is_some() {
                                return Err(serde::de::Error::duplicate_field("jsonrpc"));
                            }
                            jsonrpc = Some(map.next_value::<BorrowedCowStr<'de>>()?.0);
                        }
                        "method" => {
                            if method.is_some() {
                                return Err(serde::de::Error::duplicate_field("method"));
                            }
                            method = Some(map.next_value::<BorrowedCowStr<'de>>()?.0);
                        }
                        "params" => {
                            if raw_params.is_some() || preparsed_params.is_some() {
                                return Err(serde::de::Error::duplicate_field("params"));
                            }
                            if self.stream_new_payload {
                                match method.as_deref() {
                                    Some("engine_newPayloadV3") => {
                                        preparsed_params = Some(map.next_value_seed(
                                            PreparsedNewPayloadParamsSeed {
                                                is_v4: false,
                                                params_parse_failed: self.params_parse_failed,
                                            },
                                        )?);
                                    }
                                    Some("engine_newPayloadV4") => {
                                        preparsed_params = Some(map.next_value_seed(
                                            PreparsedNewPayloadParamsSeed {
                                                is_v4: true,
                                                params_parse_failed: self.params_parse_failed,
                                            },
                                        )?);
                                    }
                                    _ => {
                                        raw_params =
                                            Some(map.next_value::<RawBorrowedParams<'de>>()?.0);
                                    }
                                }
                            } else {
                                raw_params = Some(map.next_value::<RawBorrowedParams<'de>>()?.0);
                            }
                        }
                        _ => {
                            let _ = map.next_value::<IgnoredAny>()?;
                        }
                    }
                }

                let id = id.ok_or_else(|| serde::de::Error::missing_field("id"))?;
                let jsonrpc = jsonrpc.ok_or_else(|| serde::de::Error::missing_field("jsonrpc"))?;
                let method = method.ok_or_else(|| serde::de::Error::missing_field("method"))?;

                if let Some(Some(payload)) = preparsed_params {
                    let method_static = if payload.is_v4 {
                        "engine_newPayloadV4"
                    } else {
                        "engine_newPayloadV3"
                    };
                    return Ok(BorrowedRpcRequestWrapper::PreparsedNewPayload {
                        id,
                        method: method_static,
                        payload,
                    });
                }

                Ok(BorrowedRpcRequestWrapper::Single(BorrowedRpcRequest {
                    id,
                    jsonrpc,
                    method,
                    params: raw_params.flatten(),
                }))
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

        deserializer.deserialize_any(BorrowedWrapperVisitor {
            stream_new_payload: self.stream_new_payload,
            params_parse_failed: self.params_parse_failed,
        })
    }
}

pub(crate) fn parse_authrpc_request_wrapper<'a>(
    body: &'a str,
    stream_new_payload: bool,
    params_parse_failed: &mut bool,
) -> Result<BorrowedRpcRequestWrapper<'a>, serde_json::Error> {
    let mut de = serde_json::Deserializer::from_str(body);
    let wrapper = DeserializeSeed::deserialize(
        AuthRpcRequestWrapperSeed {
            stream_new_payload,
            params_parse_failed,
        },
        &mut de,
    )?;
    de.end()?;
    Ok(wrapper)
}

#[cfg(test)]
#[derive(Default)]
pub(crate) struct StreamingParseCounters {
    pub(crate) single_pass_hits: std::sync::atomic::AtomicU64,
    pub(crate) fallback_retries: std::sync::atomic::AtomicU64,
}

#[cfg(test)]
tokio::task_local! {
    pub(crate) static STREAMING_PARSE_COUNTERS: Arc<StreamingParseCounters>;
}

#[cfg(test)]
fn record_single_pass_hit() {
    let _ = STREAMING_PARSE_COUNTERS.try_with(|counters| {
        counters
            .single_pass_hits
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    });
}

#[cfg(test)]
fn record_streaming_fallback_retry() {
    let _ = STREAMING_PARSE_COUNTERS.try_with(|counters| {
        counters
            .fallback_retries
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    });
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
    ethrex_common::SizedBlock,
    Option<BlockAccessList>,
    bool,
    // The block's parent header when the caller already has it.
    Option<BlockHeader>,
    // RAII cancellation guard for early parallel ECDSA sender recovery on `payload_pool`.
    Option<crate::engine::payload::EarlySenderRecoveryGuard>,
    // When the block was handed to the channel, to measure executor queue wait (only set
    // when telemetry is active).
    Option<std::time::Instant>,
    // When the Auth-RPC HTTP request entered, to correlate pre-enqueue time and restart window.
    Option<std::time::Instant>,
    // Thread-local `PendingTrieRoots` wait incurred during pre-enqueue parent-state checks.
    Duration,
);

/// Coordinates detached `engine_newPayload` classifier tasks, synchronous `block_executor` jobs,
/// and Auth-RPC shutdown drain.
///
/// Once [`Self::close_and_drain`] sets `closed = true`, no late connection handler (even
/// one still alive after the HTTP drain deadline) can reserve a new token, enqueue a block onto
/// `block_executor`, or start a new store write. If any classifier task is still pending when
/// the drain deadline expires (e.g. on the shared-runtime fallback), `force_cancel` aborts
/// it. A task that holds an admitted store write (the ACCEPTED payload stash, or a
/// classifier already past its cancellation check) ignores `force_cancel`, and any block already
/// queued on the synchronous `block_executor` OS thread continues independently of classifier
/// cancellation — so `close_and_drain` waits (bounded) for BOTH `tasks` and `executor_jobs`,
/// and records whether every writer drained cleanly before returning so node shutdown only runs
/// `store.shutdown()` when Auth-RPC writers are quiescent.
#[derive(Clone, Default)]
pub(crate) struct AuthRpcClassifierGate {
    closed: Arc<Mutex<bool>>,
    tasks: TaskTracker,
    executor_jobs: TaskTracker,
    force_cancel: CancellationToken,
    drained_cleanly: Arc<AtomicBool>,
    /// Fired when the drain starts waiting for admitted writes, so a test can hold a write
    /// across every earlier deadline and observe which way shutdown goes.
    #[cfg(test)]
    admitted_write_wait_hook: Arc<Mutex<Option<oneshot::Sender<()>>>>,
}

/// Shutdown completion and clean-drain status handle for the Auth-RPC server.
#[derive(Clone, Debug)]
pub struct AuthRpcShutdownHandle {
    done: CancellationToken,
    clean_drain: Arc<AtomicBool>,
}

impl AuthRpcShutdownHandle {
    /// Future that resolves once Auth-RPC teardown finishes.
    pub async fn wait(&self) {
        self.done.cancelled().await;
    }

    /// Returns the raw completion cancellation token (for callers needing only teardown signaling).
    pub fn done_token(&self) -> CancellationToken {
        self.done.clone()
    }

    /// Returns `true` iff Auth-RPC completed teardown AND every HTTP handler, detached
    /// `engine_newPayload` classifier, admitted store write, and synchronous `block_executor`
    /// job drained cleanly before teardown finished.
    pub fn drained_cleanly(&self) -> bool {
        self.done.is_cancelled() && self.clean_drain.load(Ordering::Acquire)
    }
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

    /// Reserves a tracked synchronous `block_executor` job token before enqueueing a block onto
    /// the executor OS thread. Returns `None` once Auth-RPC has closed admission for shutdown.
    pub(crate) fn try_reserve_executor_job(&self) -> Option<TaskTrackerToken> {
        let closed = self.closed.lock().unwrap_or_else(|e| e.into_inner());
        if *closed {
            return None;
        }
        Some(self.executor_jobs.token())
    }

    pub(crate) fn drained_cleanly_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.drained_cleanly)
    }

    pub(crate) fn mark_clean_drain(&self, clean: bool) {
        self.drained_cleanly.store(clean, Ordering::Release);
    }

    async fn close_and_drain(&self, timeouts: ClassifierDrainTimeouts) -> bool {
        {
            let mut closed = self.closed.lock().unwrap_or_else(|e| e.into_inner());
            *closed = true;
            self.tasks.close();
            self.executor_jobs.close();
        }
        let mut tasks_drained = timeout(timeouts.drain, self.tasks.wait()).await.is_ok();
        let write_deadline = if tasks_drained {
            tokio::time::Instant::now() + timeouts.admitted_writes
        } else {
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
                tasks_drained = true;
                tokio::time::Instant::now() + timeouts.admitted_writes
            } else {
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
                let deadline = tokio::time::Instant::now() + timeouts.admitted_writes;
                if tokio::time::timeout_at(deadline, self.tasks.wait())
                    .await
                    .is_ok()
                {
                    tasks_drained = true;
                } else {
                    error!(
                        remaining = self.tasks.len(),
                        timeout_secs = timeouts.admitted_writes.as_secs(),
                        "Auth-RPC admitted store writes did not finish before deadline; marking Auth-RPC drain incomplete"
                    );
                }
                deadline
            }
        };

        // Wait for any synchronous `block_executor` job that was already admitted before shutdown
        // (even if its detached classifier future was force-cancelled above), sharing the bounded
        // admitted-write deadline so `store.shutdown()` cannot race live block execution.
        let executor_drained = tokio::time::timeout_at(write_deadline, self.executor_jobs.wait())
            .await
            .is_ok();
        if !executor_drained {
            error!(
                remaining = self.executor_jobs.len(),
                "Auth-RPC block_executor jobs did not finish before shutdown drain deadline; marking Auth-RPC drain incomplete"
            );
        }
        tasks_drained && executor_drained
    }
}

/// Hands blocks to the block executor thread, and tracks the ones being executed so a
/// re-sent `engine_newPayload` waits for the running execution instead of queueing its
/// block again, and an `engine_forkchoiceUpdated` naming the block waits for it instead
/// of missing it.
#[derive(Clone)]
pub struct BlockWorkerChannel {
    sender: UnboundedSender<(TaskTrackerToken, BlockWorkerMessage)>,
    in_flight: Arc<InFlightPayloads>,
    classifier_gate: AuthRpcClassifierGate,
    /// Drain handle for the off-executor block log worker so production Auth-RPC shutdown
    /// drains accepted logs and any pending activation banner up to a bounded deadline.
    log_drain: ethrex_blockchain::DeferredLogDrainHandle,
    /// Held by each `engine_forkchoiceUpdated` until it has applied and registered the
    /// payload build it starts, so updates are applied one at a time, in the order they
    /// arrive.
    fcu_lock: Arc<TokioMutex<()>>,
    /// Coordinates admitted payload enqueue with `block_executor`'s idle prewarm trigger so
    /// ingress cancellation and trigger admission share one synchronization boundary (eliminating
    /// enqueue-vs-trigger races without delaying `block_executor`).
    prewarm_gate: Arc<std::sync::Mutex<usize>>,
    /// Lightweight cancellation handle for the background inter-slot mempool prewarmer,
    /// fired under `prewarm_gate` on admitted payload enqueue.
    prewarm_cancel: Option<ethrex_blockchain::prewarm::PrewarmCancelHandle>,
}

impl BlockWorkerChannel {
    /// Creates an inert closed channel for read-only RPC replicas that never execute or import
    /// blocks and therefore spawn zero writer/executor/prewarm background threads.
    pub fn closed_read_only() -> Self {
        let (sender, rx) = unbounded_channel::<(TaskTrackerToken, BlockWorkerMessage)>();
        drop(rx);
        Self {
            sender,
            in_flight: Arc::default(),
            classifier_gate: AuthRpcClassifierGate::new(),
            log_drain: ethrex_blockchain::DeferredLogDrainHandle::noop(),
            fcu_lock: Arc::default(),
            prewarm_gate: Arc::new(std::sync::Mutex::new(0)),
            prewarm_cancel: None,
        }
    }

    #[cfg(any(test, feature = "test-utils"))]
    pub(crate) fn closed_for_test() -> Self {
        Self::closed_read_only()
    }

    pub(crate) fn log_drain(&self) -> &ethrex_blockchain::DeferredLogDrainHandle {
        &self.log_drain
    }

    /// Fails once Auth-RPC shutdown has closed admission or the block executor has stopped.
    /// The unsent message is dropped.
    pub(crate) fn send(&self, message: BlockWorkerMessage) -> Result<(), SendError<()>> {
        // Reserve an executor-job token BEFORE enqueueing so `AuthRpcClassifierGate::close_and_drain`
        // waits for `block_executor` to finish executing & cleaning up every admitted block even
        // if its detached classifier future is force-cancelled on shutdown.
        let Some(exec_token) = self.classifier_gate.try_reserve_executor_job() else {
            return Err(SendError(()));
        };
        // Coordinate enqueue, pending count, and ingress prewarm cancellation under `prewarm_gate`
        // so `block_executor` can never observe an empty queue and trigger a new prewarm pass
        // between cancellation and enqueue, nor can this cancel a pass triggered after `message`
        // finishes executing.
        let mut pending = self.prewarm_gate.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(cancel) = &self.prewarm_cancel {
            cancel.cancel_current();
        }
        match self.sender.send((exec_token, message)) {
            Ok(()) => {
                *pending = pending.saturating_add(1);
                Ok(())
            }
            Err(_) => Err(SendError(())),
        }
    }

    pub(crate) fn in_flight(&self) -> &Arc<InFlightPayloads> {
        &self.in_flight
    }

    /// Reserves a tracked classifier/write slot before enqueuing a block or writing to
    /// storage. Returns `None` once Auth-RPC has closed admission for shutdown.
    pub(crate) fn try_reserve_classifier(&self) -> Option<(TaskTrackerToken, CancellationToken)> {
        self.classifier_gate.try_reserve()
    }

    /// Reserves a tracked synchronous `block_executor` job or admitted Auth-RPC store write
    /// before enqueueing/spawning work. Returns `None` once Auth-RPC has closed admission for
    /// shutdown.
    pub(crate) fn try_reserve_executor_job(&self) -> Option<TaskTrackerToken> {
        self.classifier_gate.try_reserve_executor_job()
    }

    pub(crate) fn classifier_gate(&self) -> &AuthRpcClassifierGate {
        &self.classifier_gate
    }

    pub(crate) fn fcu_lock(&self) -> &Arc<TokioMutex<()>> {
        &self.fcu_lock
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
    /// Gas tip estimator for `eth_gasPrice` and `eth_maxPriorityFeePerGas`. The RPC
    /// handlers hold the lock only to take a handle to the estimator's shared state (see
    /// [`GasTipEstimator`]), never while it reads the store.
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
    /// Block and receipt results kept serialized for the requests that ask for them again.
    pub result_cache: Arc<crate::RpcResultCache>,
    /// Pool engine behind `quote_*` (`None` unless `--quote.pairs` is set).
    pub quotes: Quotes,
    /// Optional standalone HIST0003/LVWL0003 index for MIP-16 `eth_query*` methods.
    pub mip16: Option<Arc<crate::mip16::Mip16Indexer>>,
}

/// The pool engine behind `quote_*`, if `--quote.pairs` is set.
#[cfg(feature = "quote")]
pub type Quotes = Option<Arc<ethrex_quote_engine::QuoteEngine>>;
/// Nothing: this build has no `quote` feature.
#[cfg(not(feature = "quote"))]
#[derive(Clone, Copy, Debug, Default)]
pub struct Quotes;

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
/// used by `engine_getClientVersionV1` and other identification endpoints. They are read
/// through [`ClientVersionParts`], and shared: cloning a `ClientVersion` (as cloning the
/// context for each request does) copies no string.
///
/// Implements `Display` to return the pre-formatted version string.
#[derive(Debug, Clone)]
pub struct ClientVersion(Arc<ClientVersionParts>);

/// The components of a [`ClientVersion`].
#[derive(Debug)]
pub struct ClientVersionParts {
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
        Self(Arc::new(ClientVersionParts {
            name,
            version,
            branch,
            commit,
            os_arch,
            rustc_version,
            formatted,
        }))
    }
}

impl std::ops::Deref for ClientVersion {
    type Target = ClientVersionParts;

    fn deref(&self) -> &ClientVersionParts {
        &self.0
    }
}

impl std::fmt::Display for ClientVersion {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0.formatted)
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
    /// Read it with `load()`, which returns a lock-free snapshot.
    pub shared_local_node: SharedLocalNode,
    /// Client version information.
    pub client_version: ClientVersion,
    /// Extra data included in mined blocks.
    pub extra_data: Bytes,
}

impl NodeData {
    /// Creates inert node identity metadata for read-only RPC replicas running without P2P or
    /// Auth-RPC.
    pub fn read_only(client_version: ClientVersion) -> Self {
        let node = ethrex_p2p::types::Node::new(
            std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST),
            0,
            0,
            ethrex_common::H512::zero(),
        );
        let shared_local_node = SharedLocalNode::new(ethrex_p2p::types::LocalNode {
            node,
            record: ethrex_p2p::types::NodeRecord::default(),
        });
        Self {
            jwt_secret: Bytes::new(),
            shared_local_node,
            client_version,
            extra_data: Bytes::new(),
        }
    }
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

/// A method whose result this crate's endpoints serialize straight into the response,
/// with no `Value` tree in between. Its [`RpcHandler::handle`] is [`Self::handle_typed`]
/// turned into a `Value`, for callers that want one.
#[allow(async_fn_in_trait)]
pub(crate) trait TypedRpcHandler: RpcHandler {
    /// The method's result.
    type Output: Serialize;

    /// Computes the method's result.
    async fn handle_typed(&self, context: &RpcApiContext) -> Result<Self::Output, RpcErr>;

    /// [`RpcHandler::call`] with the result serialized directly. The handler future is
    /// boxed for the same reason as there.
    async fn call_direct(req: &RpcRequest, context: &RpcApiContext) -> Result<RpcOutput, RpcErr> {
        let request = Self::parse(&req.params)?;
        record_rpc_call(
            req,
            Box::pin(async move { RpcOutput::serialize(&request.handle_typed(context).await?) }),
        )
        .await
    }

    /// [`Self::call_direct`] without boxing, for handlers whose future is a few words: the
    /// polling methods answered from memory.
    async fn call_direct_unboxed(
        req: &RpcRequest,
        context: &RpcApiContext,
    ) -> Result<RpcOutput, RpcErr> {
        let request = Self::parse(&req.params)?;
        record_rpc_call(req, async move {
            RpcOutput::serialize(&request.handle_typed(context).await?)
        })
        .await
    }
}

/// An [`RpcHandler`] that produces its result already serialized, for methods whose results
/// are kept serialized in [`crate::RpcResultCache`] or must be serialized by a deadline. Its
/// [`RpcHandler::handle`] must answer with the same result.
pub(crate) trait RawRpcHandler: RpcHandler {
    /// Computes the method's result, serialized.
    async fn handle_raw(&self, context: &RpcApiContext) -> Result<RpcOutput, RpcErr>;

    /// [`RpcHandler::call`] with the serialized result. Boxed like [`TypedRpcHandler::call_direct`].
    async fn call_raw(req: &RpcRequest, context: &RpcApiContext) -> Result<RpcOutput, RpcErr> {
        let request = Self::parse(&req.params)?;
        record_rpc_call(
            req,
            Box::pin(async move { request.handle_raw(context).await }),
        )
        .await
    }

    /// [`Self::call_raw`] without boxing, as [`TypedRpcHandler::call_direct_unboxed`], for
    /// handlers that answer a kept result from memory before any await and box every
    /// longer path themselves: a kept result is answered without allocating the handler's
    /// future. The future stays smaller than the dispatcher's fallback arm, so the
    /// dispatcher's own future does not grow.
    async fn call_raw_unboxed(
        req: &RpcRequest,
        context: &RpcApiContext,
    ) -> Result<RpcOutput, RpcErr> {
        let request = Self::parse(&req.params)?;
        record_rpc_call(req, async move { request.handle_raw(context).await }).await
    }
}

/// Records the duration and outcome of `call` in the RPC metrics, as
/// [`RpcHandler::call`] does.
pub(crate) async fn record_rpc_call<T, F>(req: &RpcRequest, call: F) -> Result<T, RpcErr>
where
    F: std::future::Future<Output = Result<T, RpcErr>>,
{
    let namespace = match req.namespace() {
        Ok(RpcNamespace::Engine) => "engine",
        _ => "rpc",
    };
    let method = req.method.as_str();
    let result = record_async_duration(namespace, method, call).await;
    let outcome = match &result {
        Ok(_) => RpcOutcome::Success,
        Err(err) => RpcOutcome::Error(get_error_kind(err)),
    };
    record_rpc_outcome(namespace, method, outcome);
    result
}

/// Records `result`, the answer to `req` that took `elapsed`, in the RPC metrics, as
/// [`record_rpc_call`] records a call it times.
fn record_rpc_answer(
    req: &RpcRequest,
    elapsed: std::time::Duration,
    result: &Result<RpcOutput, RpcErr>,
) {
    let namespace = match req.namespace() {
        Ok(RpcNamespace::Engine) => "engine",
        _ => "rpc",
    };
    let method = req.method.as_str();
    ethrex_metrics::rpc::METRICS_RPC_DURATION
        .with_label_values(&[namespace, method])
        .observe(elapsed.as_secs_f64());
    let outcome = match result {
        Ok(_) => RpcOutcome::Success,
        Err(err) => RpcOutcome::Error(get_error_kind(err)),
    };
    record_rpc_outcome(namespace, method, outcome);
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
        RpcErr::ResourceUnavailable(_) => "ResourceUnavailable",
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
    start_block_executor_inner(
        blockchain,
        #[cfg(any(test, feature = "test-utils"))]
        None,
    )
}

#[cfg(any(test, feature = "test-utils"))]
pub(crate) struct ExecutorDequeueGateState {
    /// `(paused_before_recv, entered_pause, arm_pause_after_block)`.
    pub(crate) paused: std::sync::Mutex<(bool, bool, bool)>,
    pub(crate) condvar: std::sync::Condvar,
    pub(crate) entered_notify: tokio::sync::Notify,
}

#[cfg(any(test, feature = "test-utils"))]
pub(crate) fn start_block_executor_with_gate(
    blockchain: Arc<Blockchain>,
    gate: Arc<ExecutorDequeueGateState>,
) -> (BlockWorkerChannel, std::thread::JoinHandle<()>) {
    start_block_executor_inner(blockchain, Some(gate))
}

fn start_block_executor_inner(
    blockchain: Arc<Blockchain>,
    #[cfg(any(test, feature = "test-utils"))] dequeue_gate: Option<Arc<ExecutorDequeueGateState>>,
) -> (BlockWorkerChannel, std::thread::JoinHandle<()>) {
    let _ = ethrex_metrics::init_boot_instant();
    if ethrex_blockchain::BLOCK_METRICS_ENABLED {
        let _ = &*ethrex_metrics::blocks::METRICS_BLOCKS;
    }
    let (block_worker_channel, mut block_receiver) =
        unbounded_channel::<(TaskTrackerToken, BlockWorkerMessage)>();
    let prewarmer = ethrex_blockchain::prewarm::MempoolPrewarmer::spawn(blockchain.clone());
    let prewarm_cancel = prewarmer.as_ref().map(|h| h.cancel_handle());
    let prewarm_gate = Arc::new(std::sync::Mutex::new(0usize));
    let prewarm_gate_exec = Arc::clone(&prewarm_gate);
    // Spawn the bounded off-executor log worker *before* spawning `block_executor` so
    // thread-spawn failure surfaces at startup and both performance/correlation logs and
    // the one-time Amsterdam activation banner always route off-executor.
    let log_worker = ethrex_blockchain::DeferredLogWorker::spawn(
        ethrex_blockchain::DeferredLogWorker::DEFAULT_CAPACITY,
    )
    .expect("Failed to spawn block_telemetry_logger thread");
    let log_drain = log_worker.drain_handle();
    let executor = std::thread::Builder::new()
        .name("block_executor".to_string())
        .spawn(move || {
            let log_worker = log_worker;
            loop {
                #[cfg(any(test, feature = "test-utils"))]
                if let Some(gate) = &dequeue_gate {
                    let mut state = gate.paused.lock().unwrap_or_else(|e| e.into_inner());
                    if state.0 {
                        state.1 = true;
                        gate.entered_notify.notify_waiters();
                        while state.0 {
                            state = gate.condvar.wait(state).unwrap_or_else(|e| e.into_inner());
                        }
                        state.1 = false;
                    }
                }
                let Some((
                    exec_token,
                    (
                        notify,
                        sized_block,
                        bal,
                        make_witness,
                        parent_header,
                        cancel_recovery,
                        enqueued_at,
                        ingress_at,
                        pre_enqueue_trie_wait,
                    ),
                )) = block_receiver.blocking_recv()
                else {
                    break;
                };
                let telemetry = if blockchain.telemetry_active() {
                    let dequeued_at = std::time::Instant::now();
                    // Take a dequeue-time persist snapshot immediately adjacent to
                    // `dequeued_at` (before queue-wait histogram publication and prewarmer
                    // cancellation). Bounded retry returns `None` if a persist completion
                    // stays in flight across all retries.
                    let persist_start = blockchain.try_persist_stats_snapshot();
                    let queue_wait =
                        enqueued_at.map(|at| dequeued_at.saturating_duration_since(at));
                    if ethrex_blockchain::BLOCK_METRICS_ENABLED
                        && let Some(wait) = queue_wait
                    {
                        ethrex_metrics::blocks::METRICS_BLOCKS
                            .observe_newpayload_queue_wait_ms(wait.as_secs_f64() * 1000.0);
                    }
                    ethrex_blockchain::PayloadTelemetry {
                        is_payload: true,
                        ingress_at,
                        pre_enqueue: ingress_at
                            .zip(enqueued_at)
                            .map(|(ing, enq)| enq.saturating_duration_since(ing)),
                        queue_wait,
                        dequeued_at: Some(dequeued_at),
                        persist_start,
                        pre_enqueue_trie_wait,
                    }
                } else {
                    ethrex_blockchain::PayloadTelemetry {
                        is_payload: true,
                        ..Default::default()
                    }
                };
                // Kill any in-flight warming before touching the executor's
                // resources.
                if let Some(handle) = &prewarmer {
                    handle.cancel_current();
                }
                let imported_header = prewarmer.as_ref().map(|_| sized_block.header.clone());
                // Every block on this channel was assembled from an engine payload
                // (`engine::payload::enqueue_block` is the only sender), which is what
                // `add_block_pipeline_from_payload_with_deferred_cleanup` requires.
                // Hold the KZG priority fence for the duration of synchronous block execution
                // even if the leader HTTP request disconnects mid-flight, releasing it as soon
                // as execution returns (before deferred post-VALID cleanup).
                let kzg_fence = ethrex_blockchain::enter_new_payload_kzg_fence();
                let (result, deferred_logs, post_valid_cleanup) = blockchain
                    .add_block_pipeline_from_payload_with_deferred_cleanup(
                        sized_block,
                        bal.map(Arc::new),
                        parent_header,
                        make_witness,
                        telemetry,
                    );
                drop(kzg_fence);
                // Cancel any remaining early ECDSA recovery immediately once block execution
                // finishes (never blocking on it) so stale recovery never burns CPU on later
                // blocks.
                drop(cancel_recovery);
                // Hand deferred performance/correlation logs and any one-time Amsterdam
                // banner off to the non-blocking logger *before* `notify.send(result)` so
                // every completed payload's accepted logs are guaranteed visible to
                // `BoundRpc::serve`'s shutdown drain (`try_enqueue` is zero-alloc,
                // zero-spin, and never touches stdout).
                if let Some(logs) = deferred_logs {
                    log_worker.try_enqueue(logs);
                }
                // Deliver `VALID`/`INVALID` to the Auth-RPC handler BEFORE running non-consensus
                // post-VALID cleanup (`warm_handle.join`, `teardown_pipeline_caches`,
                // `flat_state.enqueue_internal`) and BEFORE waking the background mempool
                // prewarmer.
                let is_ok = result.is_ok();
                let _ = notify
                    .send(result)
                    .inspect_err(|_| tracing::error!("failed to notify caller"));
                // Run deferred post-VALID cleanup strictly AFTER `notify.send` and strictly
                // BEFORE `prewarmer.trigger` and BEFORE dequeuing block `N+1`.
                if let Some(cleanup) = post_valid_cleanup {
                    cleanup.finish();
                }
                // Release the tracked executor-job token strictly AFTER block execution and
                // deferred post-VALID cleanup finish touching storage.
                drop(exec_token);
                // One pass per cleanly imported block, only when synced and
                // idle (no queued blocks): warm the child of the new head.
                // Coordinated under `prewarm_gate_exec` with `BlockWorkerChannel::send` so
                // an incoming payload can never race past the idle check.
                {
                    let mut pending = prewarm_gate_exec.lock().unwrap_or_else(|e| e.into_inner());
                    *pending = pending.saturating_sub(1);
                    if let (Some(handle), Some(header), true) = (&prewarmer, imported_header, is_ok)
                        && *pending == 0
                        && blockchain.is_synced()
                        && block_receiver.is_empty()
                    {
                        handle.trigger(header);
                    }
                }
                #[cfg(any(test, feature = "test-utils"))]
                if let Some(gate) = &dequeue_gate {
                    let mut state = gate.paused.lock().unwrap_or_else(|e| e.into_inner());
                    if state.2 {
                        state.2 = false;
                        state.0 = true;
                    }
                }
            }
        })
        .expect("Falied to spawn block_executor thread");
    let block_worker_channel = BlockWorkerChannel {
        sender: block_worker_channel,
        in_flight: Arc::default(),
        classifier_gate: AuthRpcClassifierGate::new(),
        log_drain,
        fcu_lock: Arc::default(),
        prewarm_gate,
        prewarm_cancel,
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
/// * `ipc` - An IPC socket, already bound, to serve the public API on as well. It serves
///   `eth_subscribe` too, so the subscription feeds run even without a WebSocket server.
///
/// Pre-bound RPC TCP/IPC listeners and their already-resolved socket addresses reserved up front
/// before destructive datadir transitions so occupied ports, DNS/hostname re-resolution drift, or
/// invalid IPC paths always abort startup before any database state is modified.
pub struct PreboundRpcListeners {
    pub http_addr: SocketAddr,
    pub authrpc_addr: SocketAddr,
    pub ws_addr: Option<SocketAddr>,
    pub http: TcpListener,
    pub authrpc: TcpListener,
    pub ws: Option<TcpListener>,
    pub ipc: Option<IpcListener>,
}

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
    quotes: Quotes,
    ipc: Option<IpcListener>,
) -> Result<BoundRpc, RpcStartupError> {
    bind_api_inner(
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
        log_query_limits,
        authrpc_max_inflight_body_size,
        quotes,
        ipc,
        None,
    )
    .await
}

/// Variant of [`bind_api`] that consumes already-bound [`PreboundRpcListeners`] reserved during
/// startup preflight.
#[allow(clippy::too_many_arguments)]
pub async fn bind_api_with_listeners(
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
    quotes: Quotes,
    prebound: PreboundRpcListeners,
) -> Result<BoundRpc, RpcStartupError> {
    let ipc = prebound.ipc;
    bind_api_inner(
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
        log_query_limits,
        authrpc_max_inflight_body_size,
        quotes,
        ipc,
        Some((prebound.http, prebound.authrpc, prebound.ws)),
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn bind_api_inner(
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
    quotes: Quotes,
    ipc: Option<IpcListener>,
    prebound_tcp: Option<(TcpListener, TcpListener, Option<TcpListener>)>,
) -> Result<BoundRpc, RpcStartupError> {
    // Subscriptions are served on WebSocket and IPC connections alike. Without a
    // WebSocket server, IPC alone gets a manager of its own; the address it is filed
    // under is never bound.
    let subscriptions = match (&ws, &ipc) {
        (Some(ws), _) => Some(ws.clone()),
        (None, Some(_)) => Some(WebSocketConfig {
            addr: SocketAddr::from(([0, 0, 0, 0], 0)),
            subscription_manager: SubscriptionManager::spawn(storage.clone()),
        }),
        (None, None) => None,
    };
    // TODO: Refactor how filters are handled,
    // filters are used by the filters endpoints (eth_newFilter, eth_getFilterChanges, ...etc)
    let active_filters = Arc::new(Mutex::new(HashMap::new()));
    // The node runs for the lifetime of the process, so the executor thread is
    // left detached; only test harnesses join it (see `test_utils::TestContext`).
    let (block_worker_channel, _executor) = start_block_executor(blockchain.clone());
    let authrpc_classifier_gate = block_worker_channel.classifier_gate().clone();
    let authrpc_log_drain = block_worker_channel.log_drain().clone();
    let mip16 = crate::mip16::configured_mip16_dir().and_then(|dir| {
        match crate::mip16::Mip16Indexer::open(&dir, &storage) {
            Ok(idx) => Some(Arc::new(idx)),
            Err(e) => {
                warn!(dir = %dir.display(), "Failed to open MIP-16 index: {e}");
                None
            }
        }
    });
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
        ws: subscriptions,
        allowed_namespaces: Arc::new(allowed_namespaces),
        log_query_limits,
        result_cache: Default::default(),
        quotes,
        mip16: mip16.clone(),
    };

    if let Some(idx) = mip16 {
        let idx_store = service_context.storage.clone();
        let idx_bc = service_context.blockchain.clone();
        let idx_cancel = cancel_token.clone();
        tokio::task::spawn(async move {
            idx.sync_to_head(&idx_store, &idx_bc).await;
            let mut interval = tokio::time::interval(Duration::from_millis(500));
            loop {
                tokio::select! {
                    _ = interval.tick() => {
                        idx.sync_to_head(&idx_store, &idx_bc).await;
                    }
                    _ = idx_cancel.cancelled() => {
                        idx.mark_clean_async().await;
                        break;
                    }
                }
            }
        });
    }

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
    if let Some(ws) = &service_context.ws {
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
    let shared_context = Arc::new(service_context.clone());
    let http_router = Router::new()
        .route("/debug/pprof/allocs", axum::routing::get(handle_get_heap))
        .route(
            "/debug/pprof/allocs/flamegraph",
            axum::routing::get(handle_get_heap_flamegraph),
        )
        .route("/", root)
        .layer(cors.clone())
        .with_state(Arc::clone(&shared_context));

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

    // Bind everything up front (or reuse pre-bound listeners reserved before destructive datadir
    // transitions). The first failure aborts with an actionable error naming the role, address,
    // and flag; no listener is announced unless it actually bound.
    let (http_listener, authrpc_listener, prebound_ws) = match prebound_tcp {
        Some((http_l, auth_l, ws_l)) => (http_l, auth_l, ws_l),
        None => {
            let http_l = bind_listener(RpcRole::Http, http_addr).await?;
            let auth_l = bind_listener(RpcRole::AuthRpc, authrpc_addr).await?;
            (http_l, auth_l, None)
        }
    };
    if merged {
        info!("HTTP-RPC + WebSocket server listening on {http_addr}");
    } else {
        info!("HTTP-RPC server listening on {http_addr}");
    }
    info!("Auth-RPC server listening on {authrpc_addr}");

    let ws_bound = match &ws {
        Some(ws_config) if !merged => {
            let ws_router = Router::new()
                .route("/", axum::routing::any(ws_upgrade_handler))
                .layer(cors)
                .with_state(Arc::clone(&shared_context));
            let ws_listener = match prebound_ws {
                Some(listener) => listener,
                None => bind_listener(RpcRole::Ws, ws_config.addr).await?,
            };
            info!("WebSocket server listening on {}", ws_config.addr);
            Some((ws_listener, ws_router))
        }
        _ => None,
    };

    let bound_blockchain = Arc::clone(&service_context.blockchain);
    Ok(BoundRpc {
        http: (http_listener, http_router),
        authrpc: (authrpc_listener, authrpc_router),
        ws: ws_bound,
        ipc: ipc.map(|ipc| (ipc, service_context)),
        authrpc_classifier_gate,
        authrpc_log_drain,
        authrpc_done: CancellationToken::new(),
        consensus_receiver: timer_receiver,
        cancel_token,
        blockchain: bound_blockchain,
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
    authrpc_router_inner(
        service_context,
        consensus_liveness,
        max_inflight_body_size,
        budget_wait_timeout,
        body_read_timeout,
        #[cfg(any(test, feature = "test-utils"))]
        None,
    )
}

#[cfg(any(test, feature = "test-utils"))]
pub(crate) fn authrpc_router_with_ingress_notify(
    service_context: RpcApiContext,
    consensus_liveness: tokio::sync::watch::Sender<()>,
    max_inflight_body_size: usize,
    budget_wait_timeout: Duration,
    body_read_timeout: Duration,
    on_ingress: Arc<tokio::sync::Notify>,
) -> Router {
    authrpc_router_inner(
        service_context,
        consensus_liveness,
        max_inflight_body_size,
        budget_wait_timeout,
        body_read_timeout,
        Some(on_ingress),
    )
}

fn authrpc_router_inner(
    service_context: RpcApiContext,
    consensus_liveness: tokio::sync::watch::Sender<()>,
    max_inflight_body_size: usize,
    budget_wait_timeout: Duration,
    body_read_timeout: Duration,
    #[cfg(any(test, feature = "test-utils"))] on_ingress: Option<Arc<tokio::sync::Notify>>,
) -> Router {
    let _ = ethrex_metrics::init_boot_instant();
    if ethrex_blockchain::BLOCK_METRICS_ENABLED {
        let _ = &*ethrex_metrics::blocks::METRICS_BLOCKS;
    }
    let jwt_verifier =
        crate::authentication::JwtVerifier::new(&service_context.node_data.jwt_secret);
    let capture_ingress = service_context.blockchain.telemetry_active();
    let budget = BodyBudget::new(
        max_inflight_body_size,
        budget_wait_timeout,
        capture_ingress,
        #[cfg(any(test, feature = "test-utils"))]
        on_ingress,
    );
    let max_body_size = budget.max_body_size;
    let handler = move |ctx, mut request: Request| async move {
        let body_permit = request.extensions_mut().remove::<BodyBudgetPermit>();
        let ingress_at = if capture_ingress {
            AUTHRPC_INGRESS_AT.try_with(|at| *at).ok().flatten()
        } else {
            None
        };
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
        handle_authrpc_request(ctx, body, body_permit, ingress_at)
            .await
            .into_response()
    };
    let fg_blockchain = Arc::clone(&service_context.blockchain);
    Router::new()
        .route("/", post(handler))
        .with_state(service_context)
        // Bounds bodies without a `Content-Length` (chunked); declared sizes are checked
        // by the budget layer before any byte is read.
        .layer(DefaultBodyLimit::max(max_body_size))
        .layer(middleware::from_fn_with_state(budget, reserve_body_budget))
        // Immediately cancel and pause speculative warm-start right after JWT authentication
        // succeeds — before any request body bytes are buffered, UTF-8 decoded, or parsed.
        .layer(middleware::from_fn_with_state(
            fg_blockchain,
            guard_authrpc_foreground,
        ))
        .layer(middleware::from_fn_with_state(jwt_verifier, require_jwt))
}

tokio::task_local! {
    /// Stack-allocated task-local slot carrying the unified [`reserve_body_budget`] ingress
    /// timestamp into the Auth-RPC handler across both fixed-length and chunked bodies with
    /// zero heap allocation.
    static AUTHRPC_INGRESS_AT: Option<std::time::Instant>;
}

async fn guard_authrpc_foreground(
    State(blockchain): State<Arc<Blockchain>>,
    request: Request,
    next: Next,
) -> Response {
    let _fg_guard = blockchain
        .has_warm_start_worker()
        .then(|| blockchain.enter_foreground_activity());
    next.run(request).await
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

    /// A slot holding `permit`, as [`reserve_body_budget`] fills it.
    #[cfg(test)]
    pub(crate) fn holding(permit: tokio::sync::OwnedSemaphorePermit) -> Self {
        Self(Arc::new(Mutex::new(Some(permit))))
    }

    /// Two handles to one slot holding `permit`: one to hand to the request, and one to
    /// see afterwards, with [`Self::is_taken`], whether the request took the permit.
    #[cfg(any(test, feature = "test-utils"))]
    pub(crate) fn holding_shared(permit: tokio::sync::OwnedSemaphorePermit) -> (Self, Self) {
        let slot = Arc::new(Mutex::new(Some(permit)));
        (Self(slot.clone()), Self(slot))
    }

    /// Whether the permit was taken out of the slot.
    #[cfg(any(test, feature = "test-utils"))]
    pub(crate) fn is_taken(&self) -> bool {
        self.0.lock().is_ok_and(|slot| slot.is_none())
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
    /// Whether to capture an ingress timestamp at [`reserve_body_budget`] entry (enabled
    /// only when Prometheus metrics or performance logs are active).
    capture_ingress: bool,
    /// Test-only signal notified immediately after `ingress_at` is captured so HTTP tests
    /// can synchronize pauses deterministically after server-side ingress admission.
    #[cfg(any(test, feature = "test-utils"))]
    on_ingress: Option<Arc<tokio::sync::Notify>>,
}

impl BodyBudget {
    fn new(
        max_inflight_body_size: usize,
        wait_timeout: Duration,
        capture_ingress: bool,
        #[cfg(any(test, feature = "test-utils"))] on_ingress: Option<Arc<tokio::sync::Notify>>,
    ) -> Self {
        Self {
            available: Arc::new(Semaphore::new(
                max_inflight_body_size.min(Semaphore::MAX_PERMITS),
            )),
            max_body_size: AUTHRPC_MAX_BODY_SIZE.min(max_inflight_body_size),
            wait_timeout,
            capture_ingress,
            #[cfg(any(test, feature = "test-utils"))]
            on_ingress,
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
    if !budget.capture_ingress {
        return reserve_body_budget_inner(budget, request, next).await;
    }
    let ingress_at = Some(std::time::Instant::now());
    #[cfg(any(test, feature = "test-utils"))]
    if let Some(notify) = &budget.on_ingress {
        notify.notify_one();
    }
    AUTHRPC_INGRESS_AT
        .scope(ingress_at, reserve_body_budget_inner(budget, request, next))
        .await
}

async fn reserve_body_budget_inner(budget: BodyBudget, request: Request, next: Next) -> Response {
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
    /// The IPC socket, when one was asked for.
    ipc: Option<(IpcListener, RpcApiContext)>,
    /// Gates and tracks detached `engine_newPayload` classification tasks so Auth-RPC
    /// shutdown drains them instead of cancelling bad-block/sync side effects.
    authrpc_classifier_gate: AuthRpcClassifierGate,
    /// Bounded drain handle for the off-executor block log worker so graceful node
    /// shutdown flushes accepted telemetry/performance logs and any pending activation
    /// banner before `authrpc_done` completes.
    authrpc_log_drain: ethrex_blockchain::DeferredLogDrainHandle,
    /// Cancelled as soon as Auth-RPC has finished draining connections, handlers,
    /// classifiers, and runtime teardown — independent of public HTTP/WS server shutdown.
    authrpc_done: CancellationToken,
    /// Receiver for the consensus-liveness monitor; its sender lives in the Auth-RPC
    /// handler state and drops when the servers stop.
    consensus_receiver: tokio::sync::watch::Receiver<()>,
    /// Observed by graceful shutdown and the background tasks so a node-wide cancellation
    /// (Ctrl+C or a fatal subsystem) tears the RPC servers down cleanly.
    cancel_token: CancellationToken,
    /// Notified once Auth-RPC is bound and actively serving so startup warm-start can begin.
    blockchain: Arc<Blockchain>,
}

impl BoundRpc {
    /// Returns the actual bound local socket address of the Auth-RPC listener (useful when bound
    /// to an ephemeral `:0` port).
    pub fn authrpc_local_addr(&self) -> std::io::Result<SocketAddr> {
        self.authrpc.0.local_addr()
    }

    /// Returns a token cancelled once the Auth-RPC server has finished draining
    /// connections, handlers, detached payload classifiers, and dedicated runtime
    /// teardown — independent of public HTTP/WS connections.
    pub fn authrpc_done(&self) -> CancellationToken {
        self.authrpc_done.clone()
    }

    /// Returns a shutdown handle reporting both Auth-RPC teardown completion and whether all
    /// HTTP handlers, detached classifiers, admitted store writes, and `block_executor` jobs
    /// drained cleanly before teardown finished.
    pub fn authrpc_shutdown_handle(&self) -> AuthRpcShutdownHandle {
        AuthRpcShutdownHandle {
            done: self.authrpc_done.clone(),
            clean_drain: self.authrpc_classifier_gate.drained_cleanly_flag(),
        }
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

        let config = HttpServerConfig::default();
        let (http_listener, http_router) = self.http;
        let http_server = server::serve(
            http_listener,
            http_router,
            config,
            shutdown_signal(cancel_token.clone()),
        );

        // The Engine API gets a runtime of its own, so no public RPC load can delay it.
        let (authrpc_listener, authrpc_router) = self.authrpc;
        let authrpc_done = self.authrpc_done;
        let authrpc_classifier_gate = self.authrpc_classifier_gate;
        let authrpc_log_drain = self.authrpc_log_drain;
        let authrpc_cancel = cancel_token.clone();
        let authrpc_blockchain = self.blockchain;
        let authrpc_server = async move {
            let _done_guard = authrpc_done.drop_guard();
            let res = serve_authrpc_isolated_with_ready(
                authrpc_listener,
                authrpc_router,
                authrpc_cancel,
                authrpc_classifier_gate,
                Some(authrpc_blockchain),
            )
            .await;
            let drain_deadline = std::time::Instant::now() + AUTHRPC_LOG_DRAIN_TIMEOUT;
            let _ = authrpc_log_drain.drain_until(drain_deadline).await;
            res
        };

        let ws_shutdown = shutdown_signal(cancel_token.clone());
        let ws_server = async move {
            match self.ws {
                Some((ws_listener, ws_router)) => {
                    server::serve(ws_listener, ws_router, config, ws_shutdown).await
                }
                None => Ok(()),
            }
        };

        let ipc_shutdown = shutdown_signal(cancel_token.clone());
        let ipc_server = async move {
            match self.ipc {
                Some((ipc_listener, context)) => ipc_listener.serve(context, ipc_shutdown).await,
                None => Ok(()),
            }
        };

        tokio::try_join!(authrpc_server, http_server, ws_server, ipc_server)
            .map_err(|e| RpcErr::Internal(e.to_string()))?;
        Ok(())
    }
}

/// Worker count for the dedicated Auth-RPC Tokio runtime. Engine API traffic is low-QPS
/// (`engine_getBlobs`, `engine_newPayload`, `engine_forkchoiceUpdated`) and mostly waits on
/// `block_executor`; more than one worker keeps an initial payload build, which runs on the
/// runtime, from holding up the next call.
const AUTHRPC_RUNTIME_WORKERS: usize = 4;

/// Maximum time the Auth-RPC server may spend draining open HTTP connections after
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
/// shutdown after the server and classifier tasks finish draining.
const AUTHRPC_RUNTIME_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(5);

/// Maximum time Auth-RPC shutdown waits for accepted off-executor block performance and
/// correlation logs to finish emitting before completing `authrpc_done`.
const AUTHRPC_LOG_DRAIN_TIMEOUT: Duration = Duration::from_secs(2);

/// Upper bound on total Auth-RPC shutdown time (connection drain + handler cancel grace +
/// classifier drain + classifier cancel grace + admitted write drain + runtime blocking
/// shutdown + deferred log drain + margin). Used
/// by node shutdown so the database is not flushed/closed while Auth-RPC classifiers or
/// handlers are still running.
pub const AUTHRPC_MAX_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(
    AUTHRPC_DRAIN_TIMEOUT.as_secs()
        + AUTHRPC_HANDLER_CANCEL_GRACE.as_secs()
        + AUTHRPC_CLASSIFIER_DRAIN_TIMEOUT.as_secs()
        + AUTHRPC_HANDLER_CANCEL_GRACE.as_secs()
        + AUTHRPC_ADMITTED_WRITE_DRAIN_TIMEOUT.as_secs()
        + AUTHRPC_RUNTIME_SHUTDOWN_TIMEOUT.as_secs()
        + AUTHRPC_LOG_DRAIN_TIMEOUT.as_secs()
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
struct AbortOnDrop<T = ()>(tokio::task::JoinHandle<T>);

impl<T> Drop for AbortOnDrop<T> {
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
) -> (Result<(), std::io::Error>, bool) {
    let force_cancel = CancellationToken::new();
    let active_requests = TaskTracker::new();
    let layer_shutdown = shutdown.clone();
    let layer_cancel = force_cancel.clone();
    let layer_requests = active_requests.clone();
    // Wrap the router so that:
    // 1. Once graceful `shutdown` begins, brand-new requests racing on an existing keep-alive or
    //    HTTP/2 connection are rejected immediately with `503 Service Unavailable` instead of
    //    starting fresh block execution during teardown, while requests ALREADY inside
    //    `next.run(req)` continue to finish cleanly up to `drain_timeout`.
    // 2. If graceful draining hits `drain_timeout`, cancelling `force_cancel` immediately aborts
    //    every remaining active request handler (including on the shared-runtime fallback) and
    //    prevents any handler from writing to the store after shutdown returns.
    let router = router.layer(middleware::from_fn(move |req: Request, next: Next| {
        let shutdown = layer_shutdown.clone();
        let cancel = layer_cancel.clone();
        let requests = layer_requests.clone();
        async move {
            // Acquire the request token *before* checking `shutdown`/`cancel` so shutdown's
            // `cancel() -> close() -> wait()` ordering guarantees no handler can enter
            // `next.run(req)` after `active_requests.wait()` returns.
            let _req_token = requests.token();
            if shutdown.is_cancelled() || cancel.is_cancelled() {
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
    // `server::serve` gives the Engine API what every RPC listener gets: `TCP_NODELAY`,
    // HTTP/1.1 or cleartext HTTP/2 per connection, and the header read timeout.
    let serve_fut = server::serve(
        listener,
        router,
        HttpServerConfig::default(),
        shutdown.cancelled_owned(),
    );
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
    let handlers_drained = timeout(AUTHRPC_HANDLER_CANCEL_GRACE, active_requests.wait())
        .await
        .is_ok();
    if !handlers_drained {
        warn!(
            remaining = active_requests.len(),
            "{label} still had active request handlers after cancel grace period"
        );
    }
    (serve_res, handlers_drained)
}

#[cfg(test)]
async fn serve_authrpc_fallback(
    std_listener: std::net::TcpListener,
    authrpc_router: Router,
    cancel_token: CancellationToken,
    classifier_gate: AuthRpcClassifierGate,
    drain_timeout: Duration,
    classifier_drain_timeouts: ClassifierDrainTimeouts,
) -> Result<(), std::io::Error> {
    serve_authrpc_fallback_with_ready(
        std_listener,
        authrpc_router,
        cancel_token,
        classifier_gate,
        drain_timeout,
        classifier_drain_timeouts,
        None,
    )
    .await
}

async fn serve_authrpc_fallback_with_ready(
    std_listener: std::net::TcpListener,
    authrpc_router: Router,
    cancel_token: CancellationToken,
    classifier_gate: AuthRpcClassifierGate,
    drain_timeout: Duration,
    classifier_drain_timeouts: ClassifierDrainTimeouts,
    on_ready: Option<Arc<Blockchain>>,
) -> Result<(), std::io::Error> {
    let listener = TcpListener::from_std(std_listener)?;
    if let Some(blockchain) = on_ready {
        blockchain.notify_rpc_ready();
    }
    // Derive from `cancel_token` so root shutdown (`SIGTERM` / fatal subsystem) propagates
    // synchronously into Auth-RPC request admission without waiting for a main-runtime task hop,
    // while `_signal_forwarder` still forwards standalone `ctrl_c()` into this child token only.
    let fallback_shutdown = cancel_token.child_token();
    let _shutdown_guard = fallback_shutdown.clone().drop_guard();
    let signal_shutdown = fallback_shutdown.clone();
    let _signal_forwarder = AbortOnDrop(tokio::spawn(async move {
        shutdown_signal(cancel_token).await;
        signal_shutdown.cancel();
    }));
    let (res, handlers_drained) = serve_axum_with_bounded_drain(
        listener,
        authrpc_router,
        fallback_shutdown,
        drain_timeout,
        "Auth-RPC fallback server",
    )
    .await;
    let writers_drained = classifier_gate
        .close_and_drain(classifier_drain_timeouts)
        .await;
    classifier_gate.mark_clean_drain(handlers_drained && writers_drained);
    res
}

/// Serves Auth-RPC on its own dedicated Tokio runtime and OS epoll IO driver so P2P gossip,
/// public HTTP/WS RPC, or Tokio LIFO-slot scheduling on the main runtime can never stall
/// `engine_newPayload` or `engine_getBlobs`.
///
/// Falls back cleanly to serving on the current Tokio runtime if spawning the dedicated
/// runtime thread or building its Tokio runtime fails or panics.
#[cfg(test)]
async fn serve_authrpc_isolated(
    authrpc_listener: TcpListener,
    authrpc_router: Router,
    cancel_token: CancellationToken,
    classifier_gate: AuthRpcClassifierGate,
) -> Result<(), std::io::Error> {
    serve_authrpc_isolated_with_ready(
        authrpc_listener,
        authrpc_router,
        cancel_token,
        classifier_gate,
        None,
    )
    .await
}

async fn serve_authrpc_isolated_with_ready(
    authrpc_listener: TcpListener,
    authrpc_router: Router,
    cancel_token: CancellationToken,
    classifier_gate: AuthRpcClassifierGate,
    on_ready: Option<Arc<Blockchain>>,
) -> Result<(), std::io::Error> {
    serve_authrpc_isolated_with_timeouts_and_ready(
        authrpc_listener,
        authrpc_router,
        cancel_token,
        classifier_gate,
        AUTHRPC_DRAIN_TIMEOUT,
        ClassifierDrainTimeouts::DEFAULT,
        AUTHRPC_RUNTIME_SHUTDOWN_TIMEOUT,
        on_ready,
    )
    .await
}

#[cfg(test)]
async fn serve_authrpc_isolated_with_timeouts(
    authrpc_listener: TcpListener,
    authrpc_router: Router,
    cancel_token: CancellationToken,
    classifier_gate: AuthRpcClassifierGate,
    drain_timeout: Duration,
    classifier_drain_timeouts: ClassifierDrainTimeouts,
    runtime_shutdown_timeout: Duration,
) -> Result<(), std::io::Error> {
    serve_authrpc_isolated_with_timeouts_and_ready(
        authrpc_listener,
        authrpc_router,
        cancel_token,
        classifier_gate,
        drain_timeout,
        classifier_drain_timeouts,
        runtime_shutdown_timeout,
        None,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn serve_authrpc_isolated_with_timeouts_and_ready(
    authrpc_listener: TcpListener,
    authrpc_router: Router,
    cancel_token: CancellationToken,
    classifier_gate: AuthRpcClassifierGate,
    drain_timeout: Duration,
    classifier_drain_timeouts: ClassifierDrainTimeouts,
    runtime_shutdown_timeout: Duration,
    on_ready: Option<Arc<Blockchain>>,
) -> Result<(), std::io::Error> {
    let std_listener = authrpc_listener.into_std()?;
    std_listener.set_nonblocking(true)?;

    // Derive from `cancel_token` so root shutdown (`SIGTERM` / fatal subsystem) propagates
    // synchronously into the isolated Auth-RPC middleware even if the main Tokio runtime is
    // saturated, while `_signal_forwarder` still forwards standalone `ctrl_c()` into this child
    // token without cancelling the caller's `cancel_token`.
    let authrpc_shutdown = cancel_token.child_token();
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

            let drain_classifiers = thread_classifiers.clone();
            let (serve_result, drained_cleanly) = rt.block_on(async move {
                let listener = match TcpListener::from_std(std_listener) {
                    Ok(listener) => listener,
                    Err(err) => {
                        let _ = startup_tx.send(AuthRpcStartup::Fatal(err));
                        return (Ok(()), false);
                    }
                };
                let _ = startup_tx.send(AuthRpcStartup::Ready);

                // Bound connection draining inside the dedicated runtime so a stalled
                // client (or a dropped outer serving future) cannot keep this OS thread
                // alive indefinitely.
                let (serve_res, handlers_drained) = serve_axum_with_bounded_drain(
                    listener,
                    authrpc_router,
                    thread_shutdown,
                    drain_timeout,
                    "Dedicated Auth-RPC server",
                )
                .await;
                // Atomically close new classifier/executor admission and drain all in-flight
                // `engine_newPayload` classifier tasks, admitted store writes, and synchronous
                // `block_executor` jobs before tearing down the runtime so bad-block recording,
                // sync triggers, and block storage writes complete cleanly.
                let writers_drained = drain_classifiers
                    .close_and_drain(classifier_drain_timeouts)
                    .await;
                (serve_res, handlers_drained && writers_drained)
            });
            // Shut down the dedicated runtime on this non-Tokio OS thread *before*
            // signalling completion (dropping a Tokio runtime on another runtime's worker
            // thread panics, and signalling after shutdown avoids needing `spawn_blocking`
            // to join the OS thread under thread exhaustion).
            rt.shutdown_timeout(runtime_shutdown_timeout);
            thread_classifiers.mark_clean_drain(drained_cleanly);
            let _ = result_tx.send(serve_result);
        });

    match spawn_res {
        Ok(handle) => match startup_rx.await {
            Ok(AuthRpcStartup::Ready) => {
                if let Some(blockchain) = on_ready {
                    blockchain.notify_rpc_ready();
                }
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
                serve_authrpc_fallback_with_ready(
                    std_listener,
                    authrpc_router,
                    cancel_token,
                    classifier_gate,
                    drain_timeout,
                    classifier_drain_timeouts,
                    on_ready,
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
                    return serve_authrpc_fallback_with_ready(
                        std_listener,
                        authrpc_router,
                        cancel_token,
                        classifier_gate,
                        drain_timeout,
                        classifier_drain_timeouts,
                        on_ready,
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
            serve_authrpc_fallback_with_ready(
                std_listener,
                authrpc_router,
                cancel_token,
                classifier_gate,
                drain_timeout,
                classifier_drain_timeouts,
                on_ready,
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
        Default::default(),
        None,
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

/// Fast, non-listening startup preflight check verifying that `addr` is not already occupied by
/// an active listening socket (while permitting fast rolling restarts over lingering `TIME_WAIT`
/// sockets on Unix via `SO_REUSEADDR`) and immediately releasing the socket without ever calling
/// `listen()`.
///
/// Using this on non-destructive steady-state restarts keeps Auth-RPC completely out of
/// `TCP_LISTEN` during DB open, `.lidx`/`.sflt` sidecar loading, and head reconciliation so
/// consensus clients immediately receive `ECONNREFUSED` instead of queuing `engine_newPayload`
/// in the kernel TCP backlog for seconds before `accept()` begins.
pub fn probe_listener_available(role: RpcRole, addr: SocketAddr) -> Result<(), RpcStartupError> {
    let map_err = |source| RpcStartupError {
        role,
        addr,
        source,
        hint: format!("Change {} to a free port.", role.flags()),
    };
    let socket = match addr {
        SocketAddr::V4(_) => TcpSocket::new_v4(),
        SocketAddr::V6(_) => TcpSocket::new_v6(),
    }
    .map_err(map_err)?;
    #[cfg(unix)]
    socket.set_reuseaddr(true).map_err(map_err)?;
    socket.bind(addr).map_err(map_err)?;
    drop(socket);
    Ok(())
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

/// Largest message, and frame, a WebSocket client may send: the HTTP request body limit and
/// the IPC message limit, so no transport takes a larger request than the others. Responses
/// and notifications the node sends are not bounded by it.
pub const WS_MAX_MESSAGE_SIZE: usize = 2 * 1024 * 1024;

/// `ws` with the size limits every RPC WebSocket upgrade applies to what clients send (see
/// [`WS_MAX_MESSAGE_SIZE`]).
pub fn limit_websocket_messages(ws: WebSocketUpgrade) -> WebSocketUpgrade {
    ws.max_message_size(WS_MAX_MESSAGE_SIZE)
        .max_frame_size(WS_MAX_MESSAGE_SIZE)
}

/// WebSocket upgrade handler. Shared by the merged HTTP listener (as the `GET` route) and
/// the standalone WebSocket listener. A `GET` without a valid upgrade is rejected by
/// [`WebSocketUpgrade`] with a 4xx status (`400` for missing/invalid upgrade headers).
async fn ws_upgrade_handler(
    ws: WebSocketUpgrade,
    State(ctx): State<Arc<RpcApiContext>>,
) -> axum::response::Response {
    limit_websocket_messages(ws).on_upgrade(|socket| serve_public_websocket(socket, ctx))
}

/// Serves a public WebSocket connection as [`serve_websocket`] does, with each request
/// served as [`dispatch_public_request`] serves it and each message as
/// [`serve_public_message`] does, so a batch shares its account reads as over HTTP.
async fn serve_public_websocket(mut socket: WebSocket, context: Arc<RpcApiContext>) {
    let route_context = Arc::clone(&context);
    let route = move |request: RpcRequest| {
        let context = Arc::clone(&route_context);
        async move { dispatch_public_request(&request, &context).await }
    };
    run_connection(&mut WsTransport(&mut socket), &context, &route, |wrapper| {
        spawn_public(wrapper, Arc::clone(&context))
    })
    .await;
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
pub(crate) const MAX_BATCH_SIZE: usize = 1000;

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
/// is left out of the total: its parser refuses it with -32602 and its own id at the
/// first key past the cap, before any trie work, so it costs the batch nothing.
pub(crate) fn batch_proof_keys_error(requests: &[RpcRequest]) -> Option<RpcErr> {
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

/// Time a public HTTP request has to deliver its whole body once its headers are in, as
/// on the Auth-RPC port. Without it, a body that trickles in would hold its connection and
/// its buffered bytes indefinitely.
pub(crate) const PUBLIC_BODY_READ_TIMEOUT: Duration = Duration::from_secs(30);

async fn parse_public_http_request(
    request: Request,
) -> Result<Result<RpcRequestWrapper, serde_json::Error>, Box<Response>> {
    let body = match timeout(PUBLIC_BODY_READ_TIMEOUT, Bytes::from_request(request, &())).await {
        Ok(Ok(body)) => body,
        Ok(Err(rejection)) => return Err(Box::new(rejection.into_response())),
        Err(_) => {
            let error = RpcErr::InvalidRequest(format!(
                "request body not received within {} seconds",
                PUBLIC_BODY_READ_TIMEOUT.as_secs_f64()
            ));
            return Err(Box::new(json_http_response(
                StatusCode::REQUEST_TIMEOUT,
                null_id_error_bytes(error),
            )));
        }
    };
    let parsed = match std::str::from_utf8(&body) {
        Ok(text) => serde_json::from_str::<RpcRequestWrapper>(text),
        // The rejection a `String` body gets, as before.
        Err(error) => {
            return Err(Box::new(
                (
                    StatusCode::BAD_REQUEST,
                    format!("Request body didn't contain valid UTF-8: {error}"),
                )
                    .into_response(),
            ));
        }
    };
    drop(body);
    Ok(parsed)
}

/// Serves a public HTTP request. The body is taken as the bytes hyper read, checked to be
/// UTF-8 in place, parsed, and dropped before any method runs: the parsed requests own
/// what they need.
pub(crate) async fn handle_http_request(
    State(service_context): State<Arc<RpcApiContext>>,
    request: Request,
) -> Response {
    let parsed = match parse_public_http_request(request).await {
        Ok(parsed) => parsed,
        Err(response) => return *response,
    };
    json_http_response_bytes(
        StatusCode::OK,
        serve_public_body(&service_context, parsed).await,
    )
}

/// Serves an HTTP JSON-RPC request on a strictly read-only replica reusing the zero-clone
/// `dispatch_public_request` fast path while failing closed (`-32601`) before dispatch for any
/// method rejected by `is_allowed_method`.
pub async fn serve_read_only_http_request(
    context: &RpcApiContext,
    request: Request,
    is_allowed_method: fn(&str) -> bool,
) -> Response {
    let (response, _) =
        serve_read_only_http_request_with(request, || context, |ctx| *ctx, is_allowed_method).await;
    response
}

/// Like [`serve_read_only_http_request`], but reads, parses, and validates the HTTP JSON-RPC
/// envelope BEFORE calling `load_context` so slow or malformed clients cannot pin a retired
/// storage generation, and returns the loaded handle so callers retain explicit ownership.
pub async fn serve_read_only_http_request_with<H, F, G>(
    request: Request,
    load_context: F,
    context_ref: G,
    is_allowed_method: fn(&str) -> bool,
) -> (Response, Option<H>)
where
    F: FnOnce() -> H,
    G: Fn(&H) -> &RpcApiContext,
{
    let parsed = match parse_public_http_request(request).await {
        Ok(parsed) => parsed,
        Err(response) => return (*response, None),
    };
    let Ok(wrapper) = parsed else {
        const PARSE_ERROR_JSON: &[u8] =
            br#"{"jsonrpc":"2.0","id":null,"error":{"code":-32700,"message":"Parse error: invalid JSON request body"}}"#;
        return (
            json_http_response(StatusCode::OK, PARSE_ERROR_JSON.to_vec()),
            None,
        );
    };
    if let Some(err) = validate_batch(&wrapper) {
        let bytes: ResponseBytes = serde_json::to_vec(&err).unwrap_or_default().into();
        return (json_http_response_bytes(StatusCode::OK, bytes), None);
    }
    let handle = load_context();
    let bytes = serve_read_only_wrapper(context_ref(&handle), wrapper, is_allowed_method).await;
    (
        json_http_response_bytes(StatusCode::OK, bytes),
        Some(handle),
    )
}

async fn serve_read_only_wrapper(
    context: &RpcApiContext,
    wrapper: RpcRequestWrapper,
    is_allowed_method: fn(&str) -> bool,
) -> ResponseBytes {
    match wrapper {
        RpcRequestWrapper::Single(request) => {
            serve_read_only_request(&request, context, is_allowed_method).await
        }
        RpcRequestWrapper::Multiple(requests) => {
            serve_batch(requests, |request| async move {
                serve_read_only_request(&request, context, is_allowed_method).await
            })
            .await
        }
    }
}

async fn serve_read_only_request(
    request: &RpcRequest,
    context: &RpcApiContext,
    is_allowed_method: fn(&str) -> bool,
) -> ResponseBytes {
    if !is_allowed_method(&request.method) {
        return response_parts(
            &request.id,
            Err(RpcErr::MethodNotFound(format!(
                "method {} is not allowed on a read-only RPC replica",
                request.method
            ))),
        );
    }
    if let Err(err) = public_namespace(request, context) {
        return response_parts(&request.id, Err(err));
    }
    match check_read_only_by_hash_canonical_guard(request, context) {
        Ok(true) => {
            return response_parts::<RpcErr>(
                &request.id,
                Ok(RpcOutput::Raw(Bytes::from_static(b"null"))),
            );
        }
        Ok(false) => {}
        Err(err) => return response_parts(&request.id, Err(err)),
    }
    if let Err(err) = enforce_read_only_require_canonical(request, context) {
        return response_parts(&request.id, Err(err));
    }
    if request.method == "eth_syncing" && context.syncer.is_none() {
        return response_parts::<RpcErr>(
            &request.id,
            Ok(RpcOutput::Raw(Bytes::from_static(b"false"))),
        );
    }
    if request.method == "net_peerCount" && context.peer_handler.is_none() {
        return response_parts::<RpcErr>(
            &request.id,
            Ok(RpcOutput::Raw(Bytes::from_static(b"\"0x0\""))),
        );
    }
    serve_public_request(request, context).await
}

/// Enforces EIP-1898 `requireCanonical: true` on read-only replicas BEFORE dispatch so a
/// canonical-only query specifying a noncanonical sibling or a block above the verified read-only
/// head ceiling is rejected cleanly instead of resolving directly by hash.
fn enforce_read_only_require_canonical(
    request: &RpcRequest,
    context: &RpcApiContext,
) -> Result<(), RpcErr> {
    let Some(params) = &request.params else {
        return Ok(());
    };
    for raw in params {
        let text = raw.get();
        // Inspect every JSON object parameter so legally escaped keys (e.g. `\u0072equireCanonical`)
        // are decoded and enforced identically to plain ASCII keys.
        if !text.trim_start().starts_with('{') {
            continue;
        }
        let Ok(Value::Object(map)) = serde_json::from_str::<Value>(text) else {
            continue;
        };
        let Some(req_canon) = map.get("requireCanonical") else {
            continue;
        };
        let Some(require_canonical) = req_canon.as_bool() else {
            return Err(RpcErr::BadParams(
                "EIP-1898 `requireCanonical` must be a boolean".to_string(),
            ));
        };
        if !require_canonical {
            continue;
        }
        if let Some(hash_str) = map.get("blockHash").and_then(Value::as_str)
            && let Ok(block_hash) = hash_str.parse::<ethrex_common::H256>()
        {
            let is_canonical = match context.storage.get_block_number_sync(block_hash)? {
                Some(number) => {
                    context.storage.get_canonical_block_hash_sync(number)? == Some(block_hash)
                }
                None => false,
            };
            if !is_canonical {
                return Err(RpcErr::ServerError(format!(
                    "block {block_hash:#x} is not part of the canonical chain"
                )));
            }
        }
    }
    Ok(())
}

/// Guards all height-resolving transaction/count RPC methods (both `*ByHash*` and the
/// `*ByNumber*` aliases that also accept `BlockIdentifierOrHash::Hash`) on read-only replicas so
/// a stored noncanonical sibling hash (or a block above the verified read-only head ceiling)
/// returns `null` rather than falling back to the canonical block at that height and attributing
/// another block's transaction or count to the supplied hash.
///
/// Parses using the real handler's `RpcHandler::parse` so invalid parameter counts or formats
/// continue returning the exact `-32602` error. Returns `Ok(true)` when the replica should answer
/// `null` directly.
fn check_read_only_by_hash_canonical_guard(
    request: &RpcRequest,
    context: &RpcApiContext,
) -> Result<bool, RpcErr> {
    let block_hash = match request.method.as_str() {
        "eth_getTransactionByBlockHashAndIndex" => {
            GetTransactionByBlockHashAndIndexRequest::parse(&request.params)?.block
        }
        "eth_getRawTransactionByBlockHashAndIndex"
        | "eth_getRawTransactionByBlockNumberAndIndex" => {
            match GetRawTransactionByBlockAndIndex::parse(&request.params)?.block {
                crate::types::block_identifier::BlockIdentifierOrHash::Hash(hash) => hash,
                crate::types::block_identifier::BlockIdentifierOrHash::Identifier(_) => {
                    return Ok(false);
                }
            }
        }
        "eth_getBlockTransactionCountByHash" | "eth_getBlockTransactionCountByNumber" => {
            match GetBlockTransactionCountRequest::parse(&request.params)?.block {
                crate::types::block_identifier::BlockIdentifierOrHash::Hash(hash) => hash,
                crate::types::block_identifier::BlockIdentifierOrHash::Identifier(_) => {
                    return Ok(false);
                }
            }
        }
        "eth_getUncleCountByBlockHash" | "eth_getUncleCountByBlockNumber" => {
            match GetUncleCountRequest::parse(&request.params)?.block {
                crate::types::block_identifier::BlockIdentifierOrHash::Hash(hash) => hash,
                crate::types::block_identifier::BlockIdentifierOrHash::Identifier(_) => {
                    return Ok(false);
                }
            }
        }
        _ => return Ok(false),
    };
    let is_canonical = match context.storage.get_block_number_sync(block_hash)? {
        Some(number) => context.storage.get_canonical_block_hash_sync(number)? == Some(block_hash),
        None => false,
    };
    Ok(!is_canonical)
}

/// The response to a public request body (one request or a batch), parsed or not.
pub(crate) async fn serve_public_body(
    context: &RpcApiContext,
    parsed: Result<RpcRequestWrapper, serde_json::Error>,
) -> ResponseBytes {
    let Ok(wrapper) = parsed else {
        let mut buf = Vec::with_capacity(96);
        write_response(
            &mut buf,
            &RpcRequestId::String(String::new()),
            Err::<RpcOutput, _>(RpcErr::ServerError("Invalid request body".to_string())),
        );
        return buf.into();
    };
    if let Some(err) = validate_batch(&wrapper) {
        return serde_json::to_vec(&err).unwrap_or_default().into();
    }
    serve_public_message(wrapper, context).await
}

/// The response to a message on a public endpoint, one request or a batch, as HTTP,
/// WebSocket and IPC serve it, each request as [`dispatch_public_request`] serves it. The
/// `eth_getBalance` and `eth_getTransactionCount` requests of a batch share their state
/// reads (see [`eth::account::BatchAccountReads`]).
pub(crate) async fn serve_public_message(
    wrapper: RpcRequestWrapper,
    context: &RpcApiContext,
) -> ResponseBytes {
    match wrapper {
        RpcRequestWrapper::Single(request) => serve_public_request(&request, context).await,
        RpcRequestWrapper::Multiple(requests) => {
            // A batch whose answers may depend on the order its requests run in reads no
            // account ahead of them.
            let shared_reads = if requests
                .iter()
                .any(|request| is_order_sensitive(&request.method))
            {
                eth::account::BatchAccountReads::default()
            } else {
                eth::account::BatchAccountReads::read(
                    requests
                        .iter()
                        .filter(|request| public_namespace(request, context).is_ok()),
                    context,
                )
                .await
            };
            let shared_reads = &shared_reads;
            serve_batch(requests, |request| async move {
                if let Some(response) = serve_shared_account_read(&request, context, shared_reads) {
                    return response;
                }
                serve_public_request(&request, context).await
            })
            .await
        }
    }
}

#[cfg(test)]
thread_local! {
    /// Requests this thread answered from a batch's shared account reads, counted so tests
    /// can tell that batches share them.
    static SHARED_ACCOUNT_READ_ANSWERS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// [`serve_public_request`] for a request of a batch whose account `reads` holds: checked
/// as on its own, answered from `reads`, and recorded as taking the time from the start of
/// the batch's reads to its answer. `None` for any other request.
fn serve_shared_account_read(
    request: &RpcRequest,
    context: &RpcApiContext,
    reads: &eth::account::BatchAccountReads,
) -> Option<ResponseBytes> {
    if public_namespace(request, context).is_err() {
        return None;
    }
    let (result, reads_started) = reads.answer(request)?;
    #[cfg(test)]
    SHARED_ACCOUNT_READ_ANSWERS.with(|answers| answers.set(answers.get() + 1));
    record_rpc_answer(request, reads_started.elapsed(), &result);
    Some(response_parts(&request.id, result))
}

/// The response to one request on a public endpoint.
pub(crate) async fn serve_public_request(
    request: &RpcRequest,
    context: &RpcApiContext,
) -> ResponseBytes {
    let result = dispatch_public_request(request, context).await;
    response_parts(&request.id, result)
}

/// Most requests of one batch served at once. Responses keep the order of the requests
/// whatever order they finish in.
const MAX_BATCH_CONCURRENCY: usize = 16;

/// Most requests of one batch that run the EVM at once, so a batch of calls takes no more
/// than this much of the node's shared EVM queue.
const MAX_BATCH_EVM_CONCURRENCY: usize = 2;

/// Most bytes the responses of one batch may take. Every response is kept until the last one is
/// ready, so without this a thousand requests for large results, each fine on its own, would
/// take gigabytes.
pub(crate) const MAX_BATCH_RESPONSE_BYTES: usize = 64 * 1024 * 1024;

/// What the responses of a batch may still take.
struct BatchResponseBudget {
    max_bytes: usize,
    left: AtomicUsize,
}

impl BatchResponseBudget {
    fn new(max_bytes: usize) -> Self {
        Self {
            max_bytes,
            left: AtomicUsize::new(max_bytes),
        }
    }

    /// Serves `request` with `serve_one` and gives its response, or an error in its place if
    /// it does not fit. Nothing is left after such a response, and once nothing is left
    /// requests are answered with the error without being served.
    ///
    /// A response no longer than the error is always given: it takes no more than that, and
    /// tells the client what became of a request that may have had an effect.
    async fn serve<F, Fut, R>(&self, request: RpcRequest, serve_one: &F) -> ResponseBytes
    where
        F: Fn(RpcRequest) -> Fut,
        Fut: std::future::Future<Output = R>,
        R: Into<ResponseBytes>,
    {
        let id = request.id.clone();
        let refusal = || {
            response_parts(
                &id,
                Err::<RpcOutput, _>(RpcErr::LimitExceeded(format!(
                    "batch response too large (max {} bytes in total)",
                    self.max_bytes
                ))),
            )
        };
        if self.left.load(Ordering::Relaxed) == 0 {
            return refusal();
        }
        let response = serve_one(request).await.into();
        let len = response.len();
        let fits = self
            .left
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |left| {
                left.checked_sub(len)
            })
            .is_ok();
        if fits {
            return response;
        }
        let refusal = refusal();
        if len <= refusal.len() {
            return response;
        }
        self.left.store(0, Ordering::Relaxed);
        refusal
    }
}

/// Methods whose effect, or whose answer, depends on the requests before them in the same
/// batch. A batch holding one is served in order, one request at a time.
fn is_order_sensitive(method: &str) -> bool {
    matches!(
        method,
        "eth_sendRawTransaction"
            | "eth_sendTransaction"
            | "eth_newFilter"
            | "eth_newBlockFilter"
            | "eth_newPendingTransactionFilter"
            | "eth_uninstallFilter"
            | "eth_getFilterChanges"
            | "eth_getFilterLogs"
            | "eth_subscribe"
            | "eth_unsubscribe"
            | "debug_setHead"
    ) || method.starts_with("admin_")
        || method.starts_with("testing_")
        || method.starts_with("engine_")
}

/// Methods that execute transactions, including the ones that re-execute blocks to build
/// an execution witness.
fn runs_evm(method: &str) -> bool {
    matches!(
        method,
        "eth_call"
            | "eth_estimateGas"
            | "eth_createAccessList"
            | "eth_callBundle"
            | "eth_simulateV1"
            | "debug_traceCall"
            | "debug_traceTransaction"
            | "debug_traceBlockByNumber"
            | "debug_traceBlockByHash"
            | "debug_executionWitness"
            | "debug_executionWitnessByBlockHash"
            | "eth_queryTraces"
            | "eth_queryTransfers"
    )
}

/// Methods answered from memory, whose handlers never wait on anything: a batch of only
/// these is served one request after the other, as running them concurrently would only
/// add the cost of tracking each request's future.
fn is_answered_from_memory(method: &str) -> bool {
    matches!(
        method,
        "eth_chainId"
            | "eth_blockNumber"
            | "net_version"
            | "net_listening"
            | "web3_clientVersion"
            | "web3_sha3"
    )
}

/// Serves a batch with `serve_one` and joins the responses into one JSON array, in the
/// requests' order (see [`write_batch_vectored`]). Independent requests run concurrently,
/// bounded by [`MAX_BATCH_CONCURRENCY`]; a batch with an order-sensitive request runs in
/// order, as does one answered from memory throughout. Requests whose responses would take the
/// batch past [`MAX_BATCH_RESPONSE_BYTES`] are answered with an error instead.
pub(crate) async fn serve_batch<F, Fut, R>(requests: Vec<RpcRequest>, serve_one: F) -> ResponseBytes
where
    F: Fn(RpcRequest) -> Fut,
    Fut: std::future::Future<Output = R>,
    R: Into<ResponseBytes>,
{
    serve_batch_within(MAX_BATCH_RESPONSE_BYTES, requests, serve_one).await
}

/// [`serve_batch`] with at most `max_bytes` of responses.
async fn serve_batch_within<F, Fut, R>(
    max_bytes: usize,
    requests: Vec<RpcRequest>,
    serve_one: F,
) -> ResponseBytes
where
    F: Fn(RpcRequest) -> Fut,
    Fut: std::future::Future<Output = R>,
    R: Into<ResponseBytes>,
{
    let budget = BatchResponseBudget::new(max_bytes);
    let responses: Vec<ResponseBytes> = if requests
        .iter()
        .any(|request| is_order_sensitive(&request.method))
        || requests
            .iter()
            .all(|request| is_answered_from_memory(&request.method))
    {
        let mut responses = Vec::with_capacity(requests.len());
        for request in requests {
            responses.push(budget.serve(request, &serve_one).await);
        }
        responses
    } else {
        let evm_slots = Semaphore::new(MAX_BATCH_EVM_CONCURRENCY);
        let (evm_slots, serve_one, budget) = (&evm_slots, &serve_one, &budget);
        futures::stream::iter(requests)
            .map(|request| async move {
                // The semaphore is never closed, so `acquire` only fails if it were.
                let _slot = if runs_evm(&request.method) {
                    evm_slots.acquire().await.ok()
                } else {
                    None
                };
                budget.serve(request, serve_one).await
            })
            .buffered(MAX_BATCH_CONCURRENCY)
            .collect()
            .await
    };
    write_batch_vectored(responses)
}

fn is_new_payload_method(method: &str) -> bool {
    matches!(
        method,
        "engine_newPayloadV1"
            | "engine_newPayloadV2"
            | "engine_newPayloadV3"
            | "engine_newPayloadV4"
            | "engine_newPayloadV5"
            | "engine_newPayloadWithWitnessV4"
            | "engine_newPayloadWithWitnessV5"
    )
}

/// Serves an Auth-RPC request. The JWT check and the body budget run before this as
/// router layers (see [`authrpc_router`]), so only authenticated requests that fit the
/// budget get their body read and parsed. Crate-private so it can only be served behind
/// those layers.
pub(crate) async fn handle_authrpc_request(
    State(service_context): State<RpcApiContext>,
    body: String,
    body_permit: Option<BodyBudgetPermit>,
    ingress_at: Option<std::time::Instant>,
) -> Result<Response, StatusCode> {
    /// The `engine_newPayload` versions served from the raw body.
    enum RawNewPayload {
        V3,
        V4,
        V5,
    }

    enum AuthDispatch {
        PreparsedNewPayload {
            id: RpcRequestId,
            method: &'static str,
            decoded: Result<crate::engine::payload::DecodedNewPayloadV3V4, RpcErr>,
            detached_permit: tokio::sync::OwnedSemaphorePermit,
            started_at: std::time::Instant,
        },
        NewPayload {
            id: RpcRequestId,
            method: &'static str,
            version: RawNewPayload,
            param_ranges: Option<Vec<std::ops::Range<usize>>>,
            detached_permit: tokio::sync::OwnedSemaphorePermit,
        },
        Single(RpcRequest),
        Multiple(Vec<RpcRequest>),
    }

    let dispatch = {
        let allow_stream =
            body_permit.is_some() && body.len() <= MAX_STREAMING_NEW_PAYLOAD_BODY_BYTES;
        let mut params_parse_failed = false;
        let wrapper =
            match parse_authrpc_request_wrapper(&body, allow_stream, &mut params_parse_failed) {
                Ok(w) => w,
                // Only retry with the generic capped-raw parser when the specialized
                // `PreparsedNewPayload` params visitor itself failed (e.g. wrong arity or
                // malformed engine_newPayloadV3/V4 param), so the handler produces the exact
                // -32602 error with `req.id`. Envelope syntax/duplicate-key/missing-field
                // errors fail immediately without re-scanning the body.
                Err(_) if params_parse_failed => {
                    #[cfg(test)]
                    record_streaming_fallback_retry();
                    let mut unused = false;
                    match parse_authrpc_request_wrapper(&body, false, &mut unused) {
                        Ok(w) => w,
                        Err(_) => {
                            return Ok(json_http_response(
                                StatusCode::OK,
                                null_id_error_bytes(RpcErr::InvalidRequest(
                                    "could not parse JSON-RPC request body".to_string(),
                                )),
                            ));
                        }
                    }
                }
                Err(_) => {
                    return Ok(json_http_response(
                        StatusCode::OK,
                        null_id_error_bytes(RpcErr::InvalidRequest(
                            "could not parse JSON-RPC request body".to_string(),
                        )),
                    ));
                }
            };
        match wrapper {
            BorrowedRpcRequestWrapper::PreparsedNewPayload {
                id,
                method,
                payload,
            } => {
                if let Some(detached_permit) = body_permit.as_ref().and_then(BodyBudgetPermit::take)
                {
                    #[cfg(test)]
                    record_single_pass_hit();
                    let started_at = std::time::Instant::now();
                    let decoded = crate::engine::payload::decode_preparsed_new_payload_v3_v4(
                        *payload,
                        &service_context,
                    );
                    AuthDispatch::PreparsedNewPayload {
                        id,
                        method,
                        decoded,
                        detached_permit,
                        started_at,
                    }
                } else {
                    let mut unused = false;
                    match parse_authrpc_request_wrapper(&body, false, &mut unused) {
                        Ok(BorrowedRpcRequestWrapper::Single(req)) => {
                            AuthDispatch::Single(req.into_owned())
                        }
                        _ => {
                            return Ok(json_http_response(
                                StatusCode::OK,
                                null_id_error_bytes(RpcErr::InvalidRequest(
                                    "could not parse JSON-RPC request body".to_string(),
                                )),
                            ));
                        }
                    }
                }
            }
            BorrowedRpcRequestWrapper::Single(req) => {
                if let Some((method, version)) = match req.method.as_ref() {
                    "engine_newPayloadV3" => Some(("engine_newPayloadV3", RawNewPayload::V3)),
                    "engine_newPayloadV4" => Some(("engine_newPayloadV4", RawNewPayload::V4)),
                    "engine_newPayloadV5" => Some(("engine_newPayloadV5", RawNewPayload::V5)),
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
                            version,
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

    let ingress_window = if ethrex_blockchain::BLOCK_METRICS_ENABLED {
        ingress_at.map(|at| {
            ethrex_metrics::RestartWindow::from_age_secs(ethrex_metrics::restart_age_secs_at(at))
        })
    } else {
        None
    };

    if let AuthDispatch::PreparsedNewPayload {
        id,
        method,
        decoded,
        detached_permit,
        started_at,
    } = dispatch
    {
        let raw_res = Box::pin(
            crate::engine::payload::handle_preparsed_new_payload_v3_v4_raw_json(
                &id,
                body,
                detached_permit,
                decoded,
                service_context,
                ingress_at,
            ),
        )
        .await;
        ethrex_metrics::rpc::METRICS_RPC_DURATION
            .with_label_values(&["engine", method])
            .observe(started_at.elapsed().as_secs_f64());
        let outcome = match &raw_res {
            Ok(_) => RpcOutcome::Success,
            Err(err) => RpcOutcome::Error(get_error_kind(err)),
        };
        record_rpc_outcome("engine", method, outcome);
        let response = match raw_res {
            Ok(json_bytes) => (
                StatusCode::OK,
                [(axum::http::header::CONTENT_TYPE, "application/json")],
                json_bytes,
            )
                .into_response(),
            Err(err) => json_http_response(
                StatusCode::OK,
                response_bytes(&id, Err::<RpcOutput, _>(err)),
            ),
        };
        if ethrex_blockchain::BLOCK_METRICS_ENABLED
            && let (Some(at), Some(window)) = (ingress_at, ingress_window)
        {
            ethrex_metrics::blocks::METRICS_BLOCKS
                .observe_newpayload_ingress_to_response_ms_in_window(
                    window,
                    at.elapsed().as_secs_f64() * 1000.0,
                );
        }
        return Ok(response);
    }

    if let AuthDispatch::NewPayload {
        id,
        method,
        version,
        param_ranges,
        detached_permit,
    } = dispatch
    {
        let is_v4 = match version {
            RawNewPayload::V3 => false,
            RawNewPayload::V4 => true,
            RawNewPayload::V5 => {
                // Answered with the bytes the standard handler's JSON value is written as.
                let res = record_async_duration(
                    "engine",
                    method,
                    Box::pin(crate::engine::payload::handle_new_payload_v5_raw_json(
                        body,
                        param_ranges,
                        detached_permit,
                        crate::engine::payload::retained_id_bytes(&id),
                        service_context,
                        ingress_at,
                    )),
                )
                .await;
                let outcome = match &res {
                    Ok(_) => RpcOutcome::Success,
                    Err(err) => RpcOutcome::Error(get_error_kind(err)),
                };
                record_rpc_outcome("engine", method, outcome);
                let response = json_http_response(StatusCode::OK, response_bytes(&id, res));
                if ethrex_blockchain::BLOCK_METRICS_ENABLED
                    && let (Some(at), Some(window)) = (ingress_at, ingress_window)
                {
                    ethrex_metrics::blocks::METRICS_BLOCKS
                        .observe_newpayload_ingress_to_response_ms_in_window(
                            window,
                            at.elapsed().as_secs_f64() * 1000.0,
                        );
                }
                return Ok(response);
            }
        };
        let raw_res = record_async_duration(
            "engine",
            method,
            Box::pin(crate::engine::payload::handle_new_payload_v3_v4_raw_json(
                &id,
                is_v4,
                body,
                param_ranges,
                detached_permit,
                service_context,
                ingress_at,
            )),
        )
        .await;
        let outcome = match &raw_res {
            Ok(_) => RpcOutcome::Success,
            Err(err) => RpcOutcome::Error(get_error_kind(err)),
        };
        record_rpc_outcome("engine", method, outcome);
        let response = match raw_res {
            Ok(json_bytes) => (
                StatusCode::OK,
                [(axum::http::header::CONTENT_TYPE, "application/json")],
                json_bytes,
            )
                .into_response(),
            Err(err) => json_http_response(
                StatusCode::OK,
                response_bytes(&id, Err::<RpcOutput, _>(err)),
            ),
        };
        if ethrex_blockchain::BLOCK_METRICS_ENABLED
            && let (Some(at), Some(window)) = (ingress_at, ingress_window)
        {
            ethrex_metrics::blocks::METRICS_BLOCKS
                .observe_newpayload_ingress_to_response_ms_in_window(
                    window,
                    at.elapsed().as_secs_f64() * 1000.0,
                );
        }
        return Ok(response);
    }

    // All non-newPayload paths own their parsed params, so release the raw HTTP body now.
    drop(body);

    let wrapper = match dispatch {
        AuthDispatch::Single(req) => RpcRequestWrapper::Single(req),
        AuthDispatch::Multiple(requests) => RpcRequestWrapper::Multiple(requests),
        AuthDispatch::PreparsedNewPayload { .. } | AuthDispatch::NewPayload { .. } => {
            unreachable!()
        }
    };

    // Reject empty / oversize batches before any dispatch work.
    if let Some(err) = validate_batch(&wrapper) {
        return Ok(Json(err).into_response());
    }

    let (body, new_payload_count) = match wrapper {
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
                    Err(err) => Ok(json_http_response(
                        StatusCode::OK,
                        response_bytes(&req.id, Err::<RpcOutput, _>(err)),
                    )),
                };
            }
            let count = usize::from(is_new_payload_method(req.method.as_str()));
            let res =
                dispatch_authrpc_request_with_ingress(&req, service_context, ingress_at).await;
            (response_parts(&req.id, res), count)
        }
        // Engine calls in one batch keep their order: a `forkchoiceUpdated` may name the
        // block a `newPayload` before it carries.
        RpcRequestWrapper::Multiple(requests) => {
            let mut responses: Vec<ResponseBytes> = Vec::with_capacity(requests.len());
            let mut count = 0usize;
            for req in requests {
                if is_new_payload_method(req.method.as_str()) {
                    count += 1;
                }
                let res = dispatch_authrpc_request_with_ingress(
                    &req,
                    service_context.clone(),
                    ingress_at,
                )
                .await;
                responses.push(response_parts(&req.id, res));
            }
            (write_batch_vectored(responses), count)
        }
    };
    let response = json_http_response_bytes(StatusCode::OK, body);
    if ethrex_blockchain::BLOCK_METRICS_ENABLED
        && new_payload_count > 0
        && let (Some(at), Some(window)) = (ingress_at, ingress_window)
    {
        let elapsed_ms = at.elapsed().as_secs_f64() * 1000.0;
        for _ in 0..new_payload_count {
            ethrex_metrics::blocks::METRICS_BLOCKS
                .observe_newpayload_ingress_to_response_ms_in_window(window, elapsed_ms);
        }
    }
    Ok(response)
}

/// One response, as its own buffer.
fn response_bytes<E: Into<RpcErrorMetadata>>(
    id: &RpcRequestId,
    result: Result<RpcOutput, E>,
) -> Vec<u8> {
    let mut buf = Vec::with_capacity(128);
    write_response(&mut buf, id, result);
    buf
}

/// Handle a WebSocket connection.
///
/// Supports eth_subscribe / eth_unsubscribe (see [`handle_eth_subscribe`]) in addition to
/// regular JSON-RPC request-response calls that work the same as over HTTP.
///
/// The `route_request` closure handles non-subscription JSON-RPC methods.
/// L1 passes its own `map_http_requests`; L2 passes its variant so that
/// L2-specific methods (e.g. `ethrex_*`) are reachable over WebSocket.
///
/// Requests are served concurrently and their responses written as they complete, so a
/// slow call holds up neither the others nor the subscription notifications; `newHeads`
/// notifications go out ahead of the rest. The requests run on the connection's task:
/// [`serve_websocket`] runs each on a task of its own.
pub async fn handle_websocket<F, Fut, E>(
    socket: &mut WebSocket,
    context: &RpcApiContext,
    route_request: F,
) where
    F: Fn(RpcRequest) -> Fut,
    Fut: std::future::Future<Output = Result<Value, E>>,
    E: Into<RpcErrorMetadata>,
{
    let route = &route_request;
    run_connection(&mut WsTransport(socket), context, route, |wrapper| {
        serve_routed(wrapper, route)
    })
    .await;
}

/// Serves a WebSocket connection like [`handle_websocket`], with each request (or batch)
/// served on a task of its own, so even a request that keeps a thread busy cannot hold up
/// the connection's other responses or its notifications.
pub async fn serve_websocket<F, Fut, O, E>(
    mut socket: WebSocket,
    context: RpcApiContext,
    route_request: F,
) where
    F: Fn(RpcRequest) -> Fut + Clone + Send + Sync + 'static,
    Fut: std::future::Future<Output = Result<O, E>> + Send + 'static,
    O: Into<RpcOutput> + Send + 'static,
    E: Into<RpcErrorMetadata> + Send + 'static,
{
    let route = route_request.clone();
    run_connection(&mut WsTransport(&mut socket), &context, &route, |wrapper| {
        spawn_routed(wrapper, route_request.clone())
    })
    .await;
}

/// A WebSocket as a [`MessageTransport`]: text frames are messages, other frames are
/// skipped. Notifications are fed to the socket's write buffer, one text frame each, and
/// go out when it is flushed; everything else is flushed as it is written.
struct WsTransport<'a>(&'a mut WebSocket);

impl MessageTransport for WsTransport<'_> {
    async fn recv(&mut self) -> Option<Result<RpcRequestWrapper, String>> {
        loop {
            match self.0.recv().await? {
                Ok(Message::Text(text)) => {
                    return Some(crate::connection::parse_message(text.as_str()));
                }
                Ok(Message::Close(_)) | Err(_) => return None,
                Ok(_) => continue,
            }
        }
    }

    async fn send(&mut self, message: String) -> bool {
        self.0.send(Message::Text(message.into())).await.is_ok()
    }

    async fn feed_notifications(&mut self, entry: String) -> bool {
        let socket: &mut WebSocket = self.0;
        if !entry.contains('\n') {
            return futures::SinkExt::feed(socket, Message::Text(entry.into()))
                .await
                .is_ok();
        }
        let frames: Vec<Message> = entry
            .split('\n')
            .map(|notification| Message::Text(notification.to_string().into()))
            .collect();
        for frame in frames {
            if futures::SinkExt::feed(&mut *socket, frame).await.is_err() {
                return false;
            }
        }
        true
    }

    async fn flush(&mut self) -> bool {
        futures::SinkExt::flush(&mut *self.0).await.is_ok()
    }
}

/// The response to a message served with `route`: one request, or a batch served as
/// [`serve_batch`] does.
pub(crate) async fn serve_routed<R, RF, O, E>(
    wrapper: RpcRequestWrapper,
    route: &R,
) -> ResponseBytes
where
    R: Fn(RpcRequest) -> RF,
    RF: std::future::Future<Output = Result<O, E>>,
    O: Into<RpcOutput>,
    E: Into<RpcErrorMetadata>,
{
    match wrapper {
        RpcRequestWrapper::Single(request) => routed_response(request, route).await,
        RpcRequestWrapper::Multiple(requests) => {
            serve_batch(requests, |request| routed_response(request, route)).await
        }
    }
}

async fn routed_response<R, RF, O, E>(request: RpcRequest, route: &R) -> ResponseBytes
where
    R: Fn(RpcRequest) -> RF,
    RF: std::future::Future<Output = Result<O, E>>,
    O: Into<RpcOutput>,
    E: Into<RpcErrorMetadata>,
{
    let id = request.id.clone();
    let result = route(request).await;
    response_parts(&id, result.map(Into::into))
}

/// [`serve_routed`] on a task of its own. Should that task panic, every request it was
/// serving gets an internal error rather than no answer. Dropping the returned future, as
/// closing the connection does, aborts the task (see [`AbortOnDrop`]): a request whose
/// connection closed stops at its next await, running its handlers' cancellation, instead
/// of running on with no one to answer.
pub(crate) fn spawn_routed<F, Fut, O, E>(
    wrapper: RpcRequestWrapper,
    route: F,
) -> impl std::future::Future<Output = ResponseBytes>
where
    F: Fn(RpcRequest) -> Fut + Send + Sync + 'static,
    Fut: std::future::Future<Output = Result<O, E>> + Send + 'static,
    O: Into<RpcOutput> + Send + 'static,
    E: Into<RpcErrorMetadata> + Send + 'static,
{
    spawn_served(wrapper, move |wrapper| async move {
        serve_routed(wrapper, &route).await
    })
}

/// [`spawn_routed`] for a public connection, whose requests [`dispatch_public_request`]
/// serves: the message is served as [`serve_public_message`] serves it.
pub(crate) fn spawn_public(
    wrapper: RpcRequestWrapper,
    context: Arc<RpcApiContext>,
) -> impl std::future::Future<Output = ResponseBytes> {
    spawn_served(wrapper, move |wrapper| async move {
        serve_public_message(wrapper, &context).await
    })
}

/// Serves `wrapper` with `serve` on a task of its own, as [`spawn_routed`] does.
fn spawn_served<S, SF>(
    wrapper: RpcRequestWrapper,
    serve: S,
) -> impl std::future::Future<Output = ResponseBytes>
where
    S: FnOnce(RpcRequestWrapper) -> SF,
    SF: std::future::Future<Output = ResponseBytes> + Send + 'static,
{
    let ids: Vec<RpcRequestId> = match &wrapper {
        RpcRequestWrapper::Single(request) => vec![request.id.clone()],
        RpcRequestWrapper::Multiple(requests) => {
            requests.iter().map(|request| request.id.clone()).collect()
        }
    };
    let batch = matches!(wrapper, RpcRequestWrapper::Multiple(_));
    let mut task = AbortOnDrop(tokio::spawn(serve(wrapper)));
    async move {
        match (&mut task.0).await {
            Ok(response) => response,
            Err(err) => {
                tracing::error!("An RPC request task failed: {err}");
                let error_response = |id: &RpcRequestId| {
                    let error = RpcErr::Internal("the request failed to complete".to_string());
                    response_bytes(id, Err::<RpcOutput, _>(error))
                };
                if batch {
                    write_batch(ids.iter().map(|id| error_response(id).into()).collect()).into()
                } else {
                    ids.first().map(error_response).unwrap_or_default().into()
                }
            }
        }
    }
}

/// Serves a message in place, its requests one after the other: how messages holding
/// `eth_subscribe` or `eth_unsubscribe` are served.
#[cfg(test)]
async fn handle_ws_request<S, F, Fut, O, E>(
    body: &str,
    context: &RpcApiContext,
    out_tx: &S,
    subscription_ids: &mut Vec<String>,
    route_request: &F,
) -> Option<String>
where
    S: NotificationSinks + ?Sized,
    F: Fn(RpcRequest) -> Fut,
    Fut: std::future::Future<Output = Result<O, E>>,
    O: Into<RpcOutput>,
    E: Into<RpcErrorMetadata>,
{
    match crate::connection::parse_message(body) {
        Err(error_response) => Some(error_response),
        Ok(wrapper) => {
            handle_ws_wrapper(wrapper, context, out_tx, subscription_ids, route_request).await
        }
    }
}

/// [`handle_ws_request`] of a message already parsed and checked by [`parse_message`].
pub(crate) async fn handle_ws_wrapper<S, F, Fut, O, E>(
    wrapper: RpcRequestWrapper,
    context: &RpcApiContext,
    out_tx: &S,
    subscription_ids: &mut Vec<String>,
    route_request: &F,
) -> Option<String>
where
    S: NotificationSinks + ?Sized,
    F: Fn(RpcRequest) -> Fut,
    Fut: std::future::Future<Output = Result<O, E>>,
    O: Into<RpcOutput>,
    E: Into<RpcErrorMetadata>,
{
    match wrapper {
        RpcRequestWrapper::Single(req) => {
            let resp =
                process_ws_request(req, context, out_tx, subscription_ids, route_request).await?;
            Some(resp.to_string())
        }
        RpcRequestWrapper::Multiple(reqs) => {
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

async fn process_ws_request<S, F, Fut, O, E>(
    req: RpcRequest,
    context: &RpcApiContext,
    out_tx: &S,
    subscription_ids: &mut Vec<String>,
    route_request: &F,
) -> Option<Value>
where
    S: NotificationSinks + ?Sized,
    F: Fn(RpcRequest) -> Fut,
    Fut: std::future::Future<Output = Result<O, E>>,
    O: Into<RpcOutput>,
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
            let res = match route_request(req).await {
                Ok(output) => output_into_value(output.into()),
                Err(err) => Err(err.into()),
            };
            rpc_response(id, res).ok()
        }
    }
}

/// A method's output as a JSON tree.
fn output_into_value(output: RpcOutput) -> Result<Value, RpcErrorMetadata> {
    match output {
        RpcOutput::Value(value) => Ok(value),
        RpcOutput::Raw(raw) => {
            serde_json::from_slice(&raw).map_err(|error| RpcErr::Internal(error.to_string()).into())
        }
    }
}

/// Build a JSON-RPC 2.0 error response. Used for transport-level errors
/// (parse error, invalid request) where the request ID is unknown.
pub(crate) fn ws_error_response(id: Option<RpcRequestId>, code: i32, message: &str) -> String {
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
/// Supports `"newHeads"`, `"newPendingTransactions"` (hashes only), `"logs"`, `"syncing"`,
/// `"quoteRoute"` and `"quotePools"`. Registers this connection with the `SubscriptionManager`
/// actor and returns the subscription ID.
pub async fn handle_eth_subscribe<S: NotificationSinks + ?Sized>(
    req: &crate::utils::RpcRequest,
    context: &RpcApiContext,
    out_tx: &S,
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
        "newHeads" => {
            ws.subscription_manager
                .subscribe(out_tx.new_heads().clone())
                .await
        }
        "syncing" => {
            if context.syncer.is_none() {
                return Err(RpcErr::Internal(
                    "Syncing status requested but syncer is not initialized".to_string(),
                ));
            }
            let subscribed = ws
                .subscription_manager
                .subscribe_syncing(out_tx.others().clone())
                .await;
            // Has the syncing feed send the new subscriber its initial status.
            context.storage.notify_sync_status_changed();
            subscribed
        }
        "newPendingTransactions" => {
            // geth's optional second param asks for full transaction objects.
            let full_txs = crate::eth::filter::parse_pending_full_txs(params.get(1).map(|v| &**v))?;
            ws.subscription_manager
                .subscribe_pending_transactions(out_tx.others().clone(), full_txs)
                .await
        }
        "logs" => {
            let filter = parse_log_subscription_filter(params.get(1).map(|v| &**v))?;
            ws.subscription_manager
                .subscribe_logs(out_tx.others().clone(), filter)
                .await
        }
        #[cfg(feature = "quote")]
        "quoteRoute" => {
            if !context.allowed_namespaces.contains(&RpcNamespace::Quote) {
                return Err(namespace_not_enabled("quoteRoute", RpcNamespace::Quote));
            }
            crate::quote::subscribe_route(
                params.get(1).map(|v| &**v),
                context,
                out_tx.others().clone(),
            )
            .await?
        }
        #[cfg(feature = "quote")]
        "quotePools" => {
            if !context.allowed_namespaces.contains(&RpcNamespace::Quote) {
                return Err(namespace_not_enabled("quotePools", RpcNamespace::Quote));
            }
            crate::quote::subscribe_pools(
                params.get(1).map(|v| &**v),
                context,
                out_tx.others().clone(),
            )
            .await?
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
    let namespace = public_namespace(req, &context)?;
    map_public_namespace(namespace, req, context).await
}

/// The namespace of a request to a public endpoint (HTTP, WebSocket, IPC), when that
/// endpoint serves it.
fn public_namespace(req: &RpcRequest, context: &RpcApiContext) -> Result<RpcNamespace, RpcErr> {
    let namespace = req.namespace()?;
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
    Ok(namespace)
}

/// Serves a request on a public endpoint (HTTP, WebSocket, IPC): [`map_http_requests`],
/// with the methods polled most often answered from memory and the large results
/// serialized once, straight into the response.
pub(crate) async fn dispatch_public_request(
    req: &RpcRequest,
    context: &RpcApiContext,
) -> Result<RpcOutput, RpcErr> {
    let namespace = public_namespace(req, context)?;
    // Pause speculative warm-start during state-heavy public HTTP/WS execution & state reads
    // so public traffic cannot overlap refill or contend on flat/code/trie caches.
    let _fg_guard = (context.blockchain.has_warm_start_worker()
        && (runs_evm(&req.method)
            || matches!(
                req.method.as_str(),
                "eth_getProof"
                    | "eth_getStorageAt"
                    | "eth_getStorageValues"
                    | "eth_getBalance"
                    | "eth_getCode"
                    | "eth_getTransactionCount"
                    | "debug_getRawBlock"
                    | "debug_getRawReceipts"
            )))
    .then(|| context.blockchain.enter_foreground_activity());
    match req.method.as_str() {
        "eth_chainId" => ChainId::call_direct_unboxed(req, context).await,
        "eth_blockNumber" => BlockNumberRequest::call_direct_unboxed(req, context).await,
        "eth_syncing" => Syncing::call_raw_unboxed(req, context).await,
        "eth_gasPrice" => GasPrice::call_direct(req, context).await,
        "eth_maxPriorityFeePerGas" => {
            eth::max_priority_fee::MaxPriorityFee::call_direct(req, context).await
        }
        "eth_getBalance" => GetBalanceRequest::call_direct_unboxed(req, context).await,
        "eth_getTransactionCount" => {
            GetTransactionCountRequest::call_direct_unboxed(req, context).await
        }
        "eth_call" => CallRequest::call_owned(req, context).await,
        "eth_callBundle" => CallBundleRequest::call_owned(req, context).await,
        "eth_simulateV1" => EthSimulateRequest::call_owned(req, context).await,
        "eth_getBlockByNumber" => GetBlockByNumberRequest::call_raw_unboxed(req, context).await,
        "eth_getBlockByHash" => GetBlockByHashRequest::call_raw_unboxed(req, context).await,
        "eth_getBlockReceipts" => GetBlockReceiptsRequest::call_raw_unboxed(req, context).await,
        "eth_getTransactionReceipt" => {
            GetTransactionReceiptRequest::call_raw_unboxed(req, context).await
        }
        "debug_traceBlockByNumber" => TraceBlockByNumberRequest::call_raw(req, context).await,
        "debug_traceBlockByHash" => TraceBlockByHashRequest::call_raw(req, context).await,
        "debug_traceTransaction" => TraceTransactionRequest::call_raw(req, context).await,
        "debug_traceCall" => TraceCallRequest::call_raw(req, context).await,
        "debug_executionWitness" => ExecutionWitnessRequest::call_raw_unboxed(req, context).await,
        "debug_executionWitnessByBlockHash" => {
            ExecutionWitnessByBlockHashRequest::call_raw_unboxed(req, context).await
        }
        "eth_getCode" => GetCodeRequest::call_raw_unboxed(req, context).await,
        "eth_getStorageAt" => GetStorageAtRequest::call_raw_unboxed(req, context).await,
        "eth_getStorageValues" => GetStorageValuesRequest::call_direct(req, context).await,
        "eth_getProof" => GetProofRequest::call_raw(req, context).await,
        "eth_getTransactionByHash" => {
            GetTransactionByHashRequest::call_raw_unboxed(req, context).await
        }
        "eth_getTransactionByBlockNumberAndIndex" => {
            GetTransactionByBlockNumberAndIndexRequest::call_raw_unboxed(req, context).await
        }
        "eth_getTransactionByBlockHashAndIndex" => {
            GetTransactionByBlockHashAndIndexRequest::call_raw_unboxed(req, context).await
        }
        "eth_getRawTransactionByHash" => GetRawTransaction::call_direct(req, context).await,
        "eth_getRawTransactionByBlockNumberAndIndex"
        | "eth_getRawTransactionByBlockHashAndIndex" => {
            GetRawTransactionByBlockAndIndex::call_direct(req, context).await
        }
        "eth_getHeaderByNumber" => GetHeaderByNumberRequest::call_direct(req, context).await,
        "eth_getHeaderByHash" => GetHeaderByHashRequest::call_direct(req, context).await,
        "eth_blobBaseFee" => GetBlobBaseFee::call_direct(req, context).await,
        "eth_getBlockTransactionCountByNumber" | "eth_getBlockTransactionCountByHash" => {
            GetBlockTransactionCountRequest::call_direct(req, context).await
        }
        "eth_getUncleCountByBlockNumber" | "eth_getUncleCountByBlockHash" => {
            GetUncleCountRequest::call_direct(req, context).await
        }
        "eth_estimateGas" => EstimateGasRequest::call_direct(req, context).await,
        "eth_createAccessList" => CreateAccessListRequest::call_direct(req, context).await,
        "eth_feeHistory" => FeeHistoryRequest::call_raw(req, context).await,
        "eth_getLogs" => LogsFilter::call_raw(req, context).await,
        "eth_sendRawTransaction" => SendRawTransactionRequest::call_direct(req, context).await,
        _ => map_public_namespace(namespace, req, context.clone())
            .await
            .map(RpcOutput::Value),
    }
}

async fn map_public_namespace(
    namespace: RpcNamespace,
    req: &RpcRequest,
    context: RpcApiContext,
) -> Result<Value, RpcErr> {
    match namespace {
        RpcNamespace::Eth => map_eth_requests(req, context).await,
        RpcNamespace::Admin => map_admin_requests(req, context).await,
        RpcNamespace::Debug => map_debug_requests(req, context).await,
        RpcNamespace::Web3 => map_web3_requests(req, context),
        RpcNamespace::Net => map_net_requests(req, context).await,
        RpcNamespace::Mempool => map_mempool_requests(req, context),
        RpcNamespace::Testing => map_testing_requests(req, context).await,
        #[cfg(feature = "quote")]
        RpcNamespace::Quote => map_quote_requests(req, context).await,
        // Unreachable: the guard above already returned. Kept so the match stays
        // exhaustive without a catch-all arm that would silently route a
        // namespace added later.
        RpcNamespace::Engine => Err(engine_not_on_http(&req.method)),
    }
}

/// [`map_authrpc_requests`] for the authenticated endpoint, answering the
/// `engine_forkchoiceUpdated` versions and `engine_getBlobsV4` with their results serialized
/// directly, with no JSON tree in between, byte for byte as the tree is written.
#[cfg(test)]
pub(crate) async fn dispatch_authrpc_request(
    req: &RpcRequest,
    context: RpcApiContext,
) -> Result<RpcOutput, RpcErr> {
    dispatch_authrpc_request_with_ingress(req, context, None).await
}

async fn dispatch_authrpc_request_with_ingress(
    req: &RpcRequest,
    context: RpcApiContext,
    ingress_at: Option<std::time::Instant>,
) -> Result<RpcOutput, RpcErr> {
    let _fg_guard = (context.blockchain.has_warm_start_worker()
        && (req.method.starts_with("engine_newPayload")
            || req.method.starts_with("engine_forkchoiceUpdated")))
    .then(|| context.blockchain.enter_foreground_activity());
    match req.method.as_str() {
        "engine_forkchoiceUpdatedV1" => ForkChoiceUpdatedV1::call_direct(req, &context).await,
        "engine_forkchoiceUpdatedV2" => ForkChoiceUpdatedV2::call_direct(req, &context).await,
        "engine_forkchoiceUpdatedV3" => ForkChoiceUpdatedV3::call_direct(req, &context).await,
        "engine_forkchoiceUpdatedV4" => ForkChoiceUpdatedV4::call_direct(req, &context).await,
        "engine_getBlobsV4" => BlobsV4Request::call_raw(req, &context).await,
        _ => map_authrpc_requests_with_ingress(req, context, ingress_at)
            .await
            .map(RpcOutput::Value),
    }
}

/// Handle requests from consensus client
pub async fn map_authrpc_requests(
    req: &RpcRequest,
    context: RpcApiContext,
) -> Result<Value, RpcErr> {
    map_authrpc_requests_with_ingress(req, context, None).await
}

async fn map_authrpc_requests_with_ingress(
    req: &RpcRequest,
    context: RpcApiContext,
    ingress_at: Option<std::time::Instant>,
) -> Result<Value, RpcErr> {
    match req.namespace() {
        Ok(RpcNamespace::Engine) => {
            map_engine_requests_with_ingress(req, context, ingress_at).await
        }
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
        "eth_queryBlocks" => crate::mip16::query_blocks(&req.params, context).await,
        "eth_queryTransactions" => crate::mip16::query_transactions(&req.params, context).await,
        "eth_queryLogs" => crate::mip16::query_logs(&req.params, context).await,
        "eth_queryTraces" => crate::mip16::query_traces(&req.params, context).await,
        "eth_queryTransfers" => crate::mip16::query_transfers(&req.params, context).await,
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

/// Routes `quote_*` namespace requests to their handlers.
#[cfg(feature = "quote")]
pub async fn map_quote_requests(req: &RpcRequest, context: RpcApiContext) -> Result<Value, RpcErr> {
    match req.method.as_str() {
        "quote_exactInput" => ExactInputRequest::call(req, context).await,
        "quote_route" => RouteRequest::call(req, context).await,
        "quote_swap" => SwapRequest::call(req, context).await,
        "quote_pools" => PoolsRequest::call(req, context).await,
        unknown_quote_method => Err(RpcErr::MethodNotFound(unknown_quote_method.to_owned())),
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

async fn call_handler_with_ingress<H, F, Fut>(
    req: &RpcRequest,
    context: RpcApiContext,
    ingress_at: Option<std::time::Instant>,
    run: F,
) -> Result<Value, RpcErr>
where
    H: RpcHandler,
    F: FnOnce(H, RpcApiContext, Option<std::time::Instant>) -> Fut,
    Fut: std::future::Future<Output = Result<Value, RpcErr>>,
{
    let request = H::parse(&req.params)?;
    let namespace = match req.namespace() {
        Ok(RpcNamespace::Engine) => "engine",
        _ => "rpc",
    };
    let method = req.method.as_str();
    let result = record_async_duration(
        namespace,
        method,
        Box::pin(run(request, context, ingress_at)),
    )
    .await;
    let outcome = match &result {
        Ok(_) => RpcOutcome::Success,
        Err(err) => RpcOutcome::Error(get_error_kind(err)),
    };
    record_rpc_outcome(namespace, method, outcome);
    result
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
    map_engine_requests_with_ingress(req, context, None).await
}

async fn map_engine_requests_with_ingress(
    req: &RpcRequest,
    context: RpcApiContext,
    ingress_at: Option<std::time::Instant>,
) -> Result<Value, RpcErr> {
    let _fg_guard = (req.method.starts_with("engine_newPayload")
        || req.method.starts_with("engine_forkchoiceUpdated"))
    .then(|| context.blockchain.enter_foreground_activity());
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
        //
        // The V5 requests are registered as receiving their block before they are parsed,
        // since parsing decodes the block access list.
        "engine_newPayloadWithWitnessV5" => {
            let receiving =
                crate::engine::payload::begin_receiving_claimed_block(&req.params, &context);
            Box::pin(call_handler_with_ingress(
                req,
                context,
                ingress_at,
                move |r: NewPayloadWithWitnessV5Request, ctx, ing| async move {
                    r.handle_with_ingress(ctx, ing, receiving).await
                },
            ))
            .await
        }
        "engine_newPayloadWithWitnessV4" => {
            Box::pin(call_handler_with_ingress(
                req,
                context,
                ingress_at,
                |r: NewPayloadWithWitnessV4Request, ctx, ing| async move {
                    r.handle_with_ingress(ctx, ing).await
                },
            ))
            .await
        }
        "engine_newPayloadV5" => {
            let receiving =
                crate::engine::payload::begin_receiving_claimed_block(&req.params, &context);
            Box::pin(call_handler_with_ingress(
                req,
                context,
                ingress_at,
                move |r: NewPayloadV5Request, ctx, ing| async move {
                    r.handle_with_ingress(ctx, ing, receiving).await
                },
            ))
            .await
        }
        "engine_newPayloadV4" => Box::pin(call_handler_with_ingress(
            req,
            context,
            ingress_at,
            |r: NewPayloadV4Request, ctx, ing| async move { r.handle_with_ingress(ctx, ing).await },
        ))
        .await,
        "engine_newPayloadV3" => Box::pin(call_handler_with_ingress(
            req,
            context,
            ingress_at,
            |r: NewPayloadV3Request, ctx, ing| async move { r.handle_with_ingress(ctx, ing).await },
        ))
        .await,
        "engine_newPayloadV2" => call_handler_with_ingress(
            req,
            context,
            ingress_at,
            |r: NewPayloadV2Request, ctx, ing| async move { r.handle_with_ingress(ctx, ing).await },
        )
        .await,
        "engine_newPayloadV1" => call_handler_with_ingress(
            req,
            context,
            ingress_at,
            |r: NewPayloadV1Request, ctx, ing| async move { r.handle_with_ingress(ctx, ing).await },
        )
        .await,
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
    use ethrex_common::types::Block;
    use ethrex_common::{
        H160, H256, U256,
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
        let response = crate::test_utils::call_http(&context, body).await;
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
        let response = crate::test_utils::call_http(&context, body).await;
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
                max_priority_fee_per_gas: U256::from(1u64),
                max_fee_per_gas: U256::from(2u64),
                gas_limit: 21_000,
                value: U256::from(3),
                ..Default::default()
            })),
            sign(Transaction::EIP4844Transaction(EIP4844Transaction {
                chain_id: 1,
                nonce: 1,
                max_priority_fee_per_gas: U256::from(1u64),
                max_fee_per_gas: U256::from(2u64),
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

        // Logs are served by a task of their own, which queues every subscriber's entry
        // for a head in one go: wait for this subscriber's, then take the rest.
        let id_text = id.as_str().unwrap().to_string();
        let mut entries = Vec::new();
        loop {
            let entry = tokio::time::timeout(Duration::from_secs(10), out_rx.recv())
                .await
                .expect("timed out waiting for the logs notification")
                .unwrap();
            let has_id = entry.contains(&id_text);
            entries.push(entry);
            if has_id {
                break;
            }
        }
        while let Ok(entry) = out_rx.try_recv() {
            entries.push(entry);
        }
        let mut matched = Vec::new();
        for entry in entries {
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
            let local = context.node_data.shared_local_node.load();
            (local.node.clone(), local.record.enr_url().unwrap())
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
            terminal_total_difficulty: Some(U256::zero()),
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
        let mainnet_ttd = U256::from(58_750_000_000_000_000_000_000u128);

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

    mod eth_config_tests {
        use super::*;
        use ethrex_blockchain::{BlockchainOptions, BlockchainType, L2Config};
        use ethrex_common::types::{Block, BlockBody, ForkBlobSchedule, ForkId};

        async fn eth_config(storage: Store) -> Value {
            let context = default_context_with_storage(storage).await;
            eth_config_on(context.clone()).await
        }

        async fn eth_config_on(context: RpcApiContext) -> Value {
            let request: RpcRequest = serde_json::from_str(
                r#"{"jsonrpc":"2.0","method":"eth_config","params":[],"id":1}"#,
            )
            .unwrap();
            map_http_requests(&request, context).await.unwrap()
        }

        fn l1_genesis() -> Genesis {
            serde_json::from_str(include_str!("../../../fixtures/genesis/l1.json")).unwrap()
        }

        /// `l1.json`'s chain (every block-number fork at genesis) with no timestamp fork
        /// scheduled; each test schedules its own.
        fn merged_chain_config() -> ChainConfig {
            ChainConfig {
                shanghai_time: None,
                cancun_time: None,
                prague_time: None,
                osaka_time: None,
                ..l1_genesis().config
            }
        }

        /// A store on `config` with its genesis at `genesis_timestamp` and, when
        /// `head_timestamp` is set, one canonical block on top at that time.
        async fn store_with(
            config: ChainConfig,
            genesis_timestamp: u64,
            head_timestamp: Option<u64>,
        ) -> Store {
            let genesis = Genesis {
                config,
                timestamp: genesis_timestamp,
                ..l1_genesis()
            };
            let mut storage = Store::new("eth-config-test", EngineType::InMemory).unwrap();
            storage.add_initial_state(genesis).await.unwrap();
            if let Some(timestamp) = head_timestamp {
                set_head(&storage, 1, timestamp).await;
            }
            storage
        }

        /// Makes canonical a block `number` at `timestamp`, on the state of the head it
        /// replaces.
        async fn set_head(storage: &Store, number: u64, timestamp: u64) {
            let parent = storage.get_latest_block_header();
            let header = BlockHeader {
                number,
                parent_hash: parent.hash(),
                state_root: parent.state_root,
                timestamp,
                ..Default::default()
            };
            let block = Block::new(header, BlockBody::default());
            let hash = block.hash();
            storage.add_block(block).await.unwrap();
            storage
                .forkchoice_update(vec![(number, hash)], number, hash, None, None)
                .await
                .unwrap();
        }

        fn has_key(object: &Value, key: &str) -> bool {
            object.as_object().unwrap().contains_key(key)
        }

        /// At Sepolia's genesis block the head is on Paris, behind the block-number
        /// merge netsplit fork: `forkId` still folds that fork in, no configuration
        /// before Cancun has a `systemContracts` member, and the deposit contract is
        /// Sepolia's own.
        #[tokio::test]
        async fn sepolia_at_genesis() {
            let storage = Store::new_from_genesis(
                Path::new("temp.db"),
                EngineType::InMemory,
                "../../../cmd/ethrex/networks/sepolia/genesis.json",
            )
            .await
            .unwrap();
            let config = eth_config(storage).await;

            let current = &config["current"];
            assert_eq!(current["activationTime"], 0);
            assert_eq!(current["forkId"], "0xb96cbd13");
            assert!(!has_key(current, "systemContracts"), "{current}");

            let next = &config["next"];
            assert_eq!(next["activationTime"], 1677557088);
            assert_eq!(next["forkId"], "0xf7f9bc08");
            assert!(!has_key(next, "systemContracts"), "{next}");

            let last = &config["last"];
            assert_eq!(last["activationTime"], 1791294816);
            assert_eq!(
                last["systemContracts"]["DEPOSIT_CONTRACT_ADDRESS"],
                "0x7f02c3e3c98b133055b8b348b2ac625669ed295d"
            );
            assert_eq!(
                last["systemContracts"]["BEACON_ROOTS_ADDRESS"],
                "0x000f3df6d732807ef1319fb7b8bb8522d0beac02"
            );
        }

        /// `forkId` is the fork hash of the configuration in force, not of the head: at both
        /// sides of Sepolia's merge netsplit block, its last fork by block number, it folds
        /// that fork in. A head behind the block announces a fork id without it to its peers,
        /// and from the block on the two agree.
        #[tokio::test]
        async fn sepolia_fork_id_at_the_merge_netsplit_block() {
            let netsplit = 1_735_371;
            let before_shanghai = 1_661_130_096;
            for (head, announced) in [(netsplit - 1, "0xfe3366e7"), (netsplit, "0xb96cbd13")] {
                let storage = Store::new_from_genesis(
                    Path::new("temp.db"),
                    EngineType::InMemory,
                    "../../../cmd/ethrex/networks/sepolia/genesis.json",
                )
                .await
                .unwrap();
                set_head(&storage, head, before_shanghai).await;
                let genesis = storage.get_block_header(0).unwrap().unwrap();
                let status =
                    ForkId::new(storage.get_chain_config(), genesis, before_shanghai, head);
                assert_eq!(serde_json::to_value(status.fork_hash).unwrap(), announced);

                let current = &eth_config(storage).await["current"];
                assert_eq!(current["activationTime"], 0, "at block {head}");
                assert_eq!(current["forkId"], "0xb96cbd13", "at block {head}");
            }
        }

        /// `systemContracts` appears with Cancun, holding only the beacon roots contract, and is
        /// absent, neither `null` nor empty, on Paris and Shanghai.
        #[tokio::test]
        async fn system_contracts_are_omitted_before_cancun() {
            let config = ChainConfig {
                shanghai_time: Some(1000),
                cancun_time: Some(2000),
                ..merged_chain_config()
            };
            let on_paris = eth_config(store_with(config, 0, None).await).await;
            let on_shanghai = eth_config(store_with(config, 0, Some(1500)).await).await;
            let on_cancun = eth_config(store_with(config, 0, Some(2000)).await).await;
            for before_cancun in [
                &on_paris["current"],
                &on_paris["next"],
                &on_shanghai["current"],
            ] {
                assert!(
                    !has_key(before_cancun, "systemContracts"),
                    "{before_cancun}"
                );
            }
            for cancun in [
                &on_paris["last"],
                &on_shanghai["next"],
                &on_cancun["current"],
            ] {
                assert_eq!(cancun["activationTime"], 2000);
                assert_eq!(
                    cancun["systemContracts"],
                    serde_json::json!({
                        "BEACON_ROOTS_ADDRESS": "0x000f3df6d732807ef1319fb7b8bb8522d0beac02"
                    })
                );
            }
        }

        /// A fork activated before the genesis timestamp reports activation time 0, and a
        /// block-number fork the head has not reached yet is still in `forkId`.
        #[tokio::test]
        async fn genesis_activated_fork_reports_time_zero() {
            let config = ChainConfig {
                london_block: Some(5),
                shanghai_time: Some(500),
                cancun_time: Some(800),
                prague_time: Some(2000),
                deposit_contract_address: H160::repeat_byte(0x42),
                ..merged_chain_config()
            };
            let storage = store_with(config, 1000, None).await;
            let genesis = storage.get_block_header(0).unwrap().unwrap();
            let result = eth_config(storage).await;

            let current = &result["current"];
            assert_eq!(current["activationTime"], 0);
            let past_london = ForkId::new(config, genesis.clone(), 1000, 5).fork_hash;
            let before_london = ForkId::new(config, genesis, 1000, 0).fork_hash;
            assert_ne!(past_london, before_london);
            assert_eq!(
                current["forkId"],
                serde_json::to_value(past_london).unwrap()
            );
            assert!(has_key(&current["systemContracts"], "BEACON_ROOTS_ADDRESS"));
            assert!(!has_key(
                &current["systemContracts"],
                "DEPOSIT_CONTRACT_ADDRESS"
            ));

            let next = &result["next"];
            assert_eq!(next["activationTime"], 2000);
            assert_eq!(
                next["systemContracts"]["DEPOSIT_CONTRACT_ADDRESS"],
                "0x4242424242424242424242424242424242424242"
            );
        }

        /// Forks scheduled at the same timestamp activate together: the configuration
        /// from then on is the later fork's.
        #[tokio::test]
        async fn forks_at_the_same_timestamp_report_the_later_one() {
            let config = ChainConfig {
                shanghai_time: Some(0),
                cancun_time: Some(0),
                prague_time: Some(2000),
                osaka_time: Some(2000),
                ..merged_chain_config()
            };
            let osaka_blob_schedule = config.blob_schedule.osaka;
            let result = eth_config(store_with(config, 1000, None).await).await;

            let next = &result["next"];
            assert_eq!(next["activationTime"], 2000);
            assert!(has_key(&next["precompiles"], "P256VERIFY"));
            assert_eq!(
                next["blobSchedule"],
                serde_json::to_value(osaka_blob_schedule).unwrap()
            );
            assert_eq!(result["last"], *next);
        }

        /// BPO3 scheduled after Amsterdam changes only the blob parameters: it keeps
        /// Amsterdam's precompiles and system contracts, is `next` and `last` while
        /// pending, and is `current`, with nothing after it, once active.
        #[tokio::test]
        async fn bpo_fork_after_amsterdam_keeps_amsterdam_contracts() {
            let bpo3_blob_schedule = ForkBlobSchedule {
                target: 20,
                max: 30,
                base_fee_update_fraction: 12_345_678,
            };
            let mut config = ChainConfig {
                shanghai_time: Some(0),
                cancun_time: Some(0),
                prague_time: Some(0),
                osaka_time: Some(0),
                amsterdam_time: Some(1000),
                bpo3_time: Some(2000),
                ..merged_chain_config()
            };
            config.blob_schedule.bpo3 = Some(bpo3_blob_schedule);
            let bpo3_blob_schedule = serde_json::to_value(bpo3_blob_schedule).unwrap();

            let result = eth_config(store_with(config, 100, Some(1500)).await).await;
            let current = &result["current"];
            assert_eq!(current["activationTime"], 1000);
            assert!(has_key(
                &current["systemContracts"],
                "BUILDER_DEPOSIT_CONTRACT_ADDRESS"
            ));
            let next = &result["next"];
            assert_eq!(next["activationTime"], 2000);
            assert_eq!(next["blobSchedule"], bpo3_blob_schedule);
            assert_eq!(next["precompiles"], current["precompiles"]);
            assert_eq!(next["systemContracts"], current["systemContracts"]);
            assert_eq!(result["last"], *next);

            let result = eth_config(store_with(config, 100, Some(2500)).await).await;
            let current = &result["current"];
            assert_eq!(current["activationTime"], 2000);
            assert_eq!(current["blobSchedule"], bpo3_blob_schedule);
            assert!(has_key(
                &current["systemContracts"],
                "BUILDER_DEPOSIT_CONTRACT_ADDRESS"
            ));
            assert_eq!(result["next"], Value::Null);
            assert_eq!(result["last"], Value::Null);
        }

        /// Whether a call runs P256VERIFY at the head of `storage`: with a valid signature the
        /// precompile returns 1, and an account without code returns nothing.
        async fn runs_p256verify(storage: Store) -> bool {
            let request: RpcRequest = serde_json::from_value(serde_json::json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "eth_call",
                "params": [{
                    "to": "0x0000000000000000000000000000000000000100",
                    "gas": "0xf4240",
                    "input": concat!(
                        "0x4cee90eb86eaa050036147a12d49004b6b9c72bd725d39d4785011fe190f0b4d",
                        "a73bd4903f0ce3b639bbbf6e8e80d16931ff4bcf5993d58468e8fb19086e8cac",
                        "36dbcd03009df8c59286b162af3bd7fcc0450c9aa81be5d10d312af6c66b1d60",
                        "4aebd3099c618202fcfe16ae7770b0c49ab5eadf74b754204a3bb6060e44eff3",
                        "7618b065f9832de4ca6ca971a7a1adc826d0f7c00181a5fb2ddf79ae00b4e10e",
                    ),
                }, "latest"],
            }))
            .unwrap();
            let context = default_context_with_storage(storage).await;
            let output = map_http_requests(&request, context.clone()).await.unwrap();
            match output.as_str().unwrap() {
                "0x" => false,
                "0x0000000000000000000000000000000000000000000000000000000000000001" => true,
                other => panic!("unexpected output {other}"),
            }
        }

        /// BPO3 on a chain that never schedules Osaka changes only the blob parameters:
        /// pending or active, `eth_config` does not list Osaka's P256VERIFY, and a call to
        /// its address at that head runs no precompile. With Osaka, both have it.
        #[tokio::test]
        async fn bpo_fork_without_osaka_keeps_the_precompiles_before_it() {
            let bpo3_blob_schedule = ForkBlobSchedule {
                target: 20,
                max: 30,
                base_fee_update_fraction: 12_345_678,
            };
            let mut config = ChainConfig {
                shanghai_time: Some(0),
                cancun_time: Some(0),
                prague_time: Some(0),
                bpo3_time: Some(2000),
                ..merged_chain_config()
            };
            config.blob_schedule.bpo3 = Some(bpo3_blob_schedule);
            let bpo3_blob_schedule = serde_json::to_value(bpo3_blob_schedule).unwrap();

            let result = eth_config(store_with(config, 100, None).await).await;
            let next = &result["next"];
            assert_eq!(next["activationTime"], 2000);
            assert_eq!(next["blobSchedule"], bpo3_blob_schedule);
            assert!(!has_key(&next["precompiles"], "P256VERIFY"));
            assert_eq!(next["precompiles"], result["current"]["precompiles"]);
            assert_eq!(
                next["systemContracts"],
                result["current"]["systemContracts"]
            );

            for osaka_time in [None, Some(0)] {
                let config = ChainConfig {
                    osaka_time,
                    ..config
                };
                let storage = store_with(config, 100, Some(2500)).await;
                let result = eth_config(storage.clone()).await;
                let current = &result["current"];
                assert_eq!(current["activationTime"], 2000);
                assert_eq!(current["blobSchedule"], bpo3_blob_schedule);
                let listed = has_key(&current["precompiles"], "P256VERIFY");
                assert_eq!(listed, osaka_time.is_some());
                assert_eq!(runs_p256verify(storage).await, listed);
            }
        }

        /// `verkleTime` changes no rule here, but peers fold it into the fork id, so
        /// `eth_config` reports it too: a configuration of its own from that time on, with the
        /// fork id the node announces and everything else as before it.
        #[tokio::test]
        async fn verkle_time_is_reported_as_the_fork_id_has_it() {
            let config = ChainConfig {
                shanghai_time: Some(0),
                cancun_time: Some(0),
                prague_time: Some(0),
                osaka_time: Some(0),
                verkle_time: Some(1000),
                ..merged_chain_config()
            };
            let without_fork = |configuration: &Value| {
                let mut configuration = configuration.clone();
                let object = configuration.as_object_mut().unwrap();
                object.remove("activationTime").unwrap();
                object.remove("forkId").unwrap();
                configuration
            };
            let storage = store_with(config, 100, None).await;
            let genesis = storage.get_block_header(0).unwrap().unwrap();
            let announced = |time| {
                let fork_id = ForkId::new(config, genesis.clone(), time, 1);
                serde_json::to_value(fork_id.fork_hash).unwrap()
            };
            assert_ne!(announced(999), announced(1000));

            let result = eth_config(storage).await;
            let (current, next) = (&result["current"], &result["next"]);
            assert_eq!(current["activationTime"], 0);
            assert_eq!(current["forkId"], announced(999));
            assert_eq!(next["activationTime"], 1000);
            assert_eq!(next["forkId"], announced(1000));
            assert_eq!(without_fork(next), without_fork(current));
            assert_eq!(result["last"], *next);

            let result = eth_config(store_with(config, 100, Some(1500)).await).await;
            assert_eq!(result["current"], *next);
            assert_eq!(result["next"], Value::Null);
            assert_eq!(result["last"], Value::Null);
        }

        /// `eth_config` takes no parameters (EIP-7910): `[]` and no `params` at all are the
        /// same call, and any parameter is an error rather than ignored.
        #[tokio::test]
        async fn parameters_are_rejected() {
            let context =
                default_context_with_storage(store_with(merged_chain_config(), 0, None).await)
                    .await;
            let call = async |params: &str| {
                let request: RpcRequest = serde_json::from_str(&format!(
                    r#"{{"jsonrpc":"2.0","method":"eth_config"{params},"id":1}}"#
                ))
                .unwrap();
                map_http_requests(&request, context.clone()).await
            };
            for params in ["", r#","params":[]"#] {
                assert!(call(params).await.is_ok(), "{params}");
            }
            for params in [
                r#","params":["latest"]"#,
                r#","params":[null]"#,
                r#","params":[{},1]"#,
            ] {
                let result = call(params).await;
                assert!(
                    matches!(result, Err(RpcErr::BadParams(_))),
                    "{params}: {result:?}"
                );
            }
        }

        /// LStar scheduled after an Amsterdam genesis is a fork of its own in the fork
        /// hash. The expected values are CRC32 (IEEE) checksums computed outside ethrex:
        /// of the genesis hash, then of the genesis hash followed by LStar's timestamp as
        /// 8 big-endian bytes.
        #[tokio::test]
        async fn lstar_after_amsterdam_changes_the_fork_id() {
            let config = ChainConfig {
                amsterdam_time: Some(0),
                lstar_time: Some(1000),
                ..l1_genesis().config
            };
            let storage = store_with(config, 100, None).await;
            let genesis_hash = storage.get_block_header(0).unwrap().unwrap().hash();
            assert_eq!(
                genesis_hash,
                H256::from_str(
                    "0x35fab63d191641d805fb0c586214153693d466a6435f47deb12122d380c4eff6"
                )
                .unwrap()
            );
            let result = eth_config(storage).await;
            assert_eq!(result["current"]["forkId"], "0xcf7dd8e9");
            let next = &result["next"];
            assert_eq!(next["activationTime"], 1000);
            assert_eq!(next["forkId"], "0x3894f49d");
        }

        /// Precompiles are listed as the VM dispatches them on the chain served: on L1,
        /// P256VERIFY from Osaka and EXECUTE from LStar; on an L2, P256VERIFY from genesis
        /// and never EXECUTE.
        #[tokio::test]
        async fn precompiles_follow_the_chain_type() {
            let config = ChainConfig {
                shanghai_time: Some(0),
                cancun_time: Some(0),
                prague_time: Some(0),
                lstar_time: Some(1000),
                ..merged_chain_config()
            };
            let execute = "0x0000000000000000000000000000000000000101";
            let p256verify = "0x0000000000000000000000000000000000000100";

            let storage = store_with(config, 100, None).await;
            let result = eth_config(storage.clone()).await;
            let (current, next) = (&result["current"], &result["next"]);
            assert!(!has_key(&current["precompiles"], "P256VERIFY"));
            assert!(!has_key(&current["precompiles"], "EXECUTE"));
            assert_eq!(next["precompiles"]["P256VERIFY"], p256verify);
            assert_eq!(next["precompiles"]["EXECUTE"], execute);

            let mut context = default_context_with_storage(storage.clone()).await;
            context.blockchain = Arc::new(Blockchain::new(
                storage,
                BlockchainOptions {
                    r#type: BlockchainType::L2(L2Config::default()),
                    ..Default::default()
                },
            ));
            let result = eth_config_on(context.clone()).await;
            let (current, next) = (&result["current"], &result["next"]);
            assert_eq!(current["precompiles"]["P256VERIFY"], p256verify);
            assert_eq!(next["precompiles"]["P256VERIFY"], p256verify);
            assert!(!has_key(&next["precompiles"], "EXECUTE"));
        }

        /// Only headers are read: a store holding the genesis header without its body
        /// still answers.
        #[tokio::test]
        async fn genesis_without_its_body_still_answers() {
            let config = ChainConfig {
                shanghai_time: Some(0),
                cancun_time: Some(0),
                prague_time: Some(2000),
                ..merged_chain_config()
            };
            let genesis = store_with(config, 1000, None)
                .await
                .get_block_header(0)
                .unwrap()
                .unwrap();
            let genesis_hash = genesis.hash();
            let mut storage = Store::new("eth-config-header-only", EngineType::InMemory).unwrap();
            storage.set_chain_config(&config).await.unwrap();
            storage.add_block_headers(vec![genesis]).await.unwrap();
            storage
                .forkchoice_update(vec![], 0, genesis_hash, None, None)
                .await
                .unwrap();
            assert!(storage.get_block_body(0).await.unwrap().is_none());

            let result = eth_config(storage).await;
            assert_eq!(result["current"]["activationTime"], 0);
            assert_eq!(result["next"]["activationTime"], 2000);
        }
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

    fn request(method: &str, params: &str, id: u64) -> RpcRequest {
        serde_json::from_str(&format!(
            r#"{{"jsonrpc":"2.0","id":{id},"method":"{method}","params":{params}}}"#
        ))
        .unwrap()
    }

    /// Every method answered with a serialized result gives the same JSON as the `Value`
    /// path, errors included, and does take the direct path.
    #[tokio::test]
    async fn direct_results_match_value_results() {
        use ethrex_common::types::{Log, Receipt, TxType};
        let storage = crate::test_utils::setup_store().await;
        crate::test_utils::add_legacy_tx_blocks(&storage, 3, 2).await;
        let head = storage.get_latest_block_header();
        let body = storage
            .get_block_body_by_hash(head.hash())
            .await
            .unwrap()
            .unwrap();
        // The fixture repeats the same transactions in every block, so each gets receipts.
        for number in 1..=head.number {
            let header = storage.get_block_header(number).unwrap().unwrap();
            let receipts = body
                .transactions
                .iter()
                .enumerate()
                .map(|(index, _)| {
                    let log = Log {
                        address: H160::from_low_u64_be(index as u64 + 1),
                        topics: vec![H256::from_low_u64_be(7)],
                        data: vec![1, 2, 3].into(),
                    };
                    Receipt::new(TxType::Legacy, true, 21_000 * (index as u64 + 1), vec![log])
                })
                .collect();
            storage.add_receipts(header.hash(), receipts).await.unwrap();
        }
        let tx_hash = body.transactions[0].hash(&ethrex_crypto::NativeCrypto);
        let context = default_context_with_storage(storage).await;
        let account = "0x0000000000000000000000000000000000000001";
        let block_hash = format!("{:#x}", head.hash());
        let requests = [
            ("eth_chainId", "[]".to_string()),
            ("eth_blockNumber", "[]".to_string()),
            ("eth_syncing", "[]".to_string()),
            ("eth_gasPrice", "[]".to_string()),
            ("eth_maxPriorityFeePerGas", "[]".to_string()),
            ("eth_getBalance", format!(r#"["{account}","latest"]"#)),
            ("eth_getBalance", format!(r#"["{account}"]"#)),
            (
                "eth_getTransactionCount",
                format!(r#"["{account}","latest"]"#),
            ),
            (
                "eth_getTransactionCount",
                format!(r#"["{account}","0x99"]"#),
            ),
            ("eth_getBlockByNumber", r#"["latest",false]"#.to_string()),
            ("eth_getBlockByNumber", r#"["latest",true]"#.to_string()),
            ("eth_getBlockByNumber", r#"["0x99",true]"#.to_string()),
            ("eth_getBlockByHash", format!(r#"["{block_hash}",false]"#)),
            ("eth_getBlockByHash", format!(r#"["{block_hash}",true]"#)),
            ("eth_getBlockReceipts", r#"["latest"]"#.to_string()),
            ("eth_getBlockReceipts", r#"["0x99"]"#.to_string()),
            ("eth_getTransactionReceipt", format!(r#"["{tx_hash:#x}"]"#)),
            ("eth_getBlockByNumber", r#"["latest"]"#.to_string()),
        ];
        for (method, params) in requests {
            let request = request(method, &params, 1);
            let direct = dispatch_public_request(&request, &context).await;
            let value = map_http_requests(&request, context.clone()).await;
            match (direct, value) {
                (Ok(RpcOutput::Raw(raw)), Ok(value)) => assert_eq!(
                    serde_json::from_slice::<Value>(&raw).unwrap(),
                    value,
                    "{method} {params}"
                ),
                (Ok(RpcOutput::Value(_)), _) => {
                    panic!("{method} must be answered with a serialized result")
                }
                (Err(direct), Err(value)) => {
                    assert_eq!(format!("{direct:?}"), format!("{value:?}"), "{method}")
                }
                (direct, value) => panic!("{method} {params}: {direct:?} vs {value:?}"),
            }
        }
        // The hydrated block and the receipts were really served, not both errors.
        for (method, params) in [
            ("eth_getBlockByNumber", r#"["latest",true]"#.to_string()),
            ("eth_getBlockReceipts", r#"["latest"]"#.to_string()),
            ("eth_getTransactionReceipt", format!(r#"["{tx_hash:#x}"]"#)),
        ] {
            let value = map_http_requests(&request(method, &params, 1), context.clone())
                .await
                .unwrap();
            assert!(!value.is_null(), "{method}");
        }
    }

    /// Every read, simulation, submission and trace answered with a serialized result
    /// SHALL give the same JSON as its `Value` path, errors and `null`s included, and SHALL
    /// take the direct path.
    #[tokio::test]
    async fn routed_reads_and_simulations_match_value_results() {
        use ethrex_common::U256;
        use ethrex_common::types::{LegacyTransaction, Log, Receipt, Transaction, TxType};
        let storage = crate::test_utils::setup_store().await;
        crate::test_utils::add_legacy_tx_blocks(&storage, 3, 2).await;
        let head = storage.get_latest_block_header();
        let body = storage
            .get_block_body_by_hash(head.hash())
            .await
            .unwrap()
            .unwrap();
        for number in 1..=head.number {
            let header = storage.get_block_header(number).unwrap().unwrap();
            let receipts = body
                .transactions
                .iter()
                .enumerate()
                .map(|(index, _)| {
                    let log = Log {
                        address: H160::from_low_u64_be(index as u64 + 1),
                        topics: vec![H256::from_low_u64_be(7)],
                        data: vec![1, 2, 3].into(),
                    };
                    Receipt::new(TxType::Legacy, true, 21_000 * (index as u64 + 1), vec![log])
                })
                .collect();
            storage.add_receipts(header.hash(), receipts).await.unwrap();
        }
        let tx_hash = format!(
            "{:#x}",
            body.transactions[1].hash(&ethrex_crypto::NativeCrypto)
        );
        // Signed by no one who can pay for it: the pool rejects it, every time alike.
        let unpayable = Transaction::LegacyTransaction(LegacyTransaction {
            nonce: 3,
            gas: 21_000,
            to: ethrex_common::types::TxKind::Call(H160::repeat_byte(5)),
            v: U256::from(27),
            r: U256::from(1),
            s: U256::from(1),
            ..Default::default()
        });
        let unpayable = format!("0x{}", hex::encode(unpayable.encode_canonical_to_vec()));
        let context = default_context_with_storage(storage).await;
        let account = "0x0000000000000000000000000000000000000001";
        let other = "0x0000000000000000000000000000000000000002";
        let block_hash = format!("{:#x}", head.hash());
        let unknown = format!("{:#x}", H256::repeat_byte(0x42));
        // Funded in the genesis state.
        let funded = "0x3f1eae7d46d88f08fc2f8ed27fcb2ab183eb2d0e";
        let call = format!(r#"{{"from":"{funded}","to":"{other}","value":"0x1"}}"#);
        let requests = [
            ("eth_getCode", format!(r#"["{account}","0x0"]"#)),
            ("eth_getCode", format!(r#"["{account}","latest"]"#)),
            ("eth_getStorageAt", format!(r#"["{account}","0x0","0x0"]"#)),
            ("eth_getStorageAt", format!(r#"["{account}","0x1","0x99"]"#)),
            (
                "eth_getStorageValues",
                format!(r#"[{{"{account}":["0x0","0x1"],"{other}":["0x2"]}},"0x0"]"#),
            ),
            (
                "eth_getProof",
                format!(r#"["{account}",["0x0","0x01"],"0x0"]"#),
            ),
            ("eth_getProof", format!(r#"["{other}",[],"0x0"]"#)),
            ("eth_getProof", format!(r#"["{account}",[],"0x99"]"#)),
            ("eth_getTransactionByHash", format!(r#"["{tx_hash}"]"#)),
            ("eth_getTransactionByHash", format!(r#"["{unknown}"]"#)),
            (
                "eth_getTransactionByBlockNumberAndIndex",
                r#"["latest","0x0"]"#.to_string(),
            ),
            (
                "eth_getTransactionByBlockNumberAndIndex",
                r#"["0x2","0x1"]"#.to_string(),
            ),
            (
                "eth_getTransactionByBlockNumberAndIndex",
                r#"["latest","0x2"]"#.to_string(),
            ),
            (
                "eth_getTransactionByBlockNumberAndIndex",
                r#"["0x99","0x0"]"#.to_string(),
            ),
            (
                "eth_getTransactionByBlockHashAndIndex",
                format!(r#"["{block_hash}","0x1"]"#),
            ),
            (
                "eth_getTransactionByBlockHashAndIndex",
                format!(r#"["{block_hash}","0x9"]"#),
            ),
            (
                "eth_getTransactionByBlockHashAndIndex",
                format!(r#"["{unknown}","0x0"]"#),
            ),
            ("eth_getRawTransactionByHash", format!(r#"["{tx_hash}"]"#)),
            ("eth_getRawTransactionByHash", format!(r#"["{unknown}"]"#)),
            (
                "eth_getRawTransactionByBlockNumberAndIndex",
                r#"["latest","0x1"]"#.to_string(),
            ),
            (
                "eth_getRawTransactionByBlockNumberAndIndex",
                r#"["latest","0x5"]"#.to_string(),
            ),
            (
                "eth_getRawTransactionByBlockHashAndIndex",
                format!(r#"["{block_hash}","0x0"]"#),
            ),
            ("eth_getHeaderByNumber", r#"["latest"]"#.to_string()),
            ("eth_getHeaderByNumber", r#"["pending"]"#.to_string()),
            ("eth_getHeaderByNumber", r#"["0x0"]"#.to_string()),
            ("eth_getHeaderByNumber", r#"["0x99"]"#.to_string()),
            ("eth_getHeaderByHash", format!(r#"["{block_hash}"]"#)),
            ("eth_getHeaderByHash", format!(r#"["{unknown}"]"#)),
            ("eth_blobBaseFee", "[]".to_string()),
            (
                "eth_getBlockTransactionCountByNumber",
                r#"["latest"]"#.to_string(),
            ),
            (
                "eth_getBlockTransactionCountByNumber",
                r#"["0x99"]"#.to_string(),
            ),
            (
                "eth_getBlockTransactionCountByHash",
                format!(r#"["{block_hash}"]"#),
            ),
            (
                "eth_getBlockTransactionCountByHash",
                format!(r#"["{unknown}"]"#),
            ),
            (
                "eth_getUncleCountByBlockNumber",
                r#"["latest"]"#.to_string(),
            ),
            (
                "eth_getUncleCountByBlockHash",
                format!(r#"["{block_hash}"]"#),
            ),
            ("eth_getUncleCountByBlockHash", format!(r#"["{unknown}"]"#)),
            ("eth_estimateGas", format!(r#"[{call},"0x0"]"#)),
            (
                "eth_estimateGas",
                format!(r#"[{call},"0x0",{{"{other}":{{"balance":"0x5"}}}}]"#),
            ),
            ("eth_createAccessList", format!(r#"[{call},"0x0"]"#)),
            (
                "eth_createAccessList",
                format!(r#"[{call},"0x0",{{"{other}":{{"code":"0x6001600055"}}}}]"#),
            ),
            ("eth_feeHistory", r#"["0x0","latest",[]]"#.to_string()),
            ("eth_feeHistory", r#"["0x1","0x2",[]]"#.to_string()),
            ("eth_feeHistory", r#"["0x3","latest",[]]"#.to_string()),
            (
                "eth_feeHistory",
                r#"["0x400","latest",[25.0,50.0,75.0]]"#.to_string(),
            ),
            (
                "eth_getLogs",
                r#"[{"fromBlock":"0x1","toBlock":"latest"}]"#.to_string(),
            ),
            (
                "eth_getLogs",
                format!(r#"[{{"blockHash":"{block_hash}","address":"{other}"}}]"#),
            ),
            (
                "eth_getLogs",
                r#"[{"fromBlock":"0x2","toBlock":"0x1"}]"#.to_string(),
            ),
            ("eth_sendRawTransaction", format!(r#"["{unpayable}"]"#)),
            ("debug_traceTransaction", format!(r#"["{tx_hash}"]"#)),
            ("debug_traceCall", format!(r#"[{call},"0x0"]"#)),
            (
                "debug_traceCall",
                format!(r#"[{call},"0x0",{{"tracer":"prestateTracer"}}]"#),
            ),
        ];
        let mut answered = 0;
        for (method, params) in requests {
            let request = request(method, &params, 1);
            let direct = dispatch_public_request(&request, &context).await;
            let value = map_http_requests(&request, context.clone()).await;
            match (direct, value) {
                (Ok(RpcOutput::Raw(raw)), Ok(value)) => {
                    assert_eq!(
                        serde_json::from_slice::<Value>(&raw).unwrap(),
                        value,
                        "{method} {params}"
                    );
                    answered += usize::from(!value.is_null());
                }
                (Ok(RpcOutput::Value(_)), _) => {
                    panic!("{method} must be answered with a serialized result")
                }
                (Err(direct), Err(value)) => {
                    assert_eq!(format!("{direct:?}"), format!("{value:?}"), "{method}")
                }
                (direct, value) => panic!("{method} {params}: {direct:?} vs {value:?}"),
            }
        }
        // Every request but the errors and `null`s they are there for is answered with a
        // real result.
        assert_eq!(answered, 32);
    }

    /// A large result SHALL reach HTTP/1.1 and cleartext HTTP/2 clients of the public
    /// endpoint as the single-buffer writer writes it, with its exact length declared and
    /// never chunked.
    #[tokio::test]
    async fn large_results_reach_http_clients_whole() {
        let storage = crate::test_utils::setup_store().await;
        crate::test_utils::add_legacy_tx_blocks(&storage, 1, 60).await;
        let context = default_context_with_storage(storage).await.into_detached();
        let body =
            r#"{"jsonrpc":"2.0","id":3,"method":"eth_getBlockByNumber","params":["latest",true]}"#;
        let expected = serve_public_request(&serde_json::from_str(body).unwrap(), &context).await;
        assert!(matches!(expected, ResponseBytes::Spliced { .. }));
        let expected = expected.into_vec();
        let router = Router::new()
            .route("/", post(handle_http_request))
            .layer(CorsLayer::permissive())
            .with_state(Arc::new(context));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let stop = CancellationToken::new();
        let server = tokio::spawn(server::serve(
            listener,
            router,
            HttpServerConfig::default(),
            stop.clone().cancelled_owned(),
        ));
        for client in [
            reqwest::Client::new(),
            reqwest::Client::builder()
                .http2_prior_knowledge()
                .build()
                .unwrap(),
        ] {
            let response = client
                .post(format!("http://{addr}"))
                .header("content-type", "application/json")
                .body(body)
                .send()
                .await
                .unwrap();
            let version = response.version();
            let headers = response.headers().clone();
            assert_eq!(
                headers["content-length"],
                expected.len().to_string().as_str(),
                "{version:?}"
            );
            assert_eq!(headers["content-type"], "application/json", "{version:?}");
            assert!(headers.get("transfer-encoding").is_none(), "{version:?}");
            assert_eq!(
                response.bytes().await.unwrap().as_ref(),
                expected.as_slice(),
                "{version:?}"
            );
        }
        stop.cancel();
        server.await.unwrap().unwrap();
    }

    /// A batch of account reads sharing blocks SHALL answer with the JSON array of the
    /// responses its requests get one by one, byte for byte, in their order and with their
    /// ids: repeated ids, accounts and blocks, both methods for one account, blocks named by
    /// tag, number and hash or left out, `pending`, an unknown block, bad params and other
    /// methods in between. So SHALL such a batch holding an order-sensitive request, which
    /// shares no read.
    #[tokio::test]
    async fn batches_sharing_account_reads_answer_as_their_requests_one_by_one() {
        let storage = crate::test_utils::setup_store().await;
        crate::test_utils::add_legacy_tx_blocks(&storage, 2, 2).await;
        let genesis_hash = format!(
            "{:#x}",
            storage.get_block_header(0).unwrap().unwrap().hash()
        );
        let context = default_context_with_storage(storage).await;
        let funded = r#""0x0000000000000000000000000000000000000000""#;
        let with_nonce = r#""0x00000961ef480eb55e80d19ad83579a64c007002""#;
        let read = |id: &str, method: &str, params: String| {
            format!(r#"{{"jsonrpc":"2.0","id":{id},"method":"{method}","params":{params}}}"#)
        };
        let reads = vec![
            read("1", "eth_getBalance", format!(r#"[{funded},"earliest"]"#)),
            read(
                "2",
                "eth_getTransactionCount",
                format!(r#"[{with_nonce},"earliest"]"#),
            ),
            read("3", "eth_chainId", "[]".to_string()),
            read("4", "eth_getBalance", format!(r#"[{funded},"earliest"]"#)),
            read(
                "4",
                "eth_getTransactionCount",
                format!(r#"[{funded},"earliest"]"#),
            ),
            read(
                r#""five""#,
                "eth_getBalance",
                format!(r#"[{with_nonce},"0x0"]"#),
            ),
            read("6", "eth_getBalance", format!(r#"[{funded},"0x0"]"#)),
            read(
                "7",
                "eth_getBalance",
                format!(r#"[{funded},"{genesis_hash}"]"#),
            ),
            read(
                "8",
                "eth_getTransactionCount",
                format!(r#"[{with_nonce},{{"blockHash":"{genesis_hash}"}}]"#),
            ),
            read("9", "eth_getBalance", format!("[{funded}]")),
            read(
                "10",
                "eth_getTransactionCount",
                format!(r#"[{with_nonce},"latest"]"#),
            ),
            read(
                "11",
                "eth_getTransactionCount",
                format!(r#"[{with_nonce},"pending"]"#),
            ),
            read(
                "12",
                "eth_getTransactionCount",
                format!(r#"[{funded},"pending"]"#),
            ),
            read("13", "eth_getBalance", format!(r#"[{funded},"0x99"]"#)),
            read(
                "14",
                "eth_getTransactionCount",
                format!(r#"[{with_nonce},"0x99"]"#),
            ),
            read("15", "eth_getBalance", r#"["0x12","earliest"]"#.to_string()),
            read("16", "eth_getBalance", "[]".to_string()),
            read("17", "eth_getCode", format!(r#"[{funded},"earliest"]"#)),
        ];
        let mut with_send = reads.clone();
        with_send.insert(
            3,
            read("18", "eth_sendRawTransaction", r#"["0x00"]"#.to_string()),
        );
        let answered = || SHARED_ACCOUNT_READ_ANSWERS.with(std::cell::Cell::get);
        // Every request naming a block another one names, other than `pending`, is answered
        // from the shared reads, unless the batch holds an order-sensitive request, over
        // HTTP and over WebSocket and IPC, whose messages are served on tasks of their own.
        for (requests, shared) in [(reads, 12), (with_send, 0)] {
            let body = format!("[{}]", requests.join(","));
            let mut expected = b"[".to_vec();
            for (index, request) in requests.iter().enumerate() {
                if index > 0 {
                    expected.push(b',');
                }
                let response =
                    serve_public_request(&serde_json::from_str(request).unwrap(), &context).await;
                expected.extend_from_slice(&response.into_vec());
            }
            expected.push(b']');
            let expected = String::from_utf8(expected).unwrap();
            let answered_before = answered();
            let served = serve_public_body(&context, serde_json::from_str(&body))
                .await
                .into_vec();
            assert_eq!(String::from_utf8(served).unwrap(), expected);
            assert_eq!(answered() - answered_before, shared);
            let answered_before = answered();
            let served = spawn_public(
                serde_json::from_str(&body).unwrap(),
                Arc::new(context.clone()),
            )
            .await
            .into_vec();
            assert_eq!(String::from_utf8(served).unwrap(), expected);
            assert_eq!(answered() - answered_before, shared);
        }
    }

    /// A batch holding large results SHALL reach HTTP/1.1 and cleartext HTTP/2 clients as
    /// the JSON array of the responses its requests get one by one, byte for byte, with its
    /// exact length declared and never chunked, its large results kept as they are.
    #[tokio::test]
    async fn large_result_batches_reach_http_clients_whole() {
        let storage = crate::test_utils::setup_store().await;
        crate::test_utils::add_legacy_tx_blocks(&storage, 2, 60).await;
        let context = default_context_with_storage(storage).await.into_detached();
        let requests = [
            r#"{"jsonrpc":"2.0","id":1,"method":"eth_getBlockByNumber","params":["latest",true]}"#,
            r#"{"jsonrpc":"2.0","id":2,"method":"eth_chainId","params":[]}"#,
            r#"{"jsonrpc":"2.0","id":3,"method":"eth_getBlockByNumber","params":["0x1",true]}"#,
            r#"{"jsonrpc":"2.0","id":4,"method":"eth_getBlockByNumber","params":["0x2",true]}"#,
            r#"{"jsonrpc":"2.0","id":5,"method":"eth_nope","params":[]}"#,
        ];
        let body = format!("[{}]", requests.join(","));
        let mut expected = b"[".to_vec();
        for (index, request) in requests.iter().enumerate() {
            if index > 0 {
                expected.push(b',');
            }
            let response =
                serve_public_request(&serde_json::from_str(request).unwrap(), &context).await;
            expected.extend_from_slice(&response.into_vec());
        }
        expected.push(b']');
        let served = serve_public_body(&context, serde_json::from_str(&body)).await;
        let ResponseBytes::Chunks(chunks) = &served else {
            panic!("a batch with large results is written in chunks");
        };
        assert_eq!(chunks.len(), 7);
        assert_eq!(served.len(), expected.len());
        assert_eq!(served.into_vec(), expected);

        let router = Router::new()
            .route("/", post(handle_http_request))
            .layer(CorsLayer::permissive())
            .with_state(Arc::new(context));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let stop = CancellationToken::new();
        let server = tokio::spawn(server::serve(
            listener,
            router,
            HttpServerConfig::default(),
            stop.clone().cancelled_owned(),
        ));
        for client in [
            reqwest::Client::new(),
            reqwest::Client::builder()
                .http2_prior_knowledge()
                .build()
                .unwrap(),
        ] {
            let response = client
                .post(format!("http://{addr}"))
                .header("content-type", "application/json")
                .body(body.clone())
                .send()
                .await
                .unwrap();
            let version = response.version();
            let headers = response.headers().clone();
            assert_eq!(
                headers["content-length"],
                expected.len().to_string().as_str(),
                "{version:?}"
            );
            assert_eq!(headers["content-type"], "application/json", "{version:?}");
            assert!(headers.get("transfer-encoding").is_none(), "{version:?}");
            assert_eq!(
                response.bytes().await.unwrap().as_ref(),
                expected.as_slice(),
                "{version:?}"
            );
        }
        stop.cancel();
        server.await.unwrap().unwrap();
    }

    /// A batch's responses keep the order of its requests whatever order they complete
    /// in, and its requests run concurrently.
    #[tokio::test]
    async fn concurrent_batch_keeps_request_order() {
        let requests: Vec<RpcRequest> = (0..40).map(|id| request("eth_test", "[]", id)).collect();
        let started = std::time::Instant::now();
        let response = serve_batch(requests, |request| async move {
            let RpcRequestId::Number(id) = request.id else {
                unreachable!("numeric ids")
            };
            // Later requests finish first.
            tokio::time::sleep(Duration::from_millis((40 - id) * 5)).await;
            response_bytes(
                &request.id,
                Ok::<_, RpcErr>(RpcOutput::Value(Value::from(id))),
            )
        })
        .await;
        let responses: Vec<Value> = serde_json::from_slice(&response.into_vec()).unwrap();
        for (expected, response) in responses.iter().enumerate() {
            assert_eq!(response["id"], expected, "{response}");
            assert_eq!(response["result"], expected, "{response}");
        }
        // One at a time would take over four seconds.
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "{:?}",
            started.elapsed()
        );
    }

    /// The responses of a batch take no more than the batch may, whether its requests run in
    /// order or concurrently: those that would not fit, and all once one did not, are errors with
    /// the id of their request, and requests not started by then are not served. A response as
    /// short as the error is given regardless.
    #[tokio::test]
    async fn a_batch_answers_with_errors_past_its_response_budget() {
        const REQUESTS: u64 = 100;
        const LARGE: usize = 10_000;
        const FITTING: usize = 5;
        for (method, concurrency) in [
            ("eth_newFilter", 1),
            ("eth_getLogs", MAX_BATCH_CONCURRENCY),
            ("eth_simulateV1", MAX_BATCH_EVM_CONCURRENCY),
        ] {
            let served = AtomicUsize::new(0);
            let serve = |max_bytes, large: usize| {
                let served = &served;
                let requests = (0..REQUESTS).map(|id| request(method, "[]", id)).collect();
                serve_batch_within(max_bytes, requests, move |request| async move {
                    served.fetch_add(1, Ordering::SeqCst);
                    tokio::task::yield_now().await;
                    let output = RpcOutput::Value(Value::from("x".repeat(large)));
                    response_parts(&request.id, Ok::<_, RpcErr>(output))
                })
            };
            let max_bytes = FITTING * (LARGE + 100);

            let batch = serve(max_bytes, LARGE).await;
            let len = batch.len();
            let responses: Vec<Value> = serde_json::from_slice(&batch.into_vec()).unwrap();
            assert_eq!(responses.len() as u64, REQUESTS, "{method}");
            for (id, response) in responses.iter().enumerate() {
                assert_eq!(response["id"], id, "{method}");
            }
            let (kept, refused): (Vec<_>, Vec<_>) =
                responses.iter().partition(|r| r.get("result").is_some());
            assert_eq!(kept.len(), FITTING, "{method}");
            for response in &refused {
                assert_eq!(response["error"]["code"], -32005, "{method}: {response}");
            }
            let refusals = refused
                .iter()
                .map(|r| r.to_string().len() + 1)
                .sum::<usize>();
            assert!(len <= max_bytes + refusals + 2, "{method}: {len}");
            let started = served.swap(0, Ordering::SeqCst);
            assert!(started <= FITTING + concurrency, "{method}: {started}");

            // Within the budget, and past it with responses as short as the error, all are given.
            for (max_bytes, large) in [(MAX_BATCH_RESPONSE_BYTES, LARGE), (1, 1)] {
                let batch = serve(max_bytes, large).await.into_vec();
                let responses: Vec<Value> = serde_json::from_slice(&batch).unwrap();
                assert!(
                    responses.iter().all(|r| r.get("result").is_some()),
                    "{method}"
                );
            }
        }
    }

    /// A batch holding a request whose effect depends on its order runs one request at a
    /// time; otherwise requests overlap, and at most two of them run the EVM at once.
    #[tokio::test]
    async fn batch_concurrency_follows_its_methods() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        async fn max_overlap(methods: &[&str], counted: &str) -> usize {
            let (running, peak) = (AtomicUsize::new(0), AtomicUsize::new(0));
            let requests = methods
                .iter()
                .enumerate()
                .map(|(id, method)| request(method, "[]", id as u64))
                .collect();
            serve_batch(requests, |request| {
                let (running, peak) = (&running, &peak);
                async move {
                    let counts = request.method == counted;
                    if counts {
                        let now = running.fetch_add(1, Ordering::SeqCst) + 1;
                        peak.fetch_max(now, Ordering::SeqCst);
                    }
                    tokio::time::sleep(Duration::from_millis(20)).await;
                    if counts {
                        running.fetch_sub(1, Ordering::SeqCst);
                    }
                    response_bytes(&request.id, Ok::<_, RpcErr>(RpcOutput::Value(Value::Null)))
                }
            })
            .await;
            peak.load(Ordering::SeqCst)
        }
        let reads = ["eth_getBalance"; 20];
        assert!(max_overlap(&reads, "eth_getBalance").await > 2);
        let polls = ["eth_blockNumber"; 10];
        assert_eq!(max_overlap(&polls, "eth_blockNumber").await, 1);
        let mut mixed = polls.to_vec();
        mixed.push("eth_getBalance");
        assert!(max_overlap(&mixed, "eth_blockNumber").await > 1);
        let mut with_send = reads.to_vec();
        with_send.push("eth_sendRawTransaction");
        assert_eq!(max_overlap(&with_send, "eth_getBalance").await, 1);
        let calls = ["eth_call"; 10];
        assert_eq!(
            max_overlap(&calls, "eth_call").await,
            MAX_BATCH_EVM_CONCURRENCY
        );
        for witness_method in [
            "debug_executionWitness",
            "debug_executionWitnessByBlockHash",
        ] {
            let witnesses = [witness_method; 10];
            assert_eq!(
                max_overlap(&witnesses, witness_method).await,
                MAX_BATCH_EVM_CONCURRENCY
            );
        }
    }

    /// Requests sent as one HTTP body get their responses in one array, in order.
    #[tokio::test]
    async fn http_batch_responses_are_in_request_order() {
        let context = default_context_with_storage(crate::test_utils::setup_store().await).await;
        let body = r#"[
            {"jsonrpc":"2.0","id":3,"method":"eth_chainId","params":[]},
            {"jsonrpc":"2.0","id":"b","method":"eth_nope","params":[]},
            {"jsonrpc":"2.0","id":1,"method":"eth_blockNumber","params":[]}
        ]"#;
        let response = crate::test_utils::call_http(&context, body.to_string()).await;
        let ids: Vec<Value> = response
            .as_array()
            .unwrap()
            .iter()
            .map(|response| response["id"].clone())
            .collect();
        assert_eq!(ids, vec![Value::from(3), Value::from("b"), Value::from(1)]);
        assert_eq!(response[1]["error"]["code"], -32601);
        assert_eq!(response[2]["result"], "0x0");
    }

    /// The node's servers end to end: the public port over HTTP/1.1, cleartext HTTP/2 and
    /// WebSocket, the engine port over both HTTP versions, and the IPC socket with its
    /// subscriptions; and shutdown removes the socket file.
    #[tokio::test]
    async fn servers_answer_over_every_transport() {
        use futures::{SinkExt, StreamExt};
        use std::os::unix::fs::PermissionsExt;
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

        let storage = crate::test_utils::setup_store().await;
        let blockchain = Arc::new(Blockchain::for_test_harness(storage.clone()));
        let socket_dir = tempfile::tempdir().unwrap();
        let socket_path = socket_dir.path().join("ethrex.ipc");
        let localhost: SocketAddr = "127.0.0.1:0".parse().unwrap();
        let subscription_manager = SubscriptionManager::spawn(storage.clone());
        let cancel = CancellationToken::new();
        let bound = bind_api(
            cancel.clone(),
            localhost,
            Some(WebSocketConfig {
                addr: localhost,
                subscription_manager: subscription_manager.clone(),
            }),
            localhost,
            storage.clone(),
            blockchain,
            Bytes::new(),
            crate::test_utils::example_shared_local_node(),
            crate::test_utils::dummy_sync_manager().await,
            crate::test_utils::dummy_peer_handler(storage.clone()).await,
            ClientVersion::new(
                "ethrex".to_string(),
                "0.1.0".to_string(),
                "test".to_string(),
                "abcd1234".to_string(),
                "x86_64-unknown-linux".to_string(),
                "1.70.0".to_string(),
            ),
            None,
            30_000_000,
            DEFAULT_RPC_GAS_CAP,
            String::new(),
            crate::test_utils::all_namespaces_for_tests(),
            LogQueryLimits::default(),
            DEFAULT_AUTHRPC_MAX_INFLIGHT_BODY_SIZE,
            Default::default(),
            Some(IpcListener::bind(&socket_path).unwrap()),
        )
        .await
        .unwrap();
        let http_addr = bound.http.0.local_addr().unwrap();
        let auth_addr = bound.authrpc.0.local_addr().unwrap();
        let auth_context = bound.ipc.as_ref().unwrap().1.clone();
        let server = tokio::spawn(bound.serve());

        assert_eq!(
            std::fs::metadata(&socket_path)
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
        let expected_chain_id = format!("{:#x}", storage.get_chain_config().chain_id);

        let chain_id = r#"{"jsonrpc":"2.0","id":1,"method":"eth_chainId","params":[]}"#;
        let batch = format!(
            r#"[{chain_id},{{"jsonrpc":"2.0","id":2,"method":"eth_blockNumber","params":[]}}]"#
        );
        for client in [
            reqwest::Client::new(),
            reqwest::Client::builder()
                .http2_prior_knowledge()
                .build()
                .unwrap(),
        ] {
            let response = client
                .post(format!("http://{http_addr}"))
                .header("content-type", "application/json")
                .body(chain_id)
                .send()
                .await
                .unwrap();
            assert_eq!(
                response.headers()["content-type"],
                "application/json",
                "{:?}",
                response.version()
            );
            let response: Value = response.json().await.unwrap();
            assert_eq!(response["result"], expected_chain_id, "{response}");
            let response: Value = client
                .post(format!("http://{http_addr}"))
                .header("content-type", "application/json")
                .body(batch.clone())
                .send()
                .await
                .unwrap()
                .json()
                .await
                .unwrap();
            assert_eq!(response[1]["result"], "0x0", "{response}");

            let auth = crate::test_utils::jwt_auth_header_for(&auth_context).unwrap();
            let response: Value = client
                .post(format!("http://{auth_addr}"))
                .bearer_auth(auth.0.token())
                .header("content-type", "application/json")
                .body(r#"{"jsonrpc":"2.0","id":7,"method":"engine_exchangeCapabilities","params":[[]]}"#)
                .send()
                .await
                .unwrap()
                .json()
                .await
                .unwrap();
            assert!(response["result"].is_array(), "{response}");
        }
        let response = reqwest::Client::builder()
            .http2_prior_knowledge()
            .build()
            .unwrap()
            .post(format!("http://{http_addr}"))
            .body(chain_id)
            .send()
            .await
            .unwrap();
        assert_eq!(response.version(), reqwest::Version::HTTP_2);

        // IPC: two requests back to back without a separator, then a batch, then a
        // subscription.
        let stream = tokio::net::UnixStream::connect(&socket_path).await.unwrap();
        let (reader, mut writer) = stream.into_split();
        let mut lines = BufReader::new(reader).lines();
        let mut next_line = async || -> Value {
            let line = tokio::time::timeout(Duration::from_secs(10), lines.next_line())
                .await
                .expect("timed out waiting for an IPC response")
                .unwrap()
                .unwrap();
            serde_json::from_str(&line).unwrap()
        };
        writer
            .write_all(format!("{chain_id}{chain_id}\n{batch}\n").as_bytes())
            .await
            .unwrap();
        assert_eq!(next_line().await["result"], expected_chain_id);
        assert_eq!(next_line().await["result"], expected_chain_id);
        assert_eq!(next_line().await[1]["result"], "0x0");
        writer
            .write_all(
                br#"{"jsonrpc":"2.0","id":9,"method":"eth_subscribe","params":["newHeads"]}"#,
            )
            .await
            .unwrap();
        let ipc_subscription = next_line().await["result"].clone();
        assert!(ipc_subscription.is_string(), "{ipc_subscription}");

        // WebSocket on the HTTP port.
        let (mut ws, _) = tokio_tungstenite::connect_async(format!("ws://{http_addr}"))
            .await
            .unwrap();
        ws.send(tokio_tungstenite::tungstenite::Message::Text(
            r#"{"jsonrpc":"2.0","id":5,"method":"eth_subscribe","params":["newHeads"]}"#.into(),
        ))
        .await
        .unwrap();
        let mut next_ws = async || -> Value {
            loop {
                let message = tokio::time::timeout(Duration::from_secs(10), ws.next())
                    .await
                    .expect("timed out waiting for a WebSocket message")
                    .unwrap()
                    .unwrap();
                if let tokio_tungstenite::tungstenite::Message::Text(text) = message {
                    return serde_json::from_str(&text).unwrap();
                }
            }
        };
        let ws_subscription = next_ws().await["result"].clone();
        assert!(ws_subscription.is_string(), "{ws_subscription}");

        let head = BlockHeader {
            number: 1,
            ..Default::default()
        };
        subscription_manager.new_head(head.clone()).unwrap();
        for (notification, subscription) in [
            (next_line().await, ipc_subscription),
            (next_ws().await, ws_subscription),
        ] {
            assert_eq!(notification["method"], "eth_subscription");
            assert_eq!(notification["params"]["subscription"], subscription);
            assert_eq!(
                notification["params"]["result"]["hash"],
                format!("{:#x}", head.hash())
            );
        }

        cancel.cancel();
        drop(writer);
        tokio::time::timeout(Duration::from_secs(10), server)
            .await
            .expect("servers did not shut down")
            .unwrap()
            .unwrap();
        assert!(
            !socket_path.exists(),
            "the IPC socket is removed on shutdown"
        );
    }

    /// The limits every RPC WebSocket applies SHALL refuse a client message over
    /// [`WS_MAX_MESSAGE_SIZE`], and SHALL NOT bound the messages the node sends.
    #[tokio::test]
    async fn websocket_limits_bound_client_messages_but_not_what_the_node_sends() {
        use futures::{SinkExt, StreamExt};
        use tokio_tungstenite::tungstenite::Message as ClientMessage;

        let app = axum::Router::new().route(
            "/",
            axum::routing::get(|upgrade: WebSocketUpgrade| async move {
                limit_websocket_messages(upgrade).on_upgrade(|mut socket| async move {
                    // Answers each message with one larger than any client may send.
                    while let Some(Ok(message)) = socket.recv().await {
                        if let Message::Text(text) = message {
                            let reply =
                                format!("{}:{}", text.len(), "a".repeat(WS_MAX_MESSAGE_SIZE + 1));
                            if socket.send(Message::Text(reply.into())).await.is_err() {
                                break;
                            }
                        }
                    }
                })
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await });
        let (mut ws, _) = tokio_tungstenite::connect_async(format!("ws://{addr}"))
            .await
            .unwrap();

        ws.send(ClientMessage::Text("small".into())).await.unwrap();
        let reply = tokio::time::timeout(Duration::from_secs(10), ws.next())
            .await
            .expect("timed out waiting for the reply")
            .unwrap()
            .unwrap();
        let ClientMessage::Text(reply) = reply else {
            panic!("expected a text reply, got {reply:?}");
        };
        assert!(reply.starts_with("5:"));
        assert_eq!(reply.len(), 2 + WS_MAX_MESSAGE_SIZE + 1);

        let oversized = "a".repeat(WS_MAX_MESSAGE_SIZE + 1);
        let _ = ws.send(ClientMessage::Text(oversized.into())).await;
        let after = tokio::time::timeout(Duration::from_secs(10), ws.next())
            .await
            .expect("the node closes the connection");
        assert!(
            !matches!(after, Some(Ok(ClientMessage::Text(_)))),
            "an oversized message was served"
        );
    }

    /// Dropping the future of a request served on a task of its own, as closing its
    /// connection does, SHALL abort that task, dropping its handler.
    #[tokio::test]
    async fn dropping_a_routed_request_aborts_its_task() {
        use std::sync::atomic::{AtomicBool, Ordering};
        struct SetOnDrop(Arc<AtomicBool>);
        impl Drop for SetOnDrop {
            fn drop(&mut self) {
                self.0.store(true, Ordering::SeqCst);
            }
        }

        let dropped = Arc::new(AtomicBool::new(false));
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let started_tx = Arc::new(std::sync::Mutex::new(Some(started_tx)));
        let route = {
            let dropped = dropped.clone();
            move |_request: RpcRequest| {
                let handler = SetOnDrop(dropped.clone());
                let started = started_tx.lock().unwrap().take();
                async move {
                    let _handler = handler;
                    if let Some(started) = started {
                        let _ = started.send(());
                    }
                    std::future::pending::<Result<Value, RpcErr>>().await
                }
            }
        };
        let response = spawn_routed(
            RpcRequestWrapper::Single(request("eth_chainId", "[]", 1)),
            route,
        );
        started_rx.await.unwrap();
        drop(response);
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while !dropped.load(Ordering::SeqCst) {
            assert!(
                std::time::Instant::now() < deadline,
                "the request's task kept running"
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    /// Notification entries fed to a WebSocket SHALL reach the client once flushed, one
    /// text frame per notification, in order, whether an entry holds one notification or
    /// several, one per line.
    #[tokio::test]
    async fn fed_notifications_reach_websocket_clients_one_frame_each() {
        use futures::StreamExt;

        let entries = [
            r#"{"n":1}"#.to_string(),
            "{\"n\":2}\n{\"n\":3}\n{\"n\":4}".to_string(),
            r#"{"n":5}"#.to_string(),
        ];
        let app = axum::Router::new().route(
            "/",
            axum::routing::get(move |upgrade: WebSocketUpgrade| async move {
                upgrade.on_upgrade(move |mut socket| async move {
                    let mut transport = WsTransport(&mut socket);
                    for entry in entries {
                        assert!(transport.feed_notifications(entry).await);
                    }
                    assert!(transport.flush().await);
                    // Open until the client closes it.
                    while socket.recv().await.is_some_and(|message| message.is_ok()) {}
                })
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await });
        let (mut ws, _) = tokio_tungstenite::connect_async(format!("ws://{addr}"))
            .await
            .unwrap();
        for n in 1..=5 {
            let message = tokio::time::timeout(Duration::from_secs(10), ws.next())
                .await
                .expect("timed out waiting for a notification")
                .unwrap()
                .unwrap();
            assert_eq!(
                message,
                tokio_tungstenite::tungstenite::Message::Text(format!(r#"{{"n":{n}}}"#).into())
            );
        }
    }

    /// Asserts that `method` with `params` is answered on the direct path with a serialized
    /// result that parses to what the `Value` path answers, or with the same error, and
    /// returns the serialized result or the error.
    async fn direct_matching_value(
        context: &RpcApiContext,
        method: &str,
        params: &str,
    ) -> Result<bytes::Bytes, String> {
        let request = request(method, params, 1);
        let direct = dispatch_public_request(&request, context).await;
        let value = map_http_requests(&request, context.clone()).await;
        match (direct, value) {
            (Ok(RpcOutput::Raw(raw)), Ok(value)) => {
                assert_eq!(
                    serde_json::from_slice::<Value>(&raw).unwrap(),
                    value,
                    "{method} {params}"
                );
                Ok(raw)
            }
            (Ok(RpcOutput::Value(_)), _) => {
                panic!("{method} must be answered with a serialized result")
            }
            (Err(direct), Err(value)) => {
                assert_eq!(
                    format!("{direct:?}"),
                    format!("{value:?}"),
                    "{method} {params}"
                );
                Err(format!("{direct:?}"))
            }
            (direct, value) => panic!("{method} {params}: {direct:?} vs {value:?}"),
        }
    }

    /// Block receipts and blocks read cold, the body read in the same hop as the receipts
    /// and as the build, and the transaction getters, answered from the transaction cache
    /// once built, SHALL answer what the `Value` path answers: for the genesis block, a block
    /// stored without its body, a block missing a receipt, both again at and below the
    /// earliest block with history, a block no longer canonical, an index past the last
    /// transaction and a pending transaction. Only transactions found in canonical blocks
    /// SHALL be kept.
    #[tokio::test]
    async fn cold_receipts_and_cached_transactions_match_value_results() {
        use ethrex_common::types::{
            Block, LegacyTransaction, Log, MempoolTransaction, Receipt, Transaction, TxType,
        };
        use ethrex_crypto::NativeCrypto;
        let storage = crate::test_utils::setup_store().await;
        crate::test_utils::add_legacy_tx_blocks(&storage, 3, 2).await;
        let hash_at = |number: u64| storage.get_block_header(number).unwrap().unwrap().hash();
        let three = hash_at(3);
        let body = storage
            .get_block_body_by_hash(three)
            .await
            .unwrap()
            .unwrap();
        let receipts = |count: usize| -> Vec<Receipt> {
            (0..count)
                .map(|index| {
                    let log = Log {
                        address: H160::from_low_u64_be(index as u64 + 1),
                        topics: vec![H256::from_low_u64_be(7)],
                        data: vec![1, 2, 3].into(),
                    };
                    Receipt::new(TxType::Legacy, true, 21_000 * (index as u64 + 1), vec![log])
                })
                .collect()
        };
        for number in 1..=3 {
            storage
                .add_receipts(hash_at(number), receipts(2))
                .await
                .unwrap();
        }
        let header = |number: u64, parent_hash: H256, tag: u8| BlockHeader {
            number,
            parent_hash,
            timestamp: number * 12,
            gas_limit: 30_000_000,
            base_fee_per_gas: Some(1_000_000_000),
            extra_data: vec![tag].into(),
            ..Default::default()
        };
        // Block 4 is stored without its body, block 5 with one receipt of its two.
        let four = header(4, three, 4);
        let five = Block::new(header(5, four.hash(), 5), body.clone());
        storage.add_block_headers(vec![four.clone()]).await.unwrap();
        storage.add_block(five.clone()).await.unwrap();
        storage
            .add_receipts(five.hash(), receipts(1))
            .await
            .unwrap();
        // A sibling of block 2 the chain left behind.
        let sibling = Block::new(header(2, hash_at(1), 0xee), body.clone());
        storage.add_block(sibling.clone()).await.unwrap();
        storage
            .forkchoice_update(vec![(4, four.hash())], 5, five.hash(), None, None)
            .await
            .unwrap();
        let two = hash_at(2);
        let tx_hash = body.transactions[1].hash(&NativeCrypto);
        // A transaction only the mempool holds.
        let Transaction::LegacyTransaction(signed) = &body.transactions[0] else {
            panic!("the fixture holds legacy transactions");
        };
        let pending = Transaction::LegacyTransaction(LegacyTransaction {
            nonce: 99,
            gas_price: signed.gas_price,
            gas: signed.gas,
            to: signed.to.clone(),
            value: signed.value,
            v: signed.v,
            r: signed.r,
            s: signed.s,
            ..Default::default()
        });
        let pending_hash = pending.hash(&NativeCrypto);
        let pending_sender = pending.sender(&NativeCrypto).unwrap();
        let context = default_context_with_storage(storage.clone()).await;
        context
            .blockchain
            .mempool
            .add_transaction(
                pending_hash,
                pending_sender,
                MempoolTransaction::new(pending, pending_sender),
                None,
                None,
            )
            .unwrap();

        let hex = |hash: H256| format!("{hash:#x}");
        let requests = |phase: &str| {
            let mut requests = vec![
                ("eth_getBlockReceipts", r#"["0x0"]"#.to_string()),
                ("eth_getBlockReceipts", r#"["0x1"]"#.to_string()),
                ("eth_getBlockReceipts", r#"["0x4"]"#.to_string()),
                ("eth_getBlockReceipts", r#"["0x5"]"#.to_string()),
                (
                    "eth_getBlockReceipts",
                    format!(r#"["{}"]"#, hex(four.hash())),
                ),
                (
                    "eth_getBlockReceipts",
                    format!(r#"["{}"]"#, hex(sibling.hash())),
                ),
                ("eth_getBlockReceipts", r#"["0x99"]"#.to_string()),
                ("eth_getBlockByNumber", r#"["0x4",true]"#.to_string()),
                ("eth_getBlockByNumber", r#"["0x4",false]"#.to_string()),
                ("eth_getBlockByNumber", r#"["0x5",true]"#.to_string()),
                (
                    "eth_getBlockByHash",
                    format!(r#"["{}",false]"#, hex(sibling.hash())),
                ),
                (
                    "eth_getTransactionByHash",
                    format!(r#"["{}"]"#, hex(tx_hash)),
                ),
                (
                    "eth_getTransactionByHash",
                    format!(r#"["{}"]"#, hex(pending_hash)),
                ),
                (
                    "eth_getTransactionByHash",
                    format!(r#"["{}"]"#, hex(H256::repeat_byte(0x42))),
                ),
                (
                    "eth_getTransactionByBlockNumberAndIndex",
                    r#"["0x2","0x1"]"#.to_string(),
                ),
                (
                    "eth_getTransactionByBlockNumberAndIndex",
                    r#"["0x4","0x0"]"#.to_string(),
                ),
                (
                    "eth_getTransactionByBlockNumberAndIndex",
                    r#"["0x2","0x5"]"#.to_string(),
                ),
                (
                    "eth_getTransactionByBlockNumberAndIndex",
                    r#"["0x99","0x0"]"#.to_string(),
                ),
                (
                    "eth_getTransactionByBlockHashAndIndex",
                    format!(r#"["{}","0x0"]"#, hex(two)),
                ),
                (
                    "eth_getTransactionByBlockHashAndIndex",
                    format!(r#"["{}","0x0"]"#, hex(sibling.hash())),
                ),
                (
                    "eth_getTransactionByBlockHashAndIndex",
                    format!(r#"["{}","0x0"]"#, hex(four.hash())),
                ),
                (
                    "eth_getTransactionByBlockHashAndIndex",
                    format!(r#"["{}","0x0"]"#, hex(H256::repeat_byte(0x42))),
                ),
            ];
            if phase == "pruned" {
                requests.retain(|(method, _)| !method.contains("ByHash"));
            }
            requests
        };
        // Twice: cold, then from the caches.
        let mut answers = Vec::new();
        for _ in 0..2 {
            let mut round = Vec::new();
            for (method, params) in requests("kept") {
                round.push(direct_matching_value(&context, method, &params).await);
            }
            answers.push(round);
        }
        assert_eq!(answers[0], answers[1]);
        let errors: Vec<&String> = answers[0].iter().filter_map(|a| a.as_ref().err()).collect();
        assert_eq!(errors.len(), 2, "{errors:?}");
        assert!(
            errors
                .iter()
                .all(|error| error.contains("Expected 2 receipts, got"))
        );
        // The genesis block has no receipts.
        assert_eq!(answers[0][0].as_ref().unwrap().as_ref(), b"[]");

        let cache = &context.result_cache;
        assert!(cache.cached_receipts(&hash_at(1)).is_some());
        assert!(cache.cached_transaction(&two, 1).is_some());
        assert!(cache.cached_transaction(&two, 0).is_some());
        assert!(cache.cached_transaction(&sibling.hash(), 0).is_none());
        assert!(cache.cached_transaction(&four.hash(), 0).is_none());
        let kept = cache.kept_transactions();
        // The transactions found by hash, number and index, and canonical hash and index.
        assert_eq!(kept, 3);

        // Below and at the earliest block with history.
        storage.update_earliest_block_number(5).await.unwrap();
        let mut pruned = 0;
        for (method, params) in requests("pruned") {
            let answer = direct_matching_value(&context, method, &params).await;
            pruned += usize::from(
                answer
                    .as_ref()
                    .is_err_and(|error| error.contains("PrunedHistoryUnavailable")),
            );
        }
        // Block 4's receipts by number and by hash, both its block forms and its transaction
        // by number and by hash; block 5's receipts, missing at the earliest block; and the
        // receipts of block 2's sibling, missing below it.
        assert_eq!(pruned, 8);
        assert_eq!(cache.kept_transactions(), kept);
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

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn probe_listener_available_detects_occupied_allows_time_wait_and_never_listens() {
        // 1. Occupied listening port MUST fail immediately at probe time.
        let occupied = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let occupied_addr = occupied.local_addr().unwrap();
        let err = probe_listener_available(RpcRole::AuthRpc, occupied_addr)
            .expect_err("probe_listener_available must fail on already-listening port");
        assert_eq!(err.role, RpcRole::AuthRpc);
        assert_eq!(err.addr, occupied_addr);
        drop(occupied);

        // 2. Probing a free port succeeds and leaves the port completely closed (immediate
        //    `ConnectionRefused`, never `TCP_LISTEN`), so deferred `bind_listener` succeeds cleanly.
        let probe_port = {
            let tmp = TcpListener::bind("127.0.0.1:0").await.unwrap();
            tmp.local_addr().unwrap()
        };
        probe_listener_available(RpcRole::AuthRpc, probe_port)
            .expect("probe on free port succeeds");
        let connect_err =
            std::net::TcpStream::connect_timeout(&probe_port, Duration::from_millis(200))
                .expect_err("probed port must remain closed until bind_listener runs");
        assert_eq!(connect_err.kind(), std::io::ErrorKind::ConnectionRefused);

        // 3. Fast rolling restart over a real `TIME_WAIT` socket created by a previous
        //    `bind_listener` server: probing succeeds AND subsequent `bind_listener` succeeds.
        let tw_srv = bind_listener(RpcRole::AuthRpc, SocketAddr::from(([127, 0, 0, 1], 0)))
            .await
            .unwrap();
        let tw_addr = tw_srv.local_addr().unwrap();
        let tw_cli = tokio::net::TcpStream::connect(tw_addr).await.unwrap();
        let (tw_acc, _) = tw_srv.accept().await.unwrap();
        drop(tw_acc); // Server-side active close creates TIME_WAIT on `tw_addr`.
        drop(tw_cli);
        drop(tw_srv);

        probe_listener_available(RpcRole::AuthRpc, tw_addr)
            .expect("probe must succeed over lingering TIME_WAIT from prior server");
        let rebound = bind_listener(RpcRole::AuthRpc, tw_addr)
            .await
            .expect("bind_listener must rebind cleanly over TIME_WAIT on rolling restart");
        assert_eq!(rebound.local_addr().unwrap(), tw_addr);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn serve_authrpc_isolated_drains_inflight_and_rejects_new_on_shutdown() {
        use std::io::{Read, Write};
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let inflight_entered = Arc::new(AtomicBool::new(false));
        let late_hits = Arc::new(AtomicUsize::new(0));
        let (release_tx, release_rx) = oneshot::channel::<()>();
        let release_rx = Arc::new(Mutex::new(Some(release_rx)));
        let entered_clone = Arc::clone(&inflight_entered);
        let late_clone = Arc::clone(&late_hits);

        let router = Router::new()
            .route("/ping", axum::routing::get(|| async { "ok" }))
            .route(
                "/inflight",
                axum::routing::post(move || {
                    let entered = Arc::clone(&entered_clone);
                    let rx_slot = Arc::clone(&release_rx);
                    async move {
                        entered.store(true, Ordering::Release);
                        let rx = rx_slot.lock().unwrap().take();
                        if let Some(rx) = rx {
                            let _ = rx.await;
                        }
                        "inflight-ok"
                    }
                }),
            )
            .route(
                "/late",
                axum::routing::post(move || {
                    let hits = Arc::clone(&late_clone);
                    async move {
                        hits.fetch_add(1, Ordering::SeqCst);
                        "late-ok"
                    }
                }),
            );

        let cancel = CancellationToken::new();
        let classifier_gate = AuthRpcClassifierGate::new();
        let clean_flag = classifier_gate.drained_cleanly_flag();
        let server_task = tokio::spawn(serve_authrpc_isolated_with_timeouts(
            listener,
            router,
            cancel.clone(),
            classifier_gate,
            Duration::from_secs(2),
            ClassifierDrainTimeouts::with_drain(Duration::from_secs(1)),
            Duration::from_secs(1),
        ));

        // Confirm readiness.
        let mut ready = false;
        for _ in 0..50 {
            if let Ok(resp) =
                tokio::task::spawn_blocking(move || http_get_ping(addr, Duration::from_millis(100)))
                    .await
                    .unwrap()
                && resp.starts_with("HTTP/1.1 200 OK")
            {
                ready = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(ready, "Auth-RPC server did not become ready");

        // Open an established HTTP/2 prior-knowledge connection (matching `server.rs` HTTP/2
        // support) and start an active in-flight `/inflight` request before triggering shutdown.
        let h2_client = reqwest::Client::builder()
            .http2_prior_knowledge()
            .timeout(Duration::from_secs(3))
            .build()
            .unwrap();
        let inflight_client = h2_client.clone();
        let inflight_req = tokio::spawn(async move {
            inflight_client
                .post(format!("http://{addr}/inflight"))
                .send()
                .await
        });

        // Also hold an established HTTP/1.1 keep-alive connection open to verify a late request
        // over HTTP/1.1 cannot execute `/late` after shutdown starts.
        let mut h1_keepalive =
            std::net::TcpStream::connect_timeout(&addr, Duration::from_millis(200)).unwrap();
        h1_keepalive
            .set_read_timeout(Some(Duration::from_millis(500)))
            .unwrap();
        h1_keepalive
            .write_all(b"GET /ping HTTP/1.1\r\nHost: localhost\r\nConnection: keep-alive\r\n\r\n")
            .unwrap();
        // Drain the complete initial HTTP/1.1 response (headers + 2-byte `"ok"` body) so no
        // trailing bytes can ever be mistaken for the subsequent post-shutdown response.
        let mut ping_resp = Vec::new();
        let mut ping_buf = [0u8; 512];
        while !ping_resp.ends_with(b"\r\n\r\nok") {
            let n = h1_keepalive.read(&mut ping_buf).unwrap();
            assert!(
                n > 0,
                "unexpected EOF while reading initial keep-alive ping"
            );
            ping_resp.extend_from_slice(&ping_buf[..n]);
        }
        assert!(
            ping_resp.starts_with(b"HTTP/1.1 200 OK"),
            "initial keep-alive ping failed"
        );

        for _ in 0..100 {
            if inflight_entered.load(Ordering::Acquire) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert!(
            inflight_entered.load(Ordering::Acquire),
            "in-flight handler never entered before SIGTERM"
        );

        // Trigger root shutdown while `/inflight` is active. Because `authrpc_shutdown` is a
        // child token of `cancel`, the isolated middleware observes shutdown synchronously!
        cancel.cancel();

        // Immediately send a brand-new `/late` request on the ALREADY-ESTABLISHED HTTP/2
        // connection AND on the already-established HTTP/1.1 keep-alive connection.
        // Neither may ever enter the `/late` handler (must get 503 or prompt transport closure,
        // never a timeout/stall).
        let late_h2 = h2_client
            .post(format!("http://{addr}/late"))
            .timeout(Duration::from_millis(500))
            .send()
            .await;
        match late_h2 {
            Ok(resp) => {
                assert_eq!(
                    resp.status(),
                    reqwest::StatusCode::SERVICE_UNAVAILABLE,
                    "established HTTP/2 request after root cancel must get 503"
                );
            }
            Err(err) => {
                assert!(
                    !err.is_timeout(),
                    "established HTTP/2 request after root cancel must not stall/time out: {err}"
                );
            }
        }
        let _ = h1_keepalive
            .write_all(b"POST /late HTTP/1.1\r\nHost: localhost\r\nContent-Length: 0\r\n\r\n");
        let mut late_h1 = Vec::new();
        let mut late_h1_buf = [0u8; 512];
        while !late_h1.windows(2).any(|w| w == b"\r\n") {
            match h1_keepalive.read(&mut late_h1_buf) {
                Ok(0) => break,
                Err(err) => {
                    assert!(
                        !matches!(
                            err.kind(),
                            std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                        ),
                        "established HTTP/1.1 keep-alive request after root cancel must not stall: {err}"
                    );
                    break;
                }
                Ok(read_n) => late_h1.extend_from_slice(&late_h1_buf[..read_n]),
            }
        }
        if !late_h1.is_empty() {
            let text = String::from_utf8_lossy(&late_h1);
            assert!(
                text.starts_with("HTTP/1.1 503"),
                "established HTTP/1.1 request after root cancel must get 503 or EOF, got {text:?}"
            );
        }
        assert_eq!(
            late_hits.load(Ordering::SeqCst),
            0,
            "late requests sent after root cancellation must NEVER invoke handler"
        );

        // Server MUST still be draining while `/inflight` runs, and MUST reject new TCP connects.
        assert!(
            !server_task.is_finished(),
            "Auth-RPC must wait for in-flight engine_newPayload before completing shutdown"
        );
        let late_connect = std::net::TcpStream::connect_timeout(&addr, Duration::from_millis(100));
        assert!(
            late_connect.is_err(),
            "listener must stop accepting new TCP connections immediately on SIGTERM"
        );

        // Complete `/inflight` and verify it finishes cleanly with 200 OK and `clean_flag == true`.
        let _ = release_tx.send(());
        let resp = inflight_req
            .await
            .unwrap()
            .expect("in-flight HTTP/2 request must succeed during graceful shutdown");
        assert_eq!(resp.status(), reqwest::StatusCode::OK);
        assert_eq!(resp.text().await.unwrap(), "inflight-ok");

        let res = tokio::time::timeout(Duration::from_secs(2), server_task)
            .await
            .expect("Auth-RPC server did not exit promptly after in-flight request drained")
            .expect("server task panicked");
        assert!(res.is_ok());
        assert!(
            clean_flag.load(Ordering::Acquire),
            "clean Auth-RPC drain must report drained_cleanly == true"
        );
        assert_eq!(late_hits.load(Ordering::SeqCst), 0);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn serve_authrpc_isolated_tracks_executor_jobs_and_reports_incomplete_drain() {
        let gate = AuthRpcClassifierGate::new();
        let exec_token = gate
            .try_reserve_executor_job()
            .expect("executor job reservation succeeds while gate is open");

        // Closing the gate MUST wait for the tracked executor job and report `false` if it
        // outlives the admitted-write drain deadline.
        let gate_bg = gate.clone();
        let drain_task = tokio::spawn(async move {
            gate_bg
                .close_and_drain(ClassifierDrainTimeouts {
                    drain: Duration::from_millis(20),
                    cancel_grace: Duration::from_millis(20),
                    admitted_writes: Duration::from_millis(250),
                })
                .await
        });

        // Wait deterministically until `close_and_drain` has closed admission (avoiding fixed-sleep
        // flakiness under loaded CI runners).
        for _ in 0..200 {
            if gate.try_reserve_executor_job().is_none() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        assert!(
            gate.try_reserve_executor_job().is_none(),
            "closed gate must reject new executor jobs"
        );
        assert!(
            !drain_task.is_finished(),
            "close_and_drain must wait for active synchronous block_executor job"
        );

        // Hold `exec_token` past `admitted_writes` -> must return `false` (incomplete drain).
        let drained = drain_task.await.unwrap();
        assert!(
            !drained,
            "close_and_drain must report false when block_executor job outlives deadline"
        );
        drop(exec_token);

        // Conversely, when an executor job finishes within `admitted_writes`, `close_and_drain`
        // waits for it and returns `true`.
        let gate2 = AuthRpcClassifierGate::new();
        let exec_token2 = gate2.try_reserve_executor_job().unwrap();
        let gate2_bg = gate2.clone();
        let drain_task2 = tokio::spawn(async move {
            gate2_bg
                .close_and_drain(ClassifierDrainTimeouts {
                    drain: Duration::from_millis(20),
                    cancel_grace: Duration::from_millis(20),
                    admitted_writes: Duration::from_secs(1),
                })
                .await
        });
        for _ in 0..200 {
            if gate2.try_reserve_executor_job().is_none() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        assert!(!drain_task2.is_finished());
        drop(exec_token2);
        assert!(
            drain_task2.await.unwrap(),
            "close_and_drain must report true once block_executor job finishes before deadline"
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
                    match crate::engine::payload::stash_accepted_block(&gate, &store, block, None)
                        .await
                    {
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

    #[test]
    fn is_new_payload_method_matches_all_versions_only() {
        for m in [
            "engine_newPayloadV1",
            "engine_newPayloadV2",
            "engine_newPayloadV3",
            "engine_newPayloadV4",
            "engine_newPayloadV5",
            "engine_newPayloadWithWitnessV4",
            "engine_newPayloadWithWitnessV5",
        ] {
            assert!(is_new_payload_method(m), "expected {m} to match");
        }
        for m in [
            "engine_forkchoiceUpdatedV3",
            "engine_getBlobsV2",
            "engine_exchangeCapabilities",
            "eth_blockNumber",
        ] {
            assert!(!is_new_payload_method(m), "did not expect {m} to match");
        }
    }

    /// Chain history requests SHALL open no EthrexDB state snapshot, cold or warm:
    /// `eth_getLogs` by range and by block hash, `eth_feeHistory` with rewards,
    /// `eth_getBlockByNumber` at numbers and at every tag but `pending`, and
    /// `eth_getBlockReceipts`, and the same requests for blocks the store is missing or
    /// holds without receipts. They read headers, bodies, receipts and the chain's metadata
    /// alone, all of it kept apart from the state.
    #[cfg(feature = "ethrexdb")]
    #[tokio::test]
    async fn chain_history_requests_open_no_ethrexdb_state_snapshot() {
        use ethrex_common::types::{BlockBody, Log, Receipt, Transaction, TxType, bloom_from_logs};
        use ethrex_crypto::NativeCrypto;
        use ethrex_storage::api::StorageBackend;
        use ethrex_storage::backend::ethrexdb_hybrid::EthrexDbHybridBackend;
        use serde_json::json;

        let dir = tempfile::tempdir().unwrap();
        let backend = Arc::new(EthrexDbHybridBackend::open(dir.path(), 16 * 1024 * 1024).unwrap());
        let mut storage = Store::from_backend_for_test(backend.clone(), dir.path()).unwrap();
        let genesis: Genesis =
            serde_json::from_str(include_str!("../../../fixtures/genesis/l1.json")).unwrap();
        storage.add_initial_state(genesis).await.unwrap();
        let genesis_header = storage.get_block_header(0).unwrap().unwrap();
        let root = genesis_header.state_root;
        assert_eq!(backend.inline_merkle_v2_head_root(), Some(root));

        // Blocks 1 to 6, each with two signed, logging transactions; block 5's receipts are
        // not stored.
        let (mut parent_number, mut parent_hash) = (0, genesis_header.hash());
        let mut canonical = Vec::new();
        for number in 1..=6u64 {
            let transactions: Vec<Transaction> = (1..=2)
                .map(|nonce| crate::test_utils::legacy_tx_for_test(number * 10 + nonce))
                .collect();
            let receipts: Vec<Receipt> = (0..2u64)
                .map(|index| {
                    let log = Log {
                        address: H160::from_low_u64_be(0xA0 + index),
                        topics: vec![H256::from_low_u64_be(number)],
                        data: Default::default(),
                    };
                    Receipt::new(TxType::Legacy, true, 21_000 * (index + 1), vec![log])
                })
                .collect();
            let logs: Vec<Log> = receipts
                .iter()
                .flat_map(|receipt| receipt.logs.clone())
                .collect();
            let header = BlockHeader {
                parent_hash,
                number,
                state_root: root,
                gas_limit: genesis_header.gas_limit,
                gas_used: 42_000,
                base_fee_per_gas: Some(1_000_000_000),
                timestamp: genesis_header.timestamp + 12 * number,
                logs_bloom: bloom_from_logs(&logs, &NativeCrypto),
                ..Default::default()
            };
            let hash = header.hash();
            backend
                .commit_flat_v2_block(parent_number, parent_hash, root, number, hash, None, &[])
                .unwrap();
            storage
                .add_block(Block::new(
                    header,
                    BlockBody {
                        transactions,
                        ommers: Default::default(),
                        withdrawals: Default::default(),
                    },
                ))
                .await
                .unwrap();
            if number != 5 {
                storage.add_receipts(hash, receipts).await.unwrap();
            }
            canonical.push((number, hash));
            (parent_number, parent_hash) = (number, hash);
        }
        let hashes: Vec<String> = canonical
            .iter()
            .map(|(_, hash)| format!("{hash:#x}"))
            .collect();
        let hash_of = |number: usize| hashes[number - 1].clone();
        let (head_number, head_hash) = canonical.pop().unwrap();
        storage
            .forkchoice_update(canonical.clone(), head_number, head_hash, Some(3), Some(2))
            .await
            .unwrap();
        let context = default_context_with_storage(storage).await;

        let requests = [
            (
                "eth_getLogs",
                json!([{"fromBlock": "0x1", "toBlock": "0x4"}]),
            ),
            (
                "eth_getLogs",
                json!([{"fromBlock": "0x2", "toBlock": "0x4", "address": format!("{:#x}", H160::from_low_u64_be(0xA1))}]),
            ),
            (
                "eth_getLogs",
                json!([{"fromBlock": "earliest", "toBlock": "safe"}]),
            ),
            (
                "eth_getLogs",
                json!([{"fromBlock": "finalized", "toBlock": "latest"}]),
            ),
            ("eth_getLogs", json!([{"blockHash": hash_of(3)}])),
            ("eth_getLogs", json!([{"blockHash": hash_of(5)}])),
            (
                "eth_getLogs",
                json!([{"blockHash": format!("{:#x}", H256::repeat_byte(7))}]),
            ),
            ("eth_feeHistory", json!(["0x3", "0x4", [25, 75]])),
            ("eth_feeHistory", json!(["0x2", "latest", [50]])),
            ("eth_feeHistory", json!(["0x4", "safe", []])),
            ("eth_getBlockByNumber", json!(["0x2", false])),
            ("eth_getBlockByNumber", json!(["0x4", true])),
            ("eth_getBlockByNumber", json!(["safe", false])),
            ("eth_getBlockByNumber", json!(["finalized", true])),
            ("eth_getBlockByNumber", json!(["latest", false])),
            ("eth_getBlockByNumber", json!(["earliest", false])),
            ("eth_getBlockByNumber", json!(["0x99", false])),
            ("eth_getBlockReceipts", json!(["0x3"])),
            ("eth_getBlockReceipts", json!([hash_of(4)])),
            ("eth_getBlockReceipts", json!(["safe"])),
            ("eth_getBlockReceipts", json!(["0x5"])),
            ("eth_getBlockReceipts", json!(["0x99"])),
        ];
        let opened_before = backend.state_snapshots_opened();
        for (method, params) in &requests {
            let request: RpcRequest = serde_json::from_value(
                json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params}),
            )
            .unwrap();
            let cold = serve_public_request(&request, &context).await.into_vec();
            let warm = serve_public_request(&request, &context).await.into_vec();
            let cold = String::from_utf8(cold).unwrap();
            assert_eq!(cold, String::from_utf8(warm).unwrap(), "{method} {params}");
            assert_eq!(
                backend.state_snapshots_opened(),
                opened_before,
                "{method} {params}: {cold}"
            );
        }
        // The requests above did reach the chain history, and some failed on what it lacks.
        let served = |method: &str, params: Value| {
            let request: RpcRequest = serde_json::from_value(
                json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params}),
            )
            .unwrap();
            let context = &context;
            async move {
                let served = serve_public_request(&request, context).await.into_vec();
                serde_json::from_slice::<Value>(&served).unwrap()
            }
        };
        let logs = served("eth_getLogs", requests[0].1.clone()).await;
        assert_eq!(logs["result"].as_array().map(Vec::len), Some(8), "{logs}");
        let missing = served("eth_getLogs", requests[3].1.clone()).await;
        assert!(missing["error"].is_object(), "{missing}");
        let safe = served("eth_getBlockByNumber", requests[12].1.clone()).await;
        assert_eq!(safe["result"]["number"], "0x3", "{safe}");
        let finalized = served("eth_getBlockByNumber", requests[13].1.clone()).await;
        assert_eq!(finalized["result"]["number"], "0x2", "{finalized}");
        let receipts = served("eth_getBlockReceipts", requests[17].1.clone()).await;
        assert_eq!(
            receipts["result"].as_array().map(Vec::len),
            Some(2),
            "{receipts}"
        );
        // Reading the state does open snapshots.
        let balance = served(
            "eth_getBalance",
            json!(["0x0000000000000000000000000000000000000000", "latest"]),
        )
        .await;
        assert!(balance["result"].is_string(), "{balance}");
        assert!(backend.state_snapshots_opened() > opened_before);
    }
}
