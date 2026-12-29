use std::time::{Duration, Instant};

use bytes::Bytes;
use ethrex_common::H256;
use ethrex_common::types::{
    Block, BlockBody, BlockHash, BlockHeader, BlockNumber, ChainConfig, GenericTransaction,
    Transaction,
};
use ethrex_common::{
    serde_utils,
    tracing::{
        CallTrace, CallTraceFrame, OpcodeTraceResult, PrestateResult, StructLoggerEmit,
        StructLoggerResult,
    },
};
use ethrex_crypto::NativeCrypto;
use ethrex_vm::tracing::OpcodeTracerConfig;
use serde::{Deserialize, Serialize};
use serde_json::{Value, value::RawValue};

use crate::{
    cache::{
        PARALLEL_BUILD_MIN_TXS, TraceCacheKey, TracerCacheSpec, TxTraceCacheKey, join_json_array,
        map_each_in_order,
    },
    eth::{
        RpcEvmClass, acquire_rpc_evm_permit, block::ensure_history_retained,
        spawn_rpc_evm_blocking_with_timeout, transaction::simulation_gas_limit,
    },
    response::RpcOutput,
    rpc::{RawRpcHandler, RpcApiContext, RpcHandler, TypedRpcHandler},
    types::{
        block_identifier::{BlockIdentifier, BlockIdentifierOrHash, BlockTag},
        block_override::BlockOverrideSet,
        state_override::StateOverrideSet,
    },
    utils::RpcErr,
};
use ethrex_blockchain::{
    Blockchain,
    error::ChainError,
    tracing::{TraceCallOverrides, TraceCallState},
};
use ethrex_storage::error::StoreError;

/// Default max amount of blocks to re-excute if it is not given
const DEFAULT_REEXEC: u32 = 128;
/// Hard ceiling on caller-supplied `reexec` blocks.
const MAX_TRACE_REEXEC: u64 = 1024;
/// Default max amount of time to spend tracing a transaction (doesn't take into account state rebuild time)
const DEFAULT_TIMEOUT: Duration = Duration::from_secs(5);
/// Hard server ceiling on caller-supplied tracing timeouts.
const MAX_TRACE_TIMEOUT: Duration = Duration::from_secs(60);
/// The error a trace that runs out of time answers with.
const TRACING_TIMEOUT: &str = "Tracing Timeout";

pub struct TraceTransactionRequest {
    tx_hash: H256,
    trace_config: TraceConfig,
}

pub struct TraceBlockByNumberRequest {
    block: BlockIdentifier,
    trace_config: TraceConfig,
}

pub struct TraceBlockByHashRequest {
    block_hash: BlockHash,
    trace_config: TraceConfig,
}

pub struct TraceCallRequest {
    transaction: GenericTransaction,
    block: BlockIdentifierOrHash,
    trace_config: TraceCallConfig,
}

/// `debug_traceCall`'s third parameter. Extends [`TraceConfig`] with `txIndex`, the
/// in-block transaction index whose pre-state the call should run on top of, and with
/// geth's two override sets (geth's `TraceCallConfig`).
///
/// The override sets belong *here*, not in extra positional params: geth carries them
/// as fields of this object. Positional params 4 and 5 are also accepted as an ethrex
/// extension for backwards compatibility (see [`TraceCallRequest::parse`]).
///
/// Deliberately not `deny_unknown_fields`: geth's `TraceConfig` embeds its struct-logger
/// config, so a legitimate client may send `enableMemory`/`disableStack` at this level.
#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct TraceCallConfig {
    #[serde(flatten)]
    base: TraceConfig,
    // geth serializes `txIndex` as `hexutil.Uint` (a hex string, e.g. `"0x2"`); accept
    // that as well as a plain JSON number so geth-shaped requests aren't rejected.
    #[serde(default, with = "serde_utils::u64::hex_str_opt")]
    tx_index: Option<u64>,
    #[serde(default)]
    state_overrides: Option<StateOverrideSet>,
    #[serde(default)]
    block_overrides: Option<BlockOverrideSet>,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct TraceConfig {
    #[serde(default)]
    tracer: TracerType,
    // This differs for each different tracer so we will parse it afterwards when we know the type
    #[serde(default)]
    tracer_config: Option<Value>,
    #[serde(default, with = "serde_utils::duration::opt")]
    timeout: Option<Duration>,
    #[serde(default)]
    reexec: Option<u64>,
}

impl TraceConfig {
    /// Rejects caller-supplied `reexec` values above [`MAX_TRACE_REEXEC`] and clamps
    /// `timeout` to [`MAX_TRACE_TIMEOUT`].
    fn validate_and_clamp(&mut self) -> Result<(), RpcErr> {
        if let Some(reexec) = self.reexec
            && reexec > MAX_TRACE_REEXEC
        {
            return Err(RpcErr::BadParams(format!(
                "reexec exceeds maximum allowed value ({MAX_TRACE_REEXEC})"
            )));
        }
        if let Some(timeout) = &mut self.timeout {
            *timeout = (*timeout).min(MAX_TRACE_TIMEOUT);
        }
        Ok(())
    }

    fn effective_reexec(&self) -> u32 {
        self.reexec
            .map(|r| r.min(MAX_TRACE_REEXEC) as u32)
            .unwrap_or(DEFAULT_REEXEC)
    }

    fn effective_timeout(&self) -> Duration {
        self.timeout
            .unwrap_or(DEFAULT_TIMEOUT)
            .min(MAX_TRACE_TIMEOUT)
    }
}

/// The tracer variant to use for a debug trace request.
///
/// **Divergence from geth**: geth's default (when no `tracer` field is provided) is the
/// per-opcode tracer. ethrex keeps `CallTracer` as the default for compatibility with
/// Blockscout-style clients that rely on the no-tracer-specified → callTracer behaviour.
#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase")]
// The wire-format names (`callTracer`, `prestateTracer`, `opcodeTracer`) are
// fixed by client convention; variants must keep the `Tracer` suffix to
// serialize correctly via `rename_all = "camelCase"`.
#[allow(clippy::enum_variant_names)]
enum TracerType {
    #[default]
    CallTracer,
    PrestateTracer,
    /// Per-opcode tracer emitting EIP-3155 step content under the de-facto
    /// `structLogger` wrapper shape (`{failed, gas, returnValue, structLogs}`).
    /// Selected via `"tracer": "opcodeTracer"`.
    OpcodeTracer,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct CallTracerConfig {
    #[serde(default)]
    only_top_call: bool,
    #[serde(default)]
    with_log: bool,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct PrestateTracerConfig {
    #[serde(default)]
    diff_mode: bool,
    #[serde(default)]
    include_empty: bool,
}

impl PrestateTracerConfig {
    fn validate(&self) -> Result<(), RpcErr> {
        if self.diff_mode && self.include_empty {
            return Err(RpcErr::BadParams(
                "cannot use diffMode with includeEmpty".to_string(),
            ));
        }
        Ok(())
    }
}

type BlockTrace<TxTrace> = Vec<BlockTraceComponent<TxTrace>>;

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct BlockTraceComponent<TxTrace: Serialize> {
    tx_hash: H256,
    result: TxTrace,
}

impl<TxTrace: Serialize> From<(H256, TxTrace)> for BlockTraceComponent<TxTrace> {
    fn from(value: (H256, TxTrace)) -> Self {
        BlockTraceComponent {
            tx_hash: value.0,
            result: value.1,
        }
    }
}

impl RpcHandler for TraceTransactionRequest {
    fn parse(params: &Option<Vec<Box<RawValue>>>) -> Result<Self, RpcErr> {
        let params = params
            .as_ref()
            .ok_or(RpcErr::BadParams("No params provided".to_owned()))?;
        if params.len() != 1 && params.len() != 2 {
            return Err(RpcErr::BadParams("Expected 1 or 2 params".to_owned()));
        };
        let mut trace_config: TraceConfig = if params.len() == 2 {
            serde_json::from_str(params[1].get())?
        } else {
            TraceConfig::default()
        };
        trace_config.validate_and_clamp()?;

        Ok(TraceTransactionRequest {
            tx_hash: serde_json::from_str(params[0].get())?,
            trace_config,
        })
    }

    async fn handle(
        &self,
        context: crate::rpc::RpcApiContext,
    ) -> Result<serde_json::Value, crate::utils::RpcErr> {
        let reexec = self.trace_config.effective_reexec();
        let timeout = self.trace_config.effective_timeout();
        match self.trace_config.tracer {
            TracerType::CallTracer => {
                // Parse tracer config now that we know the type
                let config = if let Some(value) = &self.trace_config.tracer_config {
                    serde_json::from_value(value.clone())?
                } else {
                    CallTracerConfig::default()
                };
                let call_trace = context
                    .blockchain
                    .trace_transaction_calls(
                        self.tx_hash,
                        reexec,
                        timeout,
                        config.only_top_call,
                        config.with_log,
                    )
                    .await;
                let call_trace = match call_trace {
                    Ok(call_trace) => call_trace,
                    Err(err) => return Err(self.error_of(&context, err).await),
                };
                // Geth returns a single CallTraceFrame object, not an array.
                // Blockscout expects this format for internal transaction indexing.
                let top_frame = call_trace
                    .into_iter()
                    .next()
                    .ok_or(RpcErr::Internal("Empty call trace".to_string()))?;
                serde_json::to_value(top_frame).map_err(|error| RpcErr::Internal(error.to_string()))
            }
            TracerType::PrestateTracer => {
                let config: PrestateTracerConfig =
                    if let Some(value) = &self.trace_config.tracer_config {
                        serde_json::from_value(value.clone())?
                    } else {
                        PrestateTracerConfig::default()
                    };
                config.validate()?;
                let result = context
                    .blockchain
                    .trace_transaction_prestate(
                        self.tx_hash,
                        reexec,
                        timeout,
                        config.diff_mode,
                        config.include_empty,
                    )
                    .await;
                let result = match result {
                    Ok(result) => result,
                    Err(err) => return Err(self.error_of(&context, err).await),
                };
                match result {
                    PrestateResult::Prestate(trace) => serde_json::to_value(trace)
                        .map_err(|error| RpcErr::Internal(error.to_string())),
                    PrestateResult::Diff(diff) => serde_json::to_value(diff)
                        .map_err(|error| RpcErr::Internal(error.to_string())),
                }
            }
            TracerType::OpcodeTracer => {
                let cfg: OpcodeTracerConfig = self
                    .trace_config
                    .tracer_config
                    .as_ref()
                    .map(|v| serde_json::from_value(v.clone()))
                    .transpose()?
                    .unwrap_or_default();
                let emit = StructLoggerEmit {
                    mem_size: cfg.enable_memory,
                    return_data: cfg.enable_return_data,
                    refund: false,
                };
                let result = context
                    .blockchain
                    .trace_transaction_opcodes(self.tx_hash, reexec, timeout, cfg)
                    .await;
                let result = match result {
                    Ok(result) => result,
                    Err(err) => return Err(self.error_of(&context, err).await),
                };
                // `debug_traceTransaction` returns the geth-RPC structLogger shape.
                serde_json::to_value(StructLoggerResult {
                    result: &result,
                    emit,
                })
                .map_err(|error| RpcErr::Internal(error.to_string()))
            }
        }
    }
}

impl TraceTransactionRequest {
    /// What to answer when tracing the transaction failed with `error`: that its block was pruned,
    /// if it is indexed and its body is gone for that reason.
    async fn error_of(&self, context: &RpcApiContext, error: ChainError) -> RpcErr {
        let storage = &context.storage;
        if let Ok(Some((number, hash, _))) = storage.get_transaction_location(self.tx_hash).await
            && matches!(storage.get_block_body_by_hash(hash).await, Ok(None))
            && let Err(pruned) = ensure_history_retained(storage, number).await
        {
            return pruned;
        }
        trace_error(error)
    }
}

impl RawRpcHandler for TraceTransactionRequest {
    /// [`RpcHandler::handle`]'s trace, from the transaction trace cache or traced afresh and
    /// kept there then (see [`crate::cache`]). A trace is run on the bounded RPC EVM pool
    /// under one deadline counted from the request's arrival, which bounds the wait for an
    /// execution slot, the re-execution of the ancestors whose state is not stored and of
    /// the transactions before this one, the trace and its serialization. Once it passes,
    /// the work stops between transactions or at the next jump. A request waiting for the
    /// same trace being built for another gives up when its own time is up, without
    /// stopping that build.
    async fn handle_raw(&self, context: &RpcApiContext) -> Result<RpcOutput, RpcErr> {
        let started = Instant::now();
        let tracer = BlockTracer::from_config(&self.trace_config)?;
        let Some((block_number, block_hash, tx_index)) = context
            .storage
            .get_transaction_location_sync(self.tx_hash)
            .map_err(store_trace_error)?
        else {
            return Err(trace_error(ChainError::Custom(
                "Transaction not Found".to_string(),
            )));
        };
        let key = TxTraceCacheKey {
            block: block_hash,
            tx_hash: self.tx_hash,
            tracer: tracer.cache_spec(),
        };
        let cache = context.result_cache.clone();
        if let Some(trace) = cache.cached_transaction_trace(&key) {
            return Ok(RpcOutput::Raw(trace));
        }
        let reexec = self.trace_config.effective_reexec();
        let timeout = self.trace_config.effective_timeout();
        let deadline = deadline(started, timeout);
        // Box the inner trace future so `cache.transaction_trace` / `SingleFlight` does not
        // multiply this large debug state machine across its nested `async` frames.
        let build = Box::pin(trace_transaction(
            context.clone(),
            block_number,
            block_hash,
            tx_index as usize,
            tracer,
            reexec,
            deadline,
        ));
        cache
            .transaction_trace(
                key,
                deadline,
                || RpcErr::Internal(TRACING_TIMEOUT.to_string()),
                build,
            )
            .await
            .map(RpcOutput::Raw)
    }
}

/// Traces the transaction at `tx_index` of block `block_hash` with `tracer`, serialized, as
/// `debug_traceTransaction` answers, on the bounded RPC EVM pool and within `deadline`
/// (see [`TraceTransactionRequest::handle_raw`]).
async fn trace_transaction(
    context: RpcApiContext,
    block_number: BlockNumber,
    block_hash: BlockHash,
    tx_index: usize,
    tracer: BlockTracer,
    reexec: u32,
    deadline: Instant,
) -> Result<Bytes, RpcErr> {
    let Some(block) = context
        .storage
        .get_block_by_hash(block_hash)
        .await
        .map_err(store_trace_error)?
    else {
        ensure_history_retained(&context.storage, block_number).await?;
        return Err(trace_error(ChainError::Custom(
            "Block not Found".to_string(),
        )));
    };
    let remaining = || deadline.saturating_duration_since(Instant::now());
    let permit =
        acquire_rpc_evm_permit(RpcEvmClass::Heavy, Some(remaining()), TRACING_TIMEOUT).await?;
    let blockchain = context.blockchain.clone();
    let with_log = matches!(&tracer, BlockTracer::Call(config) if config.with_log);
    let (parents, log_index_base) = tokio::time::timeout(remaining(), async {
        let parents = blockchain
            .trace_parents(block.header.parent_hash, reexec)
            .await?;
        let log_index_base = blockchain
            .log_index_base(block_hash, tx_index, with_log)
            .await?;
        Ok::<_, ChainError>((parents, log_index_base))
    })
    .await
    .map_err(|_| RpcErr::Internal(TRACING_TIMEOUT.to_string()))?
    .map_err(trace_error)?;
    spawn_rpc_evm_blocking_with_timeout(permit, remaining(), TRACING_TIMEOUT, move |cancelled| {
        // The transactions after the traced one are never run, so their senders are
        // not needed.
        recover_transaction_senders(
            parents
                .blocks_to_replay()
                .iter()
                .map(|parent| parent.body.transactions.as_slice())
                .chain(std::iter::once(transactions_up_to(&block, tx_index))),
        );
        let mut json = match tracer {
            BlockTracer::Call(config) => serialize_call_trace(
                blockchain
                    .trace_transaction_calls_with_cancel(
                        &block,
                        tx_index,
                        parents,
                        config.only_top_call,
                        config.with_log,
                        log_index_base,
                        &cancelled,
                    )
                    .map_err(trace_error)?,
            )?,
            BlockTracer::Prestate(config) => serialize_prestate_trace(
                &blockchain
                    .trace_transaction_prestate_with_cancel(
                        &block,
                        tx_index,
                        parents,
                        config.diff_mode,
                        config.include_empty,
                        &cancelled,
                    )
                    .map_err(trace_error)?,
            )?,
            BlockTracer::Opcode(cfg) => {
                let emit = struct_logger_emit(&cfg);
                let result = blockchain
                    .trace_transaction_opcodes_with_cancel(
                        &block, tx_index, parents, cfg, &cancelled,
                    )
                    .map_err(trace_error)?;
                serialize_opcode_trace(&result, emit)?
            }
        };
        // Kept by the trace cache, which charges it by its length.
        json.shrink_to_fit();
        Ok(Bytes::from(json))
    })
    .await
}

impl RpcHandler for TraceBlockByNumberRequest {
    fn parse(params: &Option<Vec<Box<RawValue>>>) -> Result<Self, RpcErr> {
        let params = params
            .as_ref()
            .ok_or(RpcErr::BadParams("No params provided".to_owned()))?;
        if params.len() != 1 && params.len() != 2 {
            return Err(RpcErr::BadParams("Expected 1 or 2 params".to_owned()));
        };
        let mut trace_config: TraceConfig = if params.len() == 2 {
            serde_json::from_str(params[1].get())?
        } else {
            TraceConfig::default()
        };
        trace_config.validate_and_clamp()?;

        let block = BlockIdentifier::parse_param(&params[0], 0)?;

        Ok(TraceBlockByNumberRequest {
            block,
            trace_config,
        })
    }

    async fn handle(&self, context: RpcApiContext) -> Result<Value, RpcErr> {
        let trace = self.handle_typed(&context).await?;
        serde_json::to_value(trace).map_err(|error| RpcErr::Internal(error.to_string()))
    }
}

impl TypedRpcHandler for TraceBlockByNumberRequest {
    type Output = BlockTraceOutput;

    async fn handle_typed(&self, context: &RpcApiContext) -> Result<BlockTraceOutput, RpcErr> {
        let block = self.block_to_trace(context).await?;
        trace_block_now(block, &self.trace_config, context.clone()).await
    }
}

impl RawRpcHandler for TraceBlockByNumberRequest {
    async fn handle_raw(&self, context: &RpcApiContext) -> Result<RpcOutput, RpcErr> {
        let started = Instant::now();
        let block_number = self
            .block
            .resolve_block_number(&context.storage)
            .await?
            .ok_or(RpcErr::Internal("Block not Found".to_string()))?;
        let block_hash = context
            .storage
            .get_canonical_block_hash_sync(block_number)?
            .ok_or(RpcErr::Internal("Block not Found".to_string()))?;
        cached_block_trace(block_hash, &self.trace_config, context.clone(), started).await
    }
}

impl TraceBlockByNumberRequest {
    async fn block_to_trace(&self, context: &RpcApiContext) -> Result<Block, RpcErr> {
        let block_number = self
            .block
            .resolve_block_number(&context.storage)
            .await?
            .ok_or(RpcErr::Internal("Block not Found".to_string()))?;
        let Some(block) = context.storage.get_block_by_number(block_number).await? else {
            if context.storage.get_block_header(block_number)?.is_some() {
                ensure_history_retained(&context.storage, block_number).await?;
            }
            return Err(RpcErr::Internal("Block not Found".to_string()));
        };
        Ok(block)
    }
}

impl RpcHandler for TraceBlockByHashRequest {
    fn parse(params: &Option<Vec<Box<RawValue>>>) -> Result<Self, RpcErr> {
        let params = params
            .as_ref()
            .ok_or(RpcErr::BadParams("No params provided".to_owned()))?;
        if params.len() != 1 && params.len() != 2 {
            return Err(RpcErr::BadParams("Expected 1 or 2 params".to_owned()));
        };
        let mut trace_config: TraceConfig = if params.len() == 2 {
            serde_json::from_str(params[1].get())?
        } else {
            TraceConfig::default()
        };
        trace_config.validate_and_clamp()?;

        Ok(TraceBlockByHashRequest {
            block_hash: serde_json::from_str(params[0].get())?,
            trace_config,
        })
    }

    async fn handle(&self, context: RpcApiContext) -> Result<serde_json::Value, RpcErr> {
        let trace = self.handle_typed(&context).await?;
        serde_json::to_value(trace).map_err(|error| RpcErr::Internal(error.to_string()))
    }
}

impl TypedRpcHandler for TraceBlockByHashRequest {
    type Output = BlockTraceOutput;

    async fn handle_typed(&self, context: &RpcApiContext) -> Result<BlockTraceOutput, RpcErr> {
        let block = self.block_to_trace(context).await?;
        trace_block_now(block, &self.trace_config, context.clone()).await
    }
}

impl RawRpcHandler for TraceBlockByHashRequest {
    async fn handle_raw(&self, context: &RpcApiContext) -> Result<RpcOutput, RpcErr> {
        let started = Instant::now();
        cached_block_trace(
            self.block_hash,
            &self.trace_config,
            context.clone(),
            started,
        )
        .await
    }
}

impl TraceBlockByHashRequest {
    async fn block_to_trace(&self, context: &RpcApiContext) -> Result<Block, RpcErr> {
        let Some(block) = context.storage.get_block_by_hash(self.block_hash).await? else {
            if let Some(header) = context.storage.get_block_header_by_hash(self.block_hash)? {
                ensure_history_retained(&context.storage, header.number).await?;
            }
            return Err(RpcErr::Internal("Block not Found".to_string()));
        };
        Ok(block)
    }
}

/// The result of `debug_traceBlockByNumber` and `debug_traceBlockByHash`: one
/// `{txHash, result}` entry per transaction, `result` in the selected tracer's shape.
pub(crate) enum BlockTraceOutput {
    Call(BlockTrace<CallTraceFrame>),
    Prestate(Vec<(H256, PrestateResult)>),
    Opcode(Vec<(H256, OpcodeTraceResult)>, StructLoggerEmit),
}

impl BlockTraceOutput {
    /// Each transaction's `{txHash, result}` entry, in order.
    fn entries(&self) -> Vec<BlockTraceEntry<'_>> {
        match self {
            BlockTraceOutput::Call(trace) => trace.iter().map(BlockTraceEntry::Call).collect(),
            BlockTraceOutput::Prestate(traces) => traces
                .iter()
                .map(|(tx_hash, result)| BlockTraceEntry::Prestate(*tx_hash, result))
                .collect(),
            BlockTraceOutput::Opcode(traces, emit) => traces
                .iter()
                .map(|(tx_hash, result)| BlockTraceEntry::Opcode(*tx_hash, result, *emit))
                .collect(),
        }
    }
}

impl Serialize for BlockTraceOutput {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_seq(self.entries())
    }
}

/// One transaction's `{txHash, result}` entry in a [`BlockTraceOutput`].
enum BlockTraceEntry<'a> {
    Call(&'a BlockTraceComponent<CallTraceFrame>),
    Prestate(H256, &'a PrestateResult),
    Opcode(H256, &'a OpcodeTraceResult, StructLoggerEmit),
}

impl Serialize for BlockTraceEntry<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match *self {
            BlockTraceEntry::Call(component) => component.serialize(serializer),
            BlockTraceEntry::Prestate(tx_hash, PrestateResult::Prestate(trace)) => {
                BlockTraceComponent {
                    tx_hash,
                    result: trace,
                }
                .serialize(serializer)
            }
            BlockTraceEntry::Prestate(tx_hash, PrestateResult::Diff(diff)) => BlockTraceComponent {
                tx_hash,
                result: diff,
            }
            .serialize(serializer),
            BlockTraceEntry::Opcode(tx_hash, result, emit) => BlockTraceComponent {
                tx_hash,
                result: StructLoggerResult { result, emit },
            }
            .serialize(serializer),
        }
    }
}

/// `output` serialized, byte for byte as `serde_json::to_vec` serializes it, with each
/// transaction's entry serialized on the RPC build pool, in parallel for a block with
/// many, and the entries joined in a buffer allocated at the trace's exact length. Call
/// from a blocking context.
fn serialize_block_trace(output: &BlockTraceOutput) -> Result<Vec<u8>, RpcErr> {
    let entries = output.entries();
    let serialized = map_each_in_order(&entries, PARALLEL_BUILD_MIN_TXS, serde_json::to_vec)
        .into_iter()
        .collect::<Result<Vec<_>, _>>()
        .map_err(|error| RpcErr::Internal(error.to_string()))?;
    Ok(join_json_array(&serialized))
}

/// The tracer a block trace runs, with its configuration.
enum BlockTracer {
    Call(CallTracerConfig),
    Prestate(PrestateTracerConfig),
    Opcode(OpcodeTracerConfig),
}

impl BlockTracer {
    /// The tracer and every option of it that changes its output, for the trace cache.
    /// Each configuration is taken apart field by field, so an option added to one cannot
    /// be left out of the key unnoticed.
    fn cache_spec(&self) -> TracerCacheSpec {
        match self {
            BlockTracer::Call(CallTracerConfig {
                only_top_call,
                with_log,
            }) => TracerCacheSpec::Call {
                only_top_call: *only_top_call,
                with_log: *with_log,
            },
            BlockTracer::Prestate(PrestateTracerConfig {
                diff_mode,
                include_empty,
            }) => TracerCacheSpec::Prestate {
                diff_mode: *diff_mode,
                include_empty: *include_empty,
            },
            BlockTracer::Opcode(OpcodeTracerConfig {
                disable_stack,
                enable_memory,
                disable_storage,
                enable_return_data,
                limit,
            }) => TracerCacheSpec::Opcode {
                disable_stack: *disable_stack,
                enable_memory: *enable_memory,
                disable_storage: *disable_storage,
                enable_return_data: *enable_return_data,
                limit: *limit,
            },
        }
    }

    /// The tracer `trace_config` selects, rejecting a configuration it cannot take.
    fn from_config(trace_config: &TraceConfig) -> Result<Self, RpcErr> {
        Ok(match trace_config.tracer {
            TracerType::CallTracer => BlockTracer::Call(match &trace_config.tracer_config {
                Some(value) => serde_json::from_value(value.clone())?,
                None => CallTracerConfig::default(),
            }),
            TracerType::PrestateTracer => {
                let config: PrestateTracerConfig = match &trace_config.tracer_config {
                    Some(value) => serde_json::from_value(value.clone())?,
                    None => PrestateTracerConfig::default(),
                };
                config.validate()?;
                BlockTracer::Prestate(config)
            }
            TracerType::OpcodeTracer => BlockTracer::Opcode(
                trace_config
                    .tracer_config
                    .as_ref()
                    .map(|value| serde_json::from_value(value.clone()))
                    .transpose()?
                    .unwrap_or_default(),
            ),
        })
    }
}

/// The time a request started at `started` with `timeout` has, kept within reach when the
/// timeout is so long that adding it would overflow.
fn deadline(started: Instant, timeout: Duration) -> Instant {
    const FAR: Duration = Duration::from_secs(365 * 24 * 60 * 60);
    started
        .checked_add(timeout)
        .unwrap_or_else(|| started + FAR)
}

/// [`trace_block`] of `block` with the tracer and limits `trace_config` sets, its timeout
/// counted from now.
async fn trace_block_now(
    block: Block,
    trace_config: &TraceConfig,
    context: RpcApiContext,
) -> Result<BlockTraceOutput, RpcErr> {
    let started = Instant::now();
    let reexec = trace_config.effective_reexec();
    let timeout = trace_config.effective_timeout();
    let tracer = BlockTracer::from_config(trace_config)?;
    trace_block(
        block,
        tracer,
        reexec,
        deadline(started, timeout),
        context,
        Ok,
    )
    .await
}

/// The serialized trace of block `block_hash` with the tracer `trace_config` sets, as
/// `debug_traceBlockByNumber` and `debug_traceBlockByHash` answer, from the trace cache
/// or traced afresh, and kept there then (see [`crate::cache`]).
///
/// The request's timeout counts from `started`. A request waiting for the same trace being
/// built for another gives up when its own time is up, without stopping that build; a
/// request that builds the trace is held to its time inside the build, which then stops.
async fn cached_block_trace(
    block_hash: BlockHash,
    trace_config: &TraceConfig,
    context: RpcApiContext,
    started: Instant,
) -> Result<RpcOutput, RpcErr> {
    let tracer = BlockTracer::from_config(trace_config)?;
    let key = TraceCacheKey {
        block: block_hash,
        tracer: tracer.cache_spec(),
    };
    let cache = context.result_cache.clone();
    if let Some(trace) = cache.cached_trace(&key) {
        return Ok(RpcOutput::Raw(trace));
    }
    let reexec = trace_config.effective_reexec();
    let timeout = trace_config.effective_timeout();
    let deadline = deadline(started, timeout);
    // Box the inner trace future so `cache.block_trace` / `SingleFlight` does not multiply
    // this large debug state machine across its nested `async` frames (avoiding 2 MiB debug
    // stack overflow on ARM test runners).
    let build = Box::pin(async {
        let Some(block) = context.storage.get_block_by_hash(block_hash).await? else {
            if let Some(header) = context.storage.get_block_header_by_hash(block_hash)? {
                ensure_history_retained(&context.storage, header.number).await?;
            }
            return Err(RpcErr::Internal("Block not Found".to_string()));
        };
        trace_block(block, tracer, reexec, deadline, context.clone(), |output| {
            serialize_block_trace(&output).map(Bytes::from)
        })
        .await
    });
    cache
        .block_trace(
            key,
            deadline,
            || RpcErr::Internal(TRACING_TIMEOUT.to_string()),
            build,
        )
        .await
        .map(RpcOutput::Raw)
}

/// Recovers the senders and hashes of the transactions of `blocks` on the RPC build pool,
/// in parallel for blocks with many. The trace then finds them known: left to it, it would
/// recover them on the pool block execution relies on.
fn recover_senders<'a>(blocks: impl Iterator<Item = &'a Block>) {
    recover_transaction_senders(blocks.map(|block| block.body.transactions.as_slice()));
}

/// The transactions of `block` up to and including the one at `tx_index`, the ones a trace
/// of that transaction runs; all of them for an index past the last, whose trace then
/// reports it.
fn transactions_up_to(block: &Block, tx_index: usize) -> &[Transaction] {
    let transactions = block.body.transactions.as_slice();
    transactions.get(..=tx_index).unwrap_or(transactions)
}

/// [`recover_senders`] for each of `groups` of transactions.
fn recover_transaction_senders<'a>(groups: impl Iterator<Item = &'a [Transaction]>) {
    for transactions in groups {
        if transactions.len() < PARALLEL_BUILD_MIN_TXS {
            continue;
        }
        map_each_in_order(transactions, PARALLEL_BUILD_MIN_TXS, |transaction| {
            // A sender that cannot be recovered is reported by the trace, which tries again.
            let _ = transaction.sender(&NativeCrypto);
            transaction.hash(&NativeCrypto);
        });
    }
}

/// Traces every transaction in `block` with `tracer`, one `{txHash, result}` entry per
/// transaction as `debug_traceBlockByNumber` and `debug_traceBlockByHash` answer, and
/// hands the result to `finish`.
///
/// The work runs on the bounded RPC EVM pool, `finish` included, so a caller that
/// serializes there keeps the whole trace off the async workers. One deadline bounds the
/// wait for an execution slot, the re-execution of at most `reexec` ancestors whose state
/// is not stored, the trace and `finish`; when it passes, the trace gives up between
/// transactions or at its next jump.
async fn trace_block<T: Send + 'static>(
    block: Block,
    tracer: BlockTracer,
    reexec: u32,
    deadline: Instant,
    context: RpcApiContext,
    finish: impl FnOnce(BlockTraceOutput) -> Result<T, RpcErr> + Send + 'static,
) -> Result<T, RpcErr> {
    let remaining = || deadline.saturating_duration_since(Instant::now());
    let permit =
        acquire_rpc_evm_permit(RpcEvmClass::Heavy, Some(remaining()), TRACING_TIMEOUT).await?;
    let parents = tokio::time::timeout(
        remaining(),
        context
            .blockchain
            .trace_parents(block.header.parent_hash, reexec),
    )
    .await
    .map_err(|_| RpcErr::Internal(TRACING_TIMEOUT.to_string()))?
    .map_err(trace_error)?;
    let blockchain = context.blockchain.clone();
    spawn_rpc_evm_blocking_with_timeout(permit, remaining(), TRACING_TIMEOUT, move |cancelled| {
        recover_senders(
            parents
                .blocks_to_replay()
                .iter()
                .chain(std::iter::once(&block)),
        );
        let output = match tracer {
            BlockTracer::Call(config) => {
                let call_traces = blockchain
                    .trace_block_calls_with_cancel(
                        &block,
                        parents,
                        config.only_top_call,
                        config.with_log,
                        &cancelled,
                    )
                    .map_err(trace_error)?;
                // A transaction's callTracer result is its top call frame alone.
                let block_trace: BlockTrace<CallTraceFrame> = call_traces
                    .into_iter()
                    .map(|(hash, trace)| {
                        let frame = trace
                            .into_iter()
                            .next()
                            .ok_or_else(|| RpcErr::Internal("Empty call trace".to_string()))?;
                        Ok((hash, frame).into())
                    })
                    .collect::<Result<_, RpcErr>>()?;
                BlockTraceOutput::Call(block_trace)
            }
            // Each result is already the variant (Prestate or Diff) `diffMode` asks for.
            BlockTracer::Prestate(config) => BlockTraceOutput::Prestate(
                blockchain
                    .trace_block_prestate_with_cancel(
                        &block,
                        parents,
                        config.diff_mode,
                        config.include_empty,
                        &cancelled,
                    )
                    .map_err(trace_error)?,
            ),
            BlockTracer::Opcode(cfg) => {
                let emit = StructLoggerEmit {
                    mem_size: cfg.enable_memory,
                    return_data: cfg.enable_return_data,
                    refund: false,
                };
                let opcode_traces = blockchain
                    .trace_block_opcodes_with_cancel(&block, parents, cfg, &cancelled)
                    .map_err(trace_error)?;
                BlockTraceOutput::Opcode(opcode_traces, emit)
            }
        };
        finish(output)
    })
    .await
}

fn trace_error(error: ChainError) -> RpcErr {
    RpcErr::Internal(error.to_string())
}

/// [`trace_error`] for a store read the blockchain layer would have made.
fn store_trace_error(error: StoreError) -> RpcErr {
    trace_error(error.into())
}

/// What a structLogger-shaped opcode trace written with `cfg` holds besides its steps.
fn struct_logger_emit(cfg: &OpcodeTracerConfig) -> StructLoggerEmit {
    StructLoggerEmit {
        mem_size: cfg.enable_memory,
        return_data: cfg.enable_return_data,
        refund: false,
    }
}

/// `value` serialized, as `serde_json::to_vec` serializes it.
fn trace_json<T: Serialize + ?Sized>(value: &T) -> Result<Vec<u8>, RpcErr> {
    serde_json::to_vec(value).map_err(|error| RpcErr::Internal(error.to_string()))
}

/// One transaction's or call's callTracer result, its top call frame alone, serialized.
fn serialize_call_trace(trace: CallTrace) -> Result<Vec<u8>, RpcErr> {
    let top_frame = trace
        .into_iter()
        .next()
        .ok_or_else(|| RpcErr::Internal("Empty call trace".to_string()))?;
    trace_json(&top_frame)
}

/// One transaction's or call's prestateTracer result, in the shape `diffMode` selected,
/// serialized.
fn serialize_prestate_trace(result: &PrestateResult) -> Result<Vec<u8>, RpcErr> {
    match result {
        PrestateResult::Prestate(trace) => trace_json(trace),
        PrestateResult::Diff(diff) => trace_json(diff),
    }
}

/// One transaction's or call's opcode trace in the structLogger shape, serialized.
fn serialize_opcode_trace(
    result: &OpcodeTraceResult,
    emit: StructLoggerEmit,
) -> Result<Vec<u8>, RpcErr> {
    trace_json(&StructLoggerResult { result, emit })
}

/// `debug_traceCall`'s override sets as [`TraceCallOverrides`] for a call against
/// `header`, `Default` (no overrides) when neither set changes anything.
///
/// The State Override Set is converted once here (it hashes every override code blob),
/// and the Block Override Set is baked into a synthetic header. The database is still
/// built from the real header inside the blockchain layer, so `state_root` and block-hash
/// ancestor walks resolve against actual chain state.
fn trace_call_overrides(
    state_overrides: Option<StateOverrideSet>,
    block_overrides: Option<&BlockOverrideSet>,
    header: &BlockHeader,
    chain_config: &ChainConfig,
    blockchain: &Blockchain,
) -> Result<TraceCallOverrides, RpcErr> {
    let state_overrides = state_overrides.filter(|set| !set.is_empty());
    let block_overrides = block_overrides.filter(|set| !set.is_empty());
    if state_overrides.is_none() && block_overrides.is_none() {
        return Ok(TraceCallOverrides::default());
    }
    let effective_header = block_overrides
        .map(|set| set.apply_to(header.clone(), chain_config))
        .transpose()?;
    // Validated against the header the traced call will execute under, since a `time`
    // override can cross a fork boundary and change which addresses are precompiles.
    let fork_header = effective_header.as_ref().unwrap_or(header);
    let state = std::sync::Arc::new(match state_overrides {
        Some(set) => set.into_overrides(
            chain_config.fork_for_header(fork_header),
            blockchain.vm_type()?,
        )?,
        None => Default::default(),
    });
    Ok(TraceCallOverrides {
        state,
        effective_header,
    })
}

impl TraceCallRequest {
    /// Convert the request's override sets into [`TraceCallOverrides`].
    ///
    /// The State Override Set is converted once here (it hashes every override code
    /// blob), and the Block Override Set is baked into a synthetic header. The database
    /// is still built from the real header inside the blockchain layer, so `state_root`
    /// and block-hash ancestor walks resolve against actual chain state.
    async fn build_overrides(
        &self,
        context: &RpcApiContext,
        block: &ethrex_common::types::Block,
    ) -> Result<TraceCallOverrides, RpcErr> {
        trace_call_overrides(
            self.trace_config.state_overrides.clone(),
            self.trace_config.block_overrides.as_ref(),
            &block.header,
            &context.storage.get_chain_config(),
            &context.blockchain,
        )
    }

    /// Rejects a `txIndex` the block has no transaction at, the sole exception being index
    /// 0 on an empty block, so the call is never traced against a bogus state (all
    /// transactions applied but withdrawals skipped).
    fn check_tx_index(tx_index: Option<usize>, block: &Block) -> Result<(), RpcErr> {
        if let Some(i) = tx_index {
            let tx_count = block.body.transactions.len();
            if i >= tx_count && !(i == 0 && tx_count == 0) {
                return Err(RpcErr::ServerError(format!(
                    "txIndex {i} out of range for block with {tx_count} transactions"
                )));
            }
        }
        Ok(())
    }
}

impl RawRpcHandler for TraceCallRequest {
    /// [`RpcHandler::handle`]'s trace, run on the bounded RPC EVM pool under one deadline
    /// counted from the request's arrival.
    ///
    /// A call on top of a block whose state is stored (no `txIndex`) reads that state as it
    /// is, through the view its other readers share, without reading the block's body: it
    /// is admitted as light work, like `eth_call`. Any other call re-executes blocks and is
    /// admitted as heavy work; the deadline then also bounds that re-execution, which stops
    /// between transactions once it passes.
    async fn handle_raw(&self, context: &RpcApiContext) -> Result<RpcOutput, RpcErr> {
        let started = Instant::now();
        let storage = &context.storage;
        let not_found = || RpcErr::Internal("Block not Found".to_string());
        let tx_index = self.trace_config.tx_index.map(|i| i as usize);
        let reads_state_only = tx_index.is_none();
        let (_block_number, block_hash, header) = if self.block == BlockTag::Latest {
            // The head, whose header is in memory.
            let latest = storage.try_get_latest_block_header()?;
            (latest.number, latest.hash(), (*latest).clone())
        } else {
            let header = match &self.block {
                BlockIdentifierOrHash::Identifier(id) if !reads_state_only => {
                    match id.resolve_block_number(storage).await? {
                        Some(block_number) => storage.get_block_header(block_number)?,
                        None => None,
                    }
                }
                block => block.resolve_block_header(storage).await?,
            }
            .ok_or_else(not_found)?;
            (header.number, header.hash(), header)
        };
        let on_stored_state = reads_state_only
            && (storage
                .has_state_root_memoized(header.state_root)
                .map_err(store_trace_error)?
                || storage
                    .has_historical_state_at(header.number, header.state_root)
                    .map_err(store_trace_error)?);
        let block = if on_stored_state {
            None
        } else {
            let Some(body) = storage.get_block_body_by_hash(block_hash).await? else {
                ensure_history_retained(storage, header.number).await?;
                return Err(not_found());
            };
            let block = Block::new(header.clone(), body);
            Self::check_tx_index(tx_index, &block)?;
            Some(block)
        };
        let tracer = BlockTracer::from_config(&self.trace_config.base)?;
        let reexec = self.trace_config.base.effective_reexec();
        let timeout = self.trace_config.base.effective_timeout();
        let deadline = deadline(started, timeout);
        let remaining = || deadline.saturating_duration_since(Instant::now());
        let class = if on_stored_state {
            RpcEvmClass::Light
        } else {
            RpcEvmClass::Heavy
        };
        let permit = acquire_rpc_evm_permit(class, Some(remaining()), TRACING_TIMEOUT).await?;
        let blockchain = context.blockchain.clone();
        let mut transaction = self.transaction.clone();
        let with_log = matches!(&tracer, BlockTracer::Call(config) if config.with_log);
        let (state, log_index_base) = match block {
            // The nonce, when missing, is read from this same state by the trace itself.
            None => (TraceCallState::Stored(header), 0),
            Some(block) => tokio::time::timeout(remaining(), async {
                // A missing nonce comes from the resolved block's committed state when
                // available (keyed by `block_hash`, never re-resolving `block_number` against
                // a concurrent FCU); when the block's state is not stored (the replay case),
                // leave nonce unset instead of failing before replay.
                if transaction.nonce.is_none() {
                    transaction.nonce = match storage
                        .state_view_at(block.header.number, block.header.state_root)?
                    {
                        Some(state) => Some(
                            state
                                .account_info(transaction.from)?
                                .map_or(0, |account| account.nonce),
                        ),
                        None => {
                            match storage.get_account_info_by_hash(block_hash, transaction.from) {
                                Ok(info) => info.map(|i| i.nonce),
                                Err(StoreError::StateUnavailable(_)) => None,
                                Err(err) => return Err(err.into()),
                            }
                        }
                    };
                }
                let parents = blockchain
                    .trace_parents(block.header.parent_hash, reexec)
                    .await
                    .map_err(trace_error)?;
                // Logs of the transactions re-executed before the call; on top of the
                // block none are, and the index starts at 0.
                let log_index_base = blockchain
                    .log_index_base(block_hash, tx_index.unwrap_or(0), with_log)
                    .await
                    .map_err(trace_error)?;
                let state = TraceCallState::Replayed {
                    block: Box::new(block),
                    tx_index,
                    parents,
                };
                Ok::<_, RpcErr>((state, log_index_base))
            })
            .await
            .map_err(|_| RpcErr::Internal(TRACING_TIMEOUT.to_string()))??,
        };
        let chain_config = storage.get_chain_config();
        let rpc_gas_cap = context.rpc_gas_cap;
        let state_overrides = self.trace_config.state_overrides.clone();
        let block_overrides = self.trace_config.block_overrides.clone();
        spawn_rpc_evm_blocking_with_timeout(
            permit,
            remaining(),
            TRACING_TIMEOUT,
            move |cancelled| {
                if let TraceCallState::Replayed { block, parents, .. } = &state {
                    recover_senders(
                        parents
                            .blocks_to_replay()
                            .iter()
                            .chain(std::iter::once(block.as_ref())),
                    );
                }
                // The header of the block the call runs on top of, held by the state.
                let base_header = state.header();
                let overrides = trace_call_overrides(
                    state_overrides,
                    block_overrides.as_ref(),
                    base_header,
                    &chain_config,
                    &blockchain,
                )?;
                // Bounded by the node's RPC gas cap, whatever the request asks for. The header
                // the call runs against decides the fork, and with it the default allowance.
                let env_header = overrides.effective_header.as_ref().unwrap_or(base_header);
                transaction.gas = Some(simulation_gas_limit(
                    transaction.gas,
                    env_header,
                    chain_config.fork_for_header(env_header),
                    rpc_gas_cap,
                ));
                let json = match tracer {
                    BlockTracer::Call(config) => serialize_call_trace(
                        blockchain
                            .trace_call_calls_with_cancel(
                                state,
                                transaction,
                                config.only_top_call,
                                config.with_log,
                                log_index_base,
                                overrides,
                                &cancelled,
                            )
                            .map_err(trace_error)?,
                    )?,
                    BlockTracer::Prestate(config) => serialize_prestate_trace(
                        &blockchain
                            .trace_call_prestate_with_cancel(
                                state,
                                transaction,
                                config.diff_mode,
                                config.include_empty,
                                overrides,
                                &cancelled,
                            )
                            .map_err(trace_error)?,
                    )?,
                    BlockTracer::Opcode(cfg) => {
                        let emit = struct_logger_emit(&cfg);
                        let result = blockchain
                            .trace_call_opcodes_with_cancel(
                                state,
                                transaction,
                                cfg,
                                overrides,
                                &cancelled,
                            )
                            .map_err(trace_error)?;
                        serialize_opcode_trace(&result, emit)?
                    }
                };
                Ok(RpcOutput::Raw(Bytes::from(json)))
            },
        )
        .await
    }
}

impl RpcHandler for TraceCallRequest {
    fn parse(params: &Option<Vec<Box<RawValue>>>) -> Result<Self, RpcErr> {
        let params = params
            .as_ref()
            .ok_or(RpcErr::BadParams("No params provided".to_owned()))?;
        if params.is_empty() || params.len() > 5 {
            return Err(RpcErr::BadParams("Expected 1 to 5 params".to_owned()));
        }

        let transaction = serde_json::from_str(params[0].get())?;

        // Block and traceConfig are optional: a JSON `null` is treated the same as an
        // omitted argument, matching geth (which accepts `traceCall(call, null, {...})`).
        // Block defaults to `latest` when absent.
        let block = match params.get(1) {
            Some(value) if value.get() != "null" => BlockIdentifierOrHash::parse_param(value, 1)?,
            _ => BlockIdentifierOrHash::Identifier(BlockIdentifier::default()),
        };

        let mut trace_config: TraceCallConfig = match params.get(2) {
            Some(value) if value.get() != "null" => serde_json::from_str(value.get())?,
            _ => TraceCallConfig::default(),
        };
        trace_config.base.validate_and_clamp()?;

        // Positional params 4 and 5 are an ethrex extension kept for backwards
        // compatibility. The geth-shaped nested fields win when both are present.
        if trace_config.state_overrides.is_none()
            && let Some(value) = params.get(3).filter(|v| v.get() != "null")
        {
            trace_config.state_overrides = Some(serde_json::from_str(value.get())?);
        }
        if trace_config.block_overrides.is_none()
            && let Some(value) = params.get(4).filter(|v| v.get() != "null")
        {
            trace_config.block_overrides = Some(serde_json::from_str(value.get())?);
        }

        Ok(TraceCallRequest {
            transaction,
            block,
            trace_config,
        })
    }

    async fn handle(
        &self,
        context: crate::rpc::RpcApiContext,
    ) -> Result<serde_json::Value, crate::utils::RpcErr> {
        let reads_state_only = self.trace_config.tx_index.is_none();
        let header = match &self.block {
            BlockIdentifierOrHash::Identifier(id) if !reads_state_only => {
                match id.resolve_block_number(&context.storage).await? {
                    Some(block_number) => context.storage.get_block_header(block_number)?,
                    None => None,
                }
            }
            block => block.resolve_block_header(&context.storage).await?,
        }
        .ok_or(RpcErr::Internal("Block not Found".to_string()))?;
        let block_number = header.number;
        let block = match context.storage.get_block_by_hash(header.hash()).await? {
            Some(block) => block,
            None if reads_state_only
                && context
                    .storage
                    .has_historical_state_at(block_number, header.state_root)? =>
            {
                Block::new(header, BlockBody::default())
            }
            None => {
                ensure_history_retained(&context.storage, block_number).await?;
                return Err(RpcErr::Internal("Block not Found".to_string()));
            }
        };

        // `None` traces on top of the full block (geth's default); `Some(i)` runs the
        // call against the state just before the block's transaction `i`.
        let tx_index = self.trace_config.tx_index.map(|i| i as usize);
        // Match geth: `txIndex` must be < tx count, the sole exception being index 0 on
        // an empty block. Reject otherwise so we don't silently trace against a bogus
        // state (all txs applied but withdrawals skipped).
        if let Some(i) = tx_index {
            let tx_count = block.body.transactions.len();
            if i >= tx_count && !(i == 0 && tx_count == 0) {
                return Err(RpcErr::ServerError(format!(
                    "txIndex {i} out of range for block with {tx_count} transactions"
                )));
            }
        }
        let reexec = self.trace_config.base.effective_reexec();
        let timeout = self.trace_config.base.effective_timeout();

        // geth's two override sets. Built once here and handed to whichever tracer runs;
        // `Default` (no overrides) keeps the common path free of the extra storage reads.
        let overrides = self.build_overrides(&context, &block).await?;

        // Fill the nonce from account state when the caller omits it, matching geth's
        // `ToMessage` (`args.Nonce = db.GetNonce(from)`) and `eth_estimateGas`. Without this
        // the VM's nonce check compares the account's real nonce against a default of 0 and
        // rejects the call.
        let mut transaction = match self.transaction.nonce {
            Some(_) => self.transaction.clone(),
            None => {
                let nonce = match context
                    .storage
                    .state_view_at(block.header.number, block.header.state_root)?
                {
                    Some(state) => Some(
                        state
                            .account_info(self.transaction.from)?
                            .map_or(0, |account| account.nonce),
                    ),
                    None => match context
                        .storage
                        .get_account_info_by_hash(block.hash(), self.transaction.from)
                    {
                        Ok(info) => info.map(|i| i.nonce),
                        Err(StoreError::StateUnavailable(_)) => None,
                        Err(err) => return Err(err.into()),
                    },
                };
                let mut transaction = self.transaction.clone();
                transaction.nonce = nonce;
                transaction
            }
        };
        // Bounded by the node's RPC gas cap, whatever the request asks for. The header the
        // call runs against decides the fork, and with it the default allowance.
        {
            let env_header = overrides.effective_header.as_ref().unwrap_or(&block.header);
            let fork = context
                .storage
                .get_chain_config()
                .fork_for_header(env_header);
            transaction.gas = Some(simulation_gas_limit(
                transaction.gas,
                env_header,
                fork,
                context.rpc_gas_cap,
            ));
        }

        match self.trace_config.base.tracer {
            TracerType::CallTracer => {
                // Parse tracer config now that we know the type
                let config = if let Some(value) = &self.trace_config.base.tracer_config {
                    serde_json::from_value(value.clone())?
                } else {
                    CallTracerConfig::default()
                };
                let call_trace = context
                    .blockchain
                    .trace_call_calls(
                        block,
                        tx_index,
                        transaction.clone(),
                        reexec,
                        timeout,
                        config.only_top_call,
                        config.with_log,
                        overrides,
                    )
                    .await
                    .map_err(|err| RpcErr::Internal(err.to_string()))?;
                // Geth returns a single CallTraceFrame object, not an array.
                let top_frame = call_trace
                    .into_iter()
                    .next()
                    .ok_or(RpcErr::Internal("Empty call trace".to_string()))?;
                serde_json::to_value(top_frame).map_err(|error| RpcErr::Internal(error.to_string()))
            }
            TracerType::PrestateTracer => {
                let config: PrestateTracerConfig =
                    if let Some(value) = &self.trace_config.base.tracer_config {
                        serde_json::from_value(value.clone())?
                    } else {
                        PrestateTracerConfig::default()
                    };
                config.validate()?;
                let result = context
                    .blockchain
                    .trace_call_prestate(
                        block,
                        tx_index,
                        transaction.clone(),
                        reexec,
                        timeout,
                        config.diff_mode,
                        config.include_empty,
                        overrides,
                    )
                    .await
                    .map_err(|err| RpcErr::Internal(err.to_string()))?;
                match result {
                    PrestateResult::Prestate(trace) => serde_json::to_value(trace)
                        .map_err(|error| RpcErr::Internal(error.to_string())),
                    PrestateResult::Diff(diff) => serde_json::to_value(diff)
                        .map_err(|error| RpcErr::Internal(error.to_string())),
                }
            }
            TracerType::OpcodeTracer => {
                let cfg: OpcodeTracerConfig = self
                    .trace_config
                    .base
                    .tracer_config
                    .as_ref()
                    .map(|v| serde_json::from_value(v.clone()))
                    .transpose()?
                    .unwrap_or_default();
                let emit = StructLoggerEmit {
                    mem_size: cfg.enable_memory,
                    return_data: cfg.enable_return_data,
                    refund: false,
                };
                let result = context
                    .blockchain
                    .trace_call_opcodes(
                        block,
                        tx_index,
                        transaction.clone(),
                        reexec,
                        timeout,
                        cfg,
                        overrides,
                    )
                    .await
                    .map_err(|err| RpcErr::Internal(err.to_string()))?;
                // `debug_traceCall` returns the geth-RPC structLogger shape.
                serde_json::to_value(StructLoggerResult {
                    result: &result,
                    emit,
                })
                .map_err(|error| RpcErr::Internal(error.to_string()))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;
    use crate::rpc::{dispatch_public_request, map_http_requests};
    use crate::test_utils::{TEST_GENESIS, context_without_p2p};
    use crate::utils::RpcRequest;
    use bytes::Bytes;
    use ethrex_common::{
        Address, U256,
        types::{
            BlockBody, BlockHeader, EIP1559Transaction, Genesis, GenesisAccount, Transaction,
            TxKind,
        },
    };
    use ethrex_crypto::{Crypto, NativeCrypto};
    use ethrex_storage::{EngineType, Store};
    use secp256k1::SecretKey;
    use serde_json::json;

    const CHAIN_ID: u64 = 9;
    /// With 64 bytes of calldata `SSTORE(calldata[0..32], calldata[32..64])`, otherwise
    /// returns `SLOAD(calldata[0..32])`; holds slot 1.
    const SLOTS: Address = Address::repeat_byte(0xc1);
    /// `SSTORE(0, 1)`, then `REVERT`.
    const REVERTER: Address = Address::repeat_byte(0xc3);
    /// `JUMPDEST; PUSH1 0; JUMP`, forever.
    const LOOP: Address = Address::repeat_byte(0xc5);

    fn secret() -> SecretKey {
        SecretKey::from_byte_array(&[0x11; 32]).unwrap()
    }

    fn sender() -> Address {
        let public = secp256k1::PublicKey::from_secret_key(secp256k1::SECP256K1, &secret())
            .serialize_uncompressed();
        Address::from_slice(&NativeCrypto.keccak256(&public[1..])[12..])
    }

    fn signed(nonce: u64, to: TxKind, value: u64, data: Vec<u8>, gas: u64) -> Transaction {
        let mut tx = EIP1559Transaction {
            chain_id: CHAIN_ID,
            nonce,
            max_priority_fee_per_gas: U256::from(1u64),
            max_fee_per_gas: U256::from(1_000_000_000u64),
            gas_limit: gas,
            to,
            value: U256::from(value),
            data: Bytes::from(data),
            ..Default::default()
        };
        let (payload, _) = Transaction::EIP1559Transaction(tx.clone())
            .signing_payload()
            .unwrap()
            .unwrap();
        let message = secp256k1::Message::from_digest(NativeCrypto.keccak256(&payload));
        let (recovery_id, signature) = secp256k1::SECP256K1
            .sign_ecdsa_recoverable(&message, &secret())
            .serialize_compact();
        tx.signature_r = U256::from_big_endian(&signature[..32]);
        tx.signature_s = U256::from_big_endian(&signature[32..]);
        tx.signature_y_parity = U256::from(u8::from(i32::from(recovery_id) != 0));
        Transaction::EIP1559Transaction(tx)
    }

    fn word(n: u64) -> [u8; 32] {
        H256::from_low_u64_be(n).0
    }

    fn contract(code: &str, storage: &[(u64, u64)]) -> GenesisAccount {
        GenesisAccount {
            code: Bytes::from(hex::decode(code).unwrap()),
            storage: storage
                .iter()
                .map(|(key, value)| (U256::from(*key), U256::from(*value)))
                .collect(),
            balance: U256::zero(),
            nonce: 1,
        }
    }

    /// Adds `transactions` as the canonical block after `parent`, its state not stored.
    async fn add_block(
        store: &Store,
        parent: &BlockHeader,
        transactions: Vec<Transaction>,
    ) -> BlockHeader {
        let header = BlockHeader {
            parent_hash: parent.hash(),
            number: parent.number + 1,
            // A root the store does not hold: tracing a child re-executes this block.
            state_root: H256::repeat_byte(0x77),
            timestamp: parent.timestamp + 12,
            gas_limit: 30_000_000,
            base_fee_per_gas: Some(7),
            coinbase: Address::repeat_byte(0xcb),
            parent_beacon_block_root: Some(H256::repeat_byte(0x99)),
            excess_blob_gas: Some(0),
            blob_gas_used: Some(0),
            ..Default::default()
        };
        let block = Block::new(
            header.clone(),
            BlockBody {
                transactions,
                ..Default::default()
            },
        );
        let hash = block.hash();
        store.add_block(block).await.unwrap();
        store
            .forkchoice_update(vec![], header.number, hash, None, None)
            .await
            .unwrap();
        header
    }

    /// [`store_with_loop_gas`] with a loop long enough for the deadline checks. A request
    /// whose time is already up only fails if its trace is still running when the timer
    /// fires, up to a couple of milliseconds later, so the loop has to outlast that in an
    /// optimized build too.
    async fn store() -> (Store, BlockHeader) {
        store_with_loop_gas(16_000_000).await
    }

    /// A store whose block 1 transfers, writes, reads, reverts and creates, and whose
    /// block 2 is one transaction that loops until its `loop_gas` runs out.
    async fn store_with_loop_gas(loop_gas: u64) -> (Store, BlockHeader) {
        let mut genesis: Genesis = serde_json::from_str(TEST_GENESIS).unwrap();
        genesis.alloc.insert(
            sender(),
            GenesisAccount {
                code: Bytes::new(),
                storage: Default::default(),
                balance: U256::from(10u64).pow(U256::from(21)),
                nonce: 0,
            },
        );
        genesis.alloc.insert(
            SLOTS,
            contract(
                "366040146013576000355460005260206000f35b6020356000355500",
                &[(1, 5)],
            ),
        );
        genesis
            .alloc
            .insert(REVERTER, contract("600160005560006000fd", &[]));
        genesis.alloc.insert(LOOP, contract("5b600056", &[]));
        let mut store = Store::new("trace-block-test", EngineType::InMemory).unwrap();
        store.add_initial_state(genesis).await.unwrap();
        let genesis = store.get_block_header(0).unwrap().unwrap();
        let first = add_block(
            &store,
            &genesis,
            vec![
                signed(
                    0,
                    TxKind::Call(Address::repeat_byte(0xe1)),
                    1,
                    vec![],
                    21_000,
                ),
                signed(
                    1,
                    TxKind::Call(SLOTS),
                    0,
                    [word(1), word(9)].concat(),
                    100_000,
                ),
                signed(2, TxKind::Call(SLOTS), 0, word(1).to_vec(), 100_000),
                signed(3, TxKind::Call(REVERTER), 0, vec![], 100_000),
                signed(
                    4,
                    TxKind::Create,
                    0,
                    hex::decode("602a60005560006000f3").unwrap(),
                    200_000,
                ),
            ],
        )
        .await;
        add_block(
            &store,
            &first,
            vec![signed(5, TxKind::Call(LOOP), 0, vec![], loop_gas)],
        )
        .await;
        (store, first)
    }

    fn request(method: &str, params: Value) -> RpcRequest {
        serde_json::from_value(json!({
            "jsonrpc": "2.0", "id": 1, "method": method, "params": params,
        }))
        .unwrap()
    }

    /// The serialized block trace SHALL be byte for byte what serializing the typed result
    /// gives, by number and by hash and for every tracer, and SHALL parse to the result the
    /// JSON-tree path answers.
    #[tokio::test]
    async fn serialized_block_traces_match_the_typed_results() {
        let (store, first) = store().await;
        let context = context_without_p2p(store);
        let configs = [
            json!({}),
            json!({"tracer": "callTracer", "tracerConfig": {"withLog": true}}),
            json!({"tracer": "prestateTracer"}),
            json!({"tracer": "prestateTracer", "tracerConfig": {"diffMode": true}}),
            json!({"tracer": "prestateTracer", "tracerConfig": {"includeEmpty": true}}),
            json!({"tracer": "opcodeTracer", "tracerConfig": {"enableMemory": true}}),
        ];
        for config in configs {
            for (method, block) in [
                ("debug_traceBlockByNumber", json!("0x1")),
                (
                    "debug_traceBlockByHash",
                    json!(format!("{:#x}", first.hash())),
                ),
            ] {
                let req = request(method, json!([block, config]));
                let RpcOutput::Raw(raw) = dispatch_public_request(&req, &context).await.unwrap()
                else {
                    panic!("{method} {config}: expected a serialized result");
                };
                let typed = match method {
                    "debug_traceBlockByNumber" => {
                        TraceBlockByNumberRequest::parse(&req.params)
                            .unwrap()
                            .handle_typed(&context)
                            .await
                    }
                    _ => {
                        TraceBlockByHashRequest::parse(&req.params)
                            .unwrap()
                            .handle_typed(&context)
                            .await
                    }
                }
                .unwrap();
                assert_eq!(
                    raw.as_ref(),
                    serde_json::to_vec(&typed).unwrap().as_slice(),
                    "{method} {config}"
                );
                let tree = map_http_requests(&req, context.clone()).await.unwrap();
                let parsed: Value = serde_json::from_slice(&raw).unwrap();
                assert_eq!(parsed, tree, "{method} {config}");
                assert_eq!(parsed.as_array().unwrap().len(), 5, "{method} {config}");
            }
        }
    }

    /// A block whose parent's state is not stored SHALL be traced after re-executing the
    /// parent, and SHALL answer the timeout error once its deadline passes, or the
    /// re-execution limit error, while its trace is not kept. A kept trace SHALL answer
    /// whatever time or re-execution limit the request sets.
    #[tokio::test]
    async fn block_traces_reexecute_parents_within_their_deadline() {
        let (store, _) = store().await;
        let context = context_without_p2p(store);
        let timeout = request(
            "debug_traceBlockByNumber",
            json!(["0x2", {"timeout": "1ns"}]),
        );
        let error = dispatch_public_request(&timeout, &context)
            .await
            .unwrap_err();
        assert!(
            matches!(&error, RpcErr::Internal(message) if message == TRACING_TIMEOUT),
            "{error:?}"
        );
        let no_reexec = request("debug_traceBlockByNumber", json!(["0x2", {"reexec": 0}]));
        assert!(dispatch_public_request(&no_reexec, &context).await.is_err());

        let req = request("debug_traceBlockByNumber", json!(["0x2", {}]));
        let RpcOutput::Raw(raw) = dispatch_public_request(&req, &context).await.unwrap() else {
            panic!("expected a serialized result");
        };
        let traces: Value = serde_json::from_slice(&raw).unwrap();
        assert_eq!(traces[0]["result"]["error"], json!("out of gas"));

        for kept in [timeout, no_reexec] {
            let Ok(RpcOutput::Raw(again)) = dispatch_public_request(&kept, &context).await else {
                panic!("a kept trace must answer");
            };
            assert_eq!(again, raw);
        }
    }

    /// The senders and hashes recovered ahead of a trace SHALL be the ones each
    /// transaction gives on its own, and a block with enough transactions for them to be
    /// recovered in parallel SHALL be traced as the blockchain traces it without them.
    #[tokio::test]
    async fn senders_recovered_ahead_leave_traces_unchanged() {
        let (store, _) = store().await;
        let second = store.get_block_header(2).unwrap().unwrap();
        let transfers: Vec<Transaction> = (6..6 + 2 * PARALLEL_BUILD_MIN_TXS as u64)
            .map(|nonce| {
                signed(
                    nonce,
                    TxKind::Call(Address::repeat_byte(0xe2)),
                    1,
                    vec![],
                    21_000,
                )
            })
            .collect();
        let third = add_block(&store, &second, transfers).await;
        // Read back from the store, so no sender or hash is known yet.
        let read = async || {
            store
                .get_block_by_hash(third.hash())
                .await
                .unwrap()
                .unwrap()
        };

        let recovered = read().await;
        recover_senders(std::iter::once(&recovered));
        let alone = read().await;
        for (ahead, own) in recovered
            .body
            .transactions
            .iter()
            .zip(&alone.body.transactions)
        {
            let Transaction::EIP1559Transaction(inner) = ahead else {
                panic!("the fixture signs EIP-1559 transactions");
            };
            assert_eq!(
                inner.sender_cache.get().copied(),
                Some(own.sender(&NativeCrypto).unwrap())
            );
            assert_eq!(
                inner.inner_hash.get().copied(),
                Some(own.hash(&NativeCrypto))
            );
        }

        let context = context_without_p2p(store.clone());
        let req = request(
            "debug_traceBlockByHash",
            json!([format!("{:#x}", third.hash()), {}]),
        );
        let Ok(RpcOutput::Raw(raw)) = dispatch_public_request(&req, &context).await else {
            panic!("expected a serialized result");
        };
        let parents = context
            .blockchain
            .trace_parents(third.parent_hash, DEFAULT_REEXEC)
            .await
            .unwrap();
        let direct: BlockTrace<CallTraceFrame> = context
            .blockchain
            .trace_block_calls_with_cancel(
                &read().await,
                parents,
                false,
                false,
                &std::sync::atomic::AtomicBool::new(false),
            )
            .unwrap()
            .into_iter()
            .map(|(hash, trace)| (hash, trace.into_iter().next().unwrap()).into())
            .collect();
        assert_eq!(direct.len(), 2 * PARALLEL_BUILD_MIN_TXS);
        assert_eq!(
            raw.as_ref(),
            serde_json::to_vec(&direct).unwrap().as_slice()
        );
    }

    /// The trace of a block with enough transactions for their entries to be serialized in
    /// parallel SHALL be byte for byte what serializing the typed result gives, for every
    /// tracer, in a buffer with no spare capacity; and an empty trace SHALL be `[]`.
    #[tokio::test]
    async fn parallel_serialized_block_traces_match_the_typed_results() {
        let (store, _) = store().await;
        let second = store.get_block_header(2).unwrap().unwrap();
        let transfers: Vec<Transaction> = (6..6 + 2 * PARALLEL_BUILD_MIN_TXS as u64)
            .map(|nonce| {
                signed(
                    nonce,
                    TxKind::Call(Address::repeat_byte(0xe2)),
                    1,
                    vec![],
                    21_000,
                )
            })
            .collect();
        let third = add_block(&store, &second, transfers).await;
        let context = context_without_p2p(store);
        let hash = json!(format!("{:#x}", third.hash()));
        for config in [
            json!({}),
            json!({"tracer": "callTracer", "tracerConfig": {"withLog": true}}),
            json!({"tracer": "prestateTracer"}),
            json!({"tracer": "prestateTracer", "tracerConfig": {"diffMode": true}}),
            json!({"tracer": "opcodeTracer", "tracerConfig": {"enableMemory": true}}),
        ] {
            let req = request("debug_traceBlockByHash", json!([hash, config]));
            let Ok(RpcOutput::Raw(raw)) = dispatch_public_request(&req, &context).await else {
                panic!("{config}: expected a serialized result");
            };
            let typed = TraceBlockByHashRequest::parse(&req.params)
                .unwrap()
                .handle_typed(&context)
                .await
                .unwrap();
            let expected = serde_json::to_vec(&typed).unwrap();
            assert_eq!(raw.as_ref(), expected.as_slice(), "{config}");
            let json = serialize_block_trace(&typed).unwrap();
            assert_eq!(json, expected, "{config}");
            assert_eq!(json.len(), json.capacity(), "{config}");
            assert_eq!(
                serde_json::from_slice::<Value>(&raw)
                    .unwrap()
                    .as_array()
                    .unwrap()
                    .len(),
                2 * PARALLEL_BUILD_MIN_TXS,
                "{config}"
            );
        }
        for empty in [
            BlockTraceOutput::Call(Vec::new()),
            BlockTraceOutput::Prestate(Vec::new()),
            BlockTraceOutput::Opcode(
                Vec::new(),
                StructLoggerEmit {
                    mem_size: false,
                    return_data: false,
                    refund: false,
                },
            ),
        ] {
            assert_eq!(serialize_block_trace(&empty).unwrap(), b"[]");
            assert_eq!(serde_json::to_vec(&empty).unwrap(), b"[]");
        }
    }

    /// A block trace SHALL be kept per block and tracer configuration: asked for again, by
    /// number or by hash, it SHALL be answered with what tracing afresh gives, byte for
    /// byte, and never with the trace of another configuration. Failures SHALL NOT be kept.
    #[tokio::test]
    async fn block_traces_are_answered_from_the_cache_per_configuration() {
        let (store, first) = store().await;
        let context = context_without_p2p(store);
        let configs = [
            json!({}),
            json!({"tracer": "callTracer", "tracerConfig": {"onlyTopCall": true}}),
            json!({"tracer": "callTracer", "tracerConfig": {"withLog": true}}),
            json!({"tracer": "prestateTracer"}),
            json!({"tracer": "prestateTracer", "tracerConfig": {"diffMode": true}}),
            json!({"tracer": "prestateTracer", "tracerConfig": {"includeEmpty": true}}),
            json!({"tracer": "opcodeTracer"}),
            json!({"tracer": "opcodeTracer", "tracerConfig": {"enableMemory": true}}),
            json!({"tracer": "opcodeTracer", "tracerConfig": {"disableStack": true}}),
            json!({"tracer": "opcodeTracer", "tracerConfig": {"disableStorage": true}}),
            json!({"tracer": "opcodeTracer", "tracerConfig": {"enableReturnData": true}}),
            json!({"tracer": "opcodeTracer", "tracerConfig": {"limit": 3}}),
        ];
        let hash = json!(format!("{:#x}", first.hash()));
        let mut keys = std::collections::HashSet::new();
        for config in &configs {
            let req = request("debug_traceBlockByNumber", json!(["0x1", config]));
            let Ok(RpcOutput::Raw(raw)) = dispatch_public_request(&req, &context).await else {
                panic!("{config}: expected a serialized result");
            };
            let trace_config: TraceConfig = serde_json::from_value(config.clone()).unwrap();
            let key = TraceCacheKey {
                block: first.hash(),
                tracer: BlockTracer::from_config(&trace_config)
                    .unwrap()
                    .cache_spec(),
            };
            assert_eq!(
                context.result_cache.cached_trace(&key),
                Some(raw),
                "{config}"
            );
            keys.insert(key);
        }
        assert_eq!(keys.len(), configs.len());
        for config in &configs {
            let req = request("debug_traceBlockByHash", json!([hash, config]));
            let Ok(RpcOutput::Raw(kept)) = dispatch_public_request(&req, &context).await else {
                panic!("{config}: expected a serialized result");
            };
            let fresh = TraceBlockByHashRequest::parse(&req.params)
                .unwrap()
                .handle_typed(&context)
                .await
                .unwrap();
            assert_eq!(
                kept.as_ref(),
                serde_json::to_vec(&fresh).unwrap().as_slice(),
                "{config}"
            );
        }

        // Neither a block not found nor a bad configuration is kept.
        let missing = request(
            "debug_traceBlockByHash",
            json!([format!("{:#x}", H256::repeat_byte(0x99)), {}]),
        );
        for _ in 0..2 {
            assert!(dispatch_public_request(&missing, &context).await.is_err());
        }
        let bad = request(
            "debug_traceBlockByHash",
            json!([hash, {"tracer": "prestateTracer", "tracerConfig": {"diffMode": true, "includeEmpty": true}}]),
        );
        assert!(dispatch_public_request(&bad, &context).await.is_err());
    }

    /// The tracer configurations the transaction and call parity checks run with, the
    /// last one rejected.
    fn tracer_configs() -> Vec<Value> {
        vec![
            json!({}),
            json!({"tracer": "callTracer", "tracerConfig": {"withLog": true}}),
            json!({"tracer": "callTracer", "tracerConfig": {"onlyTopCall": true, "withLog": true}}),
            json!({"tracer": "prestateTracer"}),
            json!({"tracer": "prestateTracer", "tracerConfig": {"diffMode": true}}),
            json!({"tracer": "prestateTracer", "tracerConfig": {"includeEmpty": true}}),
            json!({"tracer": "opcodeTracer", "tracerConfig": {"enableMemory": true}}),
            json!({"tracer": "prestateTracer", "tracerConfig": {"diffMode": true, "includeEmpty": true}}),
        ]
    }

    /// `config` with the fields of `extra` added.
    fn with(config: &Value, extra: Value) -> Value {
        let mut merged = config.clone();
        let (Some(merged_fields), Value::Object(extra)) = (merged.as_object_mut(), extra) else {
            panic!("both must be objects");
        };
        merged_fields.extend(extra);
        merged
    }

    /// Asserts that `req` is answered with a serialized result that parses to what the
    /// JSON-tree path answers, or with the error it answers. Returns the serialized result.
    async fn assert_matches_tree(req: &RpcRequest, context: &RpcApiContext) -> Option<Bytes> {
        let direct = dispatch_public_request(req, context).await;
        let tree = map_http_requests(req, context.clone()).await;
        let label = format!("{} {:?}", req.method, req.params);
        match (direct, tree) {
            (Ok(RpcOutput::Raw(raw)), Ok(value)) => {
                assert_eq!(
                    serde_json::from_slice::<Value>(&raw).unwrap(),
                    value,
                    "{label}"
                );
                Some(raw)
            }
            (Ok(RpcOutput::Value(_)), _) => panic!("{label}: expected a serialized result"),
            (Err(direct), Err(tree)) => {
                assert_eq!(format!("{direct:?}"), format!("{tree:?}"), "{label}");
                None
            }
            (direct, tree) => panic!("{label}: {direct:?} vs {tree:?}"),
        }
    }

    /// Every transaction's trace SHALL parse to what the JSON-tree path answers, with
    /// every tracer, for a transaction whose block's parent state is stored and for one
    /// whose parent has to be re-executed, and a missing transaction or a rejected
    /// configuration SHALL give the same error.
    #[tokio::test]
    async fn transaction_traces_match_the_tree_path() {
        // The opcode trace logs every step of the loop, and comparing the two paths holds
        // the serialized answer and two JSON trees of it at once: about 8 GiB for the 16M
        // gas of `store`. This gas still runs out, after some 57k steps instead of 4M.
        let (store, first) = store_with_loop_gas(250_000).await;
        let second = store.get_block_header(2).unwrap().unwrap();
        let mut hashes = Vec::new();
        for header in [&first, &second] {
            let body = store
                .get_block_body_by_hash(header.hash())
                .await
                .unwrap()
                .unwrap();
            hashes.extend(body.transactions.iter().map(|tx| tx.hash(&NativeCrypto)));
        }
        hashes.push(H256::repeat_byte(0x42));
        let context = context_without_p2p(store);
        let mut answered = 0;
        for config in tracer_configs() {
            // This test compares the two paths' answers, not their speed (the deadline has
            // its own test), so neither path is left to the default 5 s, which a debug
            // build on a loaded machine could exceed.
            let config = with(&config, json!({"timeout": "10m"}));
            for hash in &hashes {
                let req = request(
                    "debug_traceTransaction",
                    json!([format!("{hash:#x}"), config]),
                );
                answered += usize::from(assert_matches_tree(&req, &context).await.is_some());
            }
        }
        // Every transaction with every accepted configuration.
        assert_eq!(answered, 6 * (tracer_configs().len() - 1));
    }

    /// A call's trace SHALL parse to what the JSON-tree path answers, with every tracer, on
    /// a stored state and on re-executed ones, at a transaction index, with state and block
    /// overrides, with and without a nonce, and a call it cannot trace SHALL give the same
    /// error.
    #[tokio::test]
    async fn call_traces_match_the_tree_path() {
        let (store, _) = store().await;
        let context = context_without_p2p(store);
        let from = format!("{:#x}", sender());
        let slots = format!("{SLOTS:#x}");
        let read =
            json!({"from": from, "to": slots, "data": format!("0x{}", hex::encode(word(1)))});
        let write = json!({
            "from": from,
            "to": slots,
            "nonce": "0x7",
            "data": format!("0x{}{}", hex::encode(word(1)), hex::encode(word(9))),
        });
        let create = json!({"from": slots, "data": "0x602a60005560006000f3"});
        let state_overrides = json!({
            "stateOverrides": {
                slots.clone(): {"stateDiff": {format!("{:#x}", H256::from_low_u64_be(1)): format!("{:#x}", H256::from_low_u64_be(3))}}
            }
        });
        let cases = [
            ("0x0", json!({})),
            ("0x1", json!({})),
            ("0x1", json!({"txIndex": "0x2"})),
            ("0x1", json!({"txIndex": 4})),
            ("0x1", json!({"txIndex": 9})),
            ("0x99", json!({})),
            ("0x0", state_overrides.clone()),
            ("0x1", with(&state_overrides, json!({"txIndex": "0x3"}))),
            ("0x0", json!({"blockOverrides": {"number": "0x10"}})),
            (
                "0x1",
                json!({"txIndex": 1, "blockOverrides": {"number": "0x10", "time": "0x99999"}}),
            ),
        ];
        let mut answered = 0;
        for config in tracer_configs() {
            for (block, extra) in &cases {
                for call in [&read, &write, &create] {
                    let req = request(
                        "debug_traceCall",
                        json!([call, block, with(&config, extra.clone())]),
                    );
                    answered += usize::from(assert_matches_tree(&req, &context).await.is_some());
                }
            }
        }
        // Every call in every case but the two rejected ones, with every accepted
        // configuration.
        assert_eq!(
            answered,
            3 * (cases.len() - 2) * (tracer_configs().len() - 1)
        );
        // On top of the head, which re-executes both blocks.
        let req = request("debug_traceCall", json!([read, "latest"]));
        assert!(assert_matches_tree(&req, &context).await.is_some());
    }

    /// Transaction and call traces SHALL answer the timeout error once their deadline,
    /// counted from the request's arrival, passes.
    #[tokio::test]
    async fn transaction_and_call_traces_stop_at_their_deadline() {
        let (store, _) = store().await;
        let second = store.get_block_header(2).unwrap().unwrap();
        let looping = store
            .get_block_body_by_hash(second.hash())
            .await
            .unwrap()
            .unwrap()
            .transactions[0]
            .hash(&NativeCrypto);
        let context = context_without_p2p(store);
        let call = json!({"from": format!("{:#x}", sender()), "to": format!("{LOOP:#x}")});
        for req in [
            request(
                "debug_traceTransaction",
                json!([format!("{looping:#x}"), {"timeout": "1ns"}]),
            ),
            request("debug_traceCall", json!([call, "0x0", {"timeout": "1ns"}])),
            request(
                "debug_traceCall",
                json!([call, "0x1", {"timeout": "1ns", "txIndex": 3}]),
            ),
        ] {
            let error = dispatch_public_request(&req, &context).await.unwrap_err();
            assert!(
                matches!(&error, RpcErr::Internal(message) if message == TRACING_TIMEOUT),
                "{} {error:?}",
                req.method
            );
        }
    }

    /// A call on top of a block whose state is stored SHALL be traced from the block's
    /// header and state alone, without its body, while a call at a transaction index of
    /// it SHALL need the body.
    #[tokio::test]
    async fn calls_on_a_stored_state_need_no_body() {
        let (store, _) = store().await;
        let genesis = store.get_block_header(0).unwrap().unwrap();
        let second = store.get_block_header(2).unwrap().unwrap();
        // Block 3 is stored as a header alone, over the genesis state. Its hash is not
        // the genesis one the clone would carry.
        let third = BlockHeader {
            hash: Default::default(),
            parent_hash: second.hash(),
            number: 3,
            timestamp: second.timestamp + 12,
            ..genesis.clone()
        };
        store.add_block_headers(vec![third.clone()]).await.unwrap();
        store
            .forkchoice_update(vec![], 3, third.hash(), None, None)
            .await
            .unwrap();
        assert!(
            store
                .get_block_body_by_hash(third.hash())
                .await
                .unwrap()
                .is_none()
        );
        let context = context_without_p2p(store);
        let read = json!({
            "from": format!("{:#x}", sender()),
            "to": format!("{SLOTS:#x}"),
            "data": format!("0x{}", hex::encode(word(1))),
        });
        let on = |block: &str| request("debug_traceCall", json!([read, block, {}]));
        let Ok(RpcOutput::Raw(on_genesis)) = dispatch_public_request(&on("0x0"), &context).await
        else {
            panic!("expected a serialized result");
        };
        let Ok(RpcOutput::Raw(on_third)) = dispatch_public_request(&on("0x3"), &context).await
        else {
            panic!("a call on a stored state must not need the body");
        };
        assert_eq!(on_third, on_genesis);
        let at_index = request("debug_traceCall", json!([read, "0x3", {"txIndex": 0}]));
        let error = dispatch_public_request(&at_index, &context)
            .await
            .unwrap_err();
        assert!(
            matches!(&error, RpcErr::Internal(message) if message == "Block not Found"),
            "{error:?}"
        );
    }

    /// A transaction that is still indexed, in a block whose body was pruned, SHALL be answered
    /// with the error for pruned history whichever way the request comes, and with the one for a
    /// missing block if history is kept from it on. An unknown transaction SHALL not be found.
    #[tokio::test]
    async fn a_transaction_of_a_pruned_block_is_told_from_an_unknown_one() {
        let (store, _) = store().await;
        let mut parent = store.get_block_header(2).unwrap().unwrap();
        let mut hashes = Vec::new();
        for number in 3..=4 {
            let header = BlockHeader {
                hash: Default::default(),
                parent_hash: parent.hash(),
                number,
                timestamp: parent.timestamp + 12,
                ..parent.clone()
            };
            store.add_block_headers(vec![header.clone()]).await.unwrap();
            store
                .forkchoice_update(vec![], number, header.hash(), None, None)
                .await
                .unwrap();
            hashes.push(header.hash());
            parent = header;
        }
        let (indexed, unknown) = (H256::repeat_byte(0x33), H256::repeat_byte(0x44));
        store
            .add_transaction_locations(vec![(indexed, 3, hashes[0], 0)])
            .await
            .unwrap();
        let context = context_without_p2p(store.clone());
        let trace = |tx: H256, config: Value| {
            let context = context.clone();
            async move {
                let asked = request(
                    "debug_traceTransaction",
                    json!([format!("{tx:#x}"), config]),
                );
                let request =
                    <TraceTransactionRequest as RpcHandler>::parse(&asked.params).unwrap();
                let raw = match request.handle_raw(&context).await {
                    Ok(_) => panic!("traced a transaction without its block"),
                    Err(error) => error,
                };
                let direct = request.handle(context).await.unwrap_err();
                [raw, direct]
            }
        };
        for config in [
            json!({"tracer": "callTracer"}),
            json!({"tracer": "prestateTracer"}),
            json!({}),
        ] {
            store.update_earliest_block_number(4).await.unwrap();
            for error in trace(indexed, config.clone()).await {
                assert!(
                    matches!(error, RpcErr::PrunedHistoryUnavailable(_)),
                    "{config}: {error:?}"
                );
            }
            let not = |error: &RpcErr, what: &str| {
                assert!(
                    matches!(error, RpcErr::Internal(message) if message == what),
                    "{config}: {error:?}"
                );
            };
            for error in trace(unknown, config.clone()).await {
                not(&error, "Transaction not Found");
            }
            store.update_earliest_block_number(3).await.unwrap();
            for error in trace(indexed, config.clone()).await {
                not(&error, "Block not Found");
            }
        }
    }

    /// A transaction trace SHALL be kept per block, transaction and tracer configuration:
    /// asked for again it SHALL be answered with the bytes traced afresh gave, however
    /// short its timeout or its re-execution allowance, and never with another
    /// transaction's or configuration's trace. A failed or timed-out trace SHALL NOT be
    /// kept.
    #[tokio::test]
    async fn transaction_traces_are_answered_from_the_cache_per_configuration() {
        let (store, first) = store().await;
        let second = store.get_block_header(2).unwrap().unwrap();
        let body = store
            .get_block_body_by_hash(first.hash())
            .await
            .unwrap()
            .unwrap();
        let hashes: Vec<H256> = body
            .transactions
            .iter()
            .map(|tx| tx.hash(&NativeCrypto))
            .collect();
        let looping = store
            .get_block_body_by_hash(second.hash())
            .await
            .unwrap()
            .unwrap()
            .transactions[0]
            .hash(&NativeCrypto);
        let context = context_without_p2p(store);
        let configs = &tracer_configs()[..tracer_configs().len() - 1];
        let key_of = |block: H256, tx_hash: H256, config: &Value| {
            let trace_config: TraceConfig = serde_json::from_value(config.clone()).unwrap();
            TxTraceCacheKey {
                block,
                tx_hash,
                tracer: BlockTracer::from_config(&trace_config)
                    .unwrap()
                    .cache_spec(),
            }
        };
        let mut keys = std::collections::HashSet::new();
        for config in configs {
            for hash in &hashes {
                let req = request(
                    "debug_traceTransaction",
                    json!([format!("{hash:#x}"), config]),
                );
                let Ok(RpcOutput::Raw(raw)) = dispatch_public_request(&req, &context).await else {
                    panic!("{config}: expected a serialized result");
                };
                let key = key_of(first.hash(), *hash, config);
                assert_eq!(
                    context.result_cache.cached_transaction_trace(&key),
                    Some(raw.clone()),
                    "{config}"
                );
                keys.insert(key);
                // Kept: answered as it was, whatever time or re-execution it allows.
                let limited = request(
                    "debug_traceTransaction",
                    json!([
                        format!("{hash:#x}"),
                        with(config, json!({"timeout": "1ns", "reexec": 0}))
                    ]),
                );
                let Ok(RpcOutput::Raw(kept)) = dispatch_public_request(&limited, &context).await
                else {
                    panic!("{config}: a kept trace must answer");
                };
                assert_eq!(kept, raw, "{config}");
            }
        }
        assert_eq!(keys.len(), configs.len() * hashes.len());

        // A timed-out trace is not kept; one that completes is.
        let key = key_of(second.hash(), looping, &json!({}));
        let timed_out = request(
            "debug_traceTransaction",
            json!([format!("{looping:#x}"), {"timeout": "1ns"}]),
        );
        assert!(dispatch_public_request(&timed_out, &context).await.is_err());
        assert!(
            context
                .result_cache
                .cached_transaction_trace(&key)
                .is_none()
        );
        let traced = request(
            "debug_traceTransaction",
            json!([format!("{looping:#x}"), {}]),
        );
        let Ok(RpcOutput::Raw(raw)) = dispatch_public_request(&traced, &context).await else {
            panic!("expected a serialized result");
        };
        assert_eq!(
            context.result_cache.cached_transaction_trace(&key),
            Some(raw)
        );
        // A transaction not found is not kept, and fails every time.
        let missing = request(
            "debug_traceTransaction",
            json!([format!("{:#x}", H256::repeat_byte(0x42)), {}]),
        );
        for _ in 0..2 {
            assert!(dispatch_public_request(&missing, &context).await.is_err());
        }
    }

    /// A transaction trace SHALL recover the senders of the transactions up to the traced
    /// one alone: the ones after it are never run.
    #[tokio::test]
    async fn transaction_traces_recover_the_senders_they_run() {
        let (store, _) = store().await;
        let second = store.get_block_header(2).unwrap().unwrap();
        let count = 2 * PARALLEL_BUILD_MIN_TXS;
        let transfers: Vec<Transaction> = (6..6 + count as u64)
            .map(|nonce| {
                signed(
                    nonce,
                    TxKind::Call(Address::repeat_byte(0xe2)),
                    1,
                    vec![],
                    21_000,
                )
            })
            .collect();
        let third = add_block(&store, &second, transfers).await;
        let block = store
            .get_block_by_hash(third.hash())
            .await
            .unwrap()
            .unwrap();
        let traced = PARALLEL_BUILD_MIN_TXS + 2;
        recover_transaction_senders(std::iter::once(transactions_up_to(&block, traced)));
        let recovered: Vec<bool> = block
            .body
            .transactions
            .iter()
            .map(|transaction| {
                let Transaction::EIP1559Transaction(inner) = transaction else {
                    panic!("the fixture signs EIP-1559 transactions");
                };
                inner.sender_cache.get().is_some()
            })
            .collect();
        let expected: Vec<bool> = (0..count).map(|index| index <= traced).collect();
        assert_eq!(recovered, expected);
        // An index past the last transaction leaves the whole block to the trace.
        assert_eq!(transactions_up_to(&block, count).len(), count);
        assert_eq!(transactions_up_to(&block, count + 5).len(), count);
        assert_eq!(transactions_up_to(&block, 0).len(), 1);

        // And the trace answers as the tree path does.
        let hash = block.body.transactions[traced].hash(&NativeCrypto);
        let context = context_without_p2p(store);
        let req = request("debug_traceTransaction", json!([format!("{hash:#x}"), {}]));
        assert!(assert_matches_tree(&req, &context).await.is_some());
    }

    #[test]
    fn trace_config_clamps_timeout_and_rejects_oversized_reexec() {
        let tx_hash = format!("{:#x}", H256::from_low_u64_be(1));
        let block_hash = format!("{:#x}", H256::from_low_u64_be(2));

        // Oversized timeout ("8760h") must be clamped to <= MAX_TRACE_TIMEOUT across all
        // debug_trace* request types.
        let req = TraceTransactionRequest::parse(&crate::test_utils::raw_params(&Some(vec![
            json!(tx_hash),
            json!({"timeout": "8760h"}),
        ])))
        .expect("oversized timeout should clamp rather than error");
        assert_eq!(req.trace_config.effective_timeout(), MAX_TRACE_TIMEOUT);
        assert_eq!(req.trace_config.timeout, Some(MAX_TRACE_TIMEOUT));

        let req = TraceBlockByNumberRequest::parse(&crate::test_utils::raw_params(&Some(vec![
            json!("0x1"),
            json!({"timeout": "8760h"}),
        ])))
        .expect("block by number timeout clamps");
        assert_eq!(req.trace_config.effective_timeout(), MAX_TRACE_TIMEOUT);

        let req = TraceBlockByHashRequest::parse(&crate::test_utils::raw_params(&Some(vec![
            json!(block_hash),
            json!({"timeout": "8760h"}),
        ])))
        .expect("block by hash timeout clamps");
        assert_eq!(req.trace_config.effective_timeout(), MAX_TRACE_TIMEOUT);

        let req = TraceCallRequest::parse(&crate::test_utils::raw_params(&Some(vec![
            json!({}),
            json!("latest"),
            json!({"timeout": "8760h"}),
        ])))
        .expect("trace call timeout clamps");
        assert_eq!(req.trace_config.base.effective_timeout(), MAX_TRACE_TIMEOUT);

        // `reexec` at ceiling is accepted; `reexec` above ceiling (including u32::MAX) is rejected.
        let ok = TraceTransactionRequest::parse(&crate::test_utils::raw_params(&Some(vec![
            json!(tx_hash),
            json!({"reexec": MAX_TRACE_REEXEC}),
        ])))
        .expect("reexec at ceiling should succeed");
        assert_eq!(ok.trace_config.effective_reexec(), MAX_TRACE_REEXEC as u32);

        for bad_reexec in [MAX_TRACE_REEXEC + 1, u64::from(u32::MAX)] {
            assert!(matches!(
                TraceTransactionRequest::parse(&crate::test_utils::raw_params(&Some(vec![
                    json!(tx_hash),
                    json!({"reexec": bad_reexec}),
                ]))),
                Err(RpcErr::BadParams(_))
            ));
            assert!(matches!(
                TraceBlockByNumberRequest::parse(&crate::test_utils::raw_params(&Some(vec![
                    json!("0x1"),
                    json!({"reexec": bad_reexec}),
                ]))),
                Err(RpcErr::BadParams(_))
            ));
            assert!(matches!(
                TraceBlockByHashRequest::parse(&crate::test_utils::raw_params(&Some(vec![
                    json!(block_hash),
                    json!({"reexec": bad_reexec}),
                ]))),
                Err(RpcErr::BadParams(_))
            ));
            assert!(matches!(
                TraceCallRequest::parse(&crate::test_utils::raw_params(&Some(vec![
                    json!({}),
                    json!("latest"),
                    json!({"reexec": bad_reexec}),
                ]))),
                Err(RpcErr::BadParams(_))
            ));
        }
    }
}
