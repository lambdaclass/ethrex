//! `eth_simulateV1`: simulate a chain of blocks with per-block state/block
//! overrides and call lists (execution-apis `ethSimulate`).
//!
//! Request parsing and response serialization live here; the execution engine
//! is [`ethrex_blockchain::simulate`].

use std::sync::Arc;
use std::time::Duration;

use ethrex_blockchain::{
    Blockchain,
    simulate::{
        MAX_SIMULATE_BLOCKS, SimBlockOverrides, SimulatedBlock, SimulatedCallError,
        SimulatedCallResult, SimulationBlockSpec, SimulationError, SimulationRequest,
    },
};
use ethrex_common::H256;
use ethrex_common::types::{Block, ChainConfig, GenericTransaction, Transaction};
use ethrex_crypto::NativeCrypto;
use ethrex_vm::TxValidationError;
use ethrex_vm::backends::VMType;
use serde::{Deserialize, Serialize, Serializer, ser::SerializeMap};
use serde_json::{Value, value::RawValue};

use ethrex_rlp::encode::RLPEncode;

use crate::{
    rpc::{MAX_BATCH_RESPONSE_BYTES, RpcApiContext, RpcHandler, TypedRpcHandler},
    types::{
        block::{BLOCK_FIXED_JSON_LEN_BOUND, WITHDRAWAL_JSON_LEN_BOUND},
        block_identifier::{BlockIdentifier, BlockIdentifierOrHash},
        block_override::BlockOverrideSet,
        flat::{HexBytes, HexU64, ListOf, serialize_block_header_fields},
        receipt::RpcLogRef,
        state_override::StateOverrideSet,
        transaction::RpcTransactionRef,
    },
    utils::RpcErr,
};

/// How long a request waits for its simulation (mirrors the `debug_traceCall`
/// timeout; geth's `--rpc.evmtimeout` defaults to 5s as well). It bounds the
/// response, not the work: see where it is applied.
const SIMULATE_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_SIMULATE_CALLS_PER_BLOCK: usize = 5000;
const MAX_SIMULATE_TOTAL_CALLS: usize = 10000;

#[derive(Debug)]
pub struct EthSimulateRequest {
    pub payload: SimulatePayload,
    /// Second param: the base block to simulate on. Defaults to `latest`.
    pub block: BlockIdentifierOrHash,
}

#[derive(Debug, Default, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SimulatePayload {
    pub block_state_calls: Vec<BlockStateCall>,
    #[serde(default)]
    pub trace_transfers: bool,
    #[serde(default)]
    pub validation: bool,
    #[serde(default)]
    pub return_full_transactions: bool,
}

#[derive(Debug, Default, Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct BlockStateCall {
    #[serde(default)]
    pub block_overrides: Option<BlockOverrideSet>,
    #[serde(default)]
    pub state_overrides: Option<StateOverrideSet>,
    #[serde(default)]
    pub calls: Vec<GenericTransaction>,
}

/// The simulated blocks as the response has them, serialized straight from what the engine
/// returned: each block as `eth_getBlockByHash` gives one, with its `calls` after it.
struct StreamingSimulatedBlocks<'a> {
    blocks: &'a [SimulatedBlock],
    /// Whether blocks have their transactions whole or as hashes.
    full_transactions: bool,
}

impl Serialize for StreamingSimulatedBlocks<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_seq(self.blocks.iter().map(|simulated| StreamingBlock {
            simulated,
            full_transactions: self.full_transactions,
        }))
    }
}

struct StreamingBlock<'a> {
    simulated: &'a SimulatedBlock,
    full_transactions: bool,
}

impl Serialize for StreamingBlock<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let SimulatedBlock {
            block,
            block_hash,
            calls,
            senders,
            ..
        } = self.simulated;
        let Block { header, body } = block;
        // Each transaction keeps its hash once computed, so the logs reuse it.
        let transactions = body.transactions.iter();
        // The header's fields vary with its fork, so the length is not given.
        let mut map = serializer.serialize_map(None)?;
        map.serialize_entry("hash", block_hash)?;
        // The block's RLP length, measured without copying it.
        map.serialize_entry("size", &HexU64(block.length() as u64))?;
        serialize_block_header_fields(header, &mut map)?;
        if self.full_transactions {
            // The signatures of simulated transactions are zeroed, so their senders come from
            // the engine.
            let transactions = transactions
                .enumerate()
                .map(|(index, tx)| RpcTransactionRef {
                    tx,
                    block_number: Some(header.number),
                    block_hash: Some(*block_hash),
                    block_timestamp: Some(header.timestamp),
                    from: senders.get(index).copied().unwrap_or_default(),
                    hash: tx.hash(&NativeCrypto),
                    transaction_index: Some(index as u64),
                });
            map.serialize_entry("transactions", &ListOf(transactions))?;
        } else {
            let hashes = transactions.map(|tx| tx.hash(&NativeCrypto));
            map.serialize_entry("transactions", &ListOf(hashes))?;
        }
        map.serialize_entry::<_, [H256]>("uncles", &[])?;
        map.serialize_entry(
            "withdrawals",
            body.withdrawals.as_deref().unwrap_or_default(),
        )?;
        // `logIndex` counts through the logs of all the block's calls.
        let calls = calls
            .iter()
            .enumerate()
            .scan(0u64, |next_log, (index, call)| {
                let first_log = *next_log;
                *next_log += call.logs.len() as u64;
                Some(StreamingCall {
                    call,
                    block: self.simulated,
                    index,
                    first_log,
                })
            });
        map.serialize_entry("calls", &ListOf(calls))?;
        map.end()
    }
}

/// The result of the call at `index` of `block`, whose first log is the block's `first_log`th.
struct StreamingCall<'a> {
    call: &'a SimulatedCallResult,
    block: &'a SimulatedBlock,
    index: usize,
    first_log: u64,
}

impl Serialize for StreamingCall<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let Block { header, body } = &self.block.block;
        let transaction_hash = body
            .transactions
            .get(self.index)
            .map(|tx| tx.hash(&NativeCrypto))
            .unwrap_or_default();
        let logs = (self.first_log..)
            .zip(&self.call.logs)
            .map(|(log_index, log)| RpcLogRef {
                address: log.address,
                topics: &log.topics,
                data: &log.data,
                log_index,
                removed: false,
                transaction_hash,
                transaction_index: self.index as u64,
                block_hash: self.block.block_hash,
                block_number: header.number,
                block_timestamp: header.timestamp,
            });
        let error = self.call.error.as_ref();
        let mut map = serializer.serialize_map(Some(5 + usize::from(error.is_some())))?;
        map.serialize_entry("status", if self.call.success { "0x1" } else { "0x0" })?;
        map.serialize_entry("returnData", &HexBytes(&self.call.return_data))?;
        map.serialize_entry("gasUsed", &HexU64(self.call.gas_used))?;
        // Gas consumed before refunds.
        map.serialize_entry("maxUsedGas", &HexU64(self.call.max_used_gas))?;
        // Always present; empty for failed calls.
        map.serialize_entry("logs", &ListOf(logs))?;
        if let Some(error) = error {
            map.serialize_entry("error", &StreamingCallError(error))?;
        }
        map.end()
    }
}

struct StreamingCallError<'a>(&'a SimulatedCallError);

impl Serialize for StreamingCallError<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self.0 {
            SimulatedCallError::Revert { output } => {
                let mut map = serializer.serialize_map(Some(3))?;
                map.serialize_entry("code", &3)?;
                map.serialize_entry("message", "execution reverted")?;
                map.serialize_entry("data", &HexBytes(output))?;
                map.end()
            }
            SimulatedCallError::Halt { reason } => {
                let mut map = serializer.serialize_map(Some(2))?;
                map.serialize_entry("code", &-32015)?;
                map.serialize_entry("message", reason)?;
                map.end()
            }
        }
    }
}

/// Most bytes a 32-byte hash takes written in a list, with the comma before it.
const HASH_JSON_LEN_BOUND: usize = 69;

/// Most bytes a transaction's fields of fixed length take written with their keys, and the
/// keys and brackets of its lists: about 1.1 KB with every quantity at its longest.
const TRANSACTION_FIXED_JSON_LEN_BOUND: usize = 1280;

/// Most bytes an access list entry takes written without its storage keys, some 75, and an
/// authorization, some 400 with every quantity at its longest.
const ACCESS_LIST_ENTRY_JSON_LEN_BOUND: usize = 96;
const AUTHORIZATION_JSON_LEN_BOUND: usize = 448;

/// Most bytes a call's result takes written without its return data, logs and error text,
/// some 190, and a log without its topics and data, some 420.
const CALL_FIXED_JSON_LEN_BOUND: usize = 256;
const LOG_FIXED_JSON_LEN_BOUND: usize = 512;

impl StreamingSimulatedBlocks<'_> {
    /// The length of the response's result, to size the buffer it is written to: at least the
    /// real one, as long as no error message has characters JSON escapes. Its transactions are
    /// the engine's, whose variable data is all in their input and their access, authorization
    /// and blob hash lists.
    fn json_len_estimate(&self) -> usize {
        let blocks = self.blocks.iter().map(|simulated| {
            let body = &simulated.block.body;
            let transactions = if self.full_transactions {
                let transactions = body.transactions.iter().map(transaction_json_len_estimate);
                transactions.fold(0, usize::saturating_add)
            } else {
                body.transactions.len().saturating_mul(HASH_JSON_LEN_BOUND)
            };
            let withdrawals = body.withdrawals.as_ref().map_or(0, Vec::len);
            let calls = simulated.calls.iter().map(call_json_len_estimate);
            calls
                .fold(BLOCK_FIXED_JSON_LEN_BOUND, usize::saturating_add)
                .saturating_add(simulated.block.header.extra_data.len().saturating_mul(2))
                .saturating_add(transactions)
                .saturating_add(withdrawals.saturating_mul(WITHDRAWAL_JSON_LEN_BOUND))
        });
        blocks.fold(2, usize::saturating_add)
    }
}

fn transaction_json_len_estimate(transaction: &Transaction) -> usize {
    let access_list = transaction.access_list().iter().map(|(_, storage_keys)| {
        storage_keys
            .len()
            .saturating_mul(HASH_JSON_LEN_BOUND)
            .saturating_add(ACCESS_LIST_ENTRY_JSON_LEN_BOUND)
    });
    let authorizations = transaction.authorization_list().map_or(0, Vec::len);
    let blob_hashes = transaction.blob_versioned_hashes().len();
    access_list
        .fold(TRANSACTION_FIXED_JSON_LEN_BOUND, usize::saturating_add)
        .saturating_add(transaction.data().len().saturating_mul(2))
        .saturating_add(authorizations.saturating_mul(AUTHORIZATION_JSON_LEN_BOUND))
        .saturating_add(blob_hashes.saturating_mul(HASH_JSON_LEN_BOUND))
}

fn call_json_len_estimate(call: &SimulatedCallResult) -> usize {
    let error = match &call.error {
        None => 0,
        Some(SimulatedCallError::Revert { output }) => output.len().saturating_mul(2),
        Some(SimulatedCallError::Halt { reason }) => reason.len(),
    };
    let logs = call.logs.iter().map(|log| {
        LOG_FIXED_JSON_LEN_BOUND
            .saturating_add(log.topics.len().saturating_mul(HASH_JSON_LEN_BOUND))
            .saturating_add(log.data.len().saturating_mul(2))
    });
    logs.fold(CALL_FIXED_JSON_LEN_BOUND, usize::saturating_add)
        .saturating_add(call.return_data.len().saturating_mul(2))
        .saturating_add(error)
}

impl RpcHandler for EthSimulateRequest {
    fn parse(params: &Option<Vec<Box<RawValue>>>) -> Result<EthSimulateRequest, RpcErr> {
        let params = params
            .as_ref()
            .ok_or(RpcErr::BadParams("No params provided".to_owned()))?;
        if params.is_empty() || params.len() > 2 {
            return Err(RpcErr::BadParams(format!(
                "Expected one or two params, got {}",
                params.len()
            )));
        }
        // The method's spec pins invalid payloads to -32602.
        let payload: SimulatePayload = serde_json::from_str(params[0].get())
            .map_err(|error| invalid_params(format!("invalid simulate payload: {error}")))?;
        if payload.block_state_calls.is_empty() {
            return Err(invalid_params(
                "empty input: blockStateCalls must not be empty".to_string(),
            ));
        }
        if payload.block_state_calls.len() as u64 > MAX_SIMULATE_BLOCKS {
            return Err(RpcErr::MethodError {
                code: -38026,
                message: format!(
                    "client limit exceeded: too many blocks: {} > {MAX_SIMULATE_BLOCKS}",
                    payload.block_state_calls.len()
                ),
                data: None,
            });
        }
        let mut total_calls = 0usize;
        for block in &payload.block_state_calls {
            if block.calls.len() > MAX_SIMULATE_CALLS_PER_BLOCK {
                return Err(RpcErr::MethodError {
                    code: -38026,
                    message: format!(
                        "client limit exceeded: too many calls in block: {} > {MAX_SIMULATE_CALLS_PER_BLOCK}",
                        block.calls.len()
                    ),
                    data: None,
                });
            }
            total_calls = total_calls.saturating_add(block.calls.len());
            if total_calls > MAX_SIMULATE_TOTAL_CALLS {
                return Err(RpcErr::MethodError {
                    code: -38026,
                    message: format!(
                        "client limit exceeded: too many calls: {total_calls} > {MAX_SIMULATE_TOTAL_CALLS}"
                    ),
                    data: None,
                });
            }
        }
        let block = match params.get(1) {
            Some(value) if value.get() != "null" => BlockIdentifierOrHash::parse_param(value, 1)?,
            _ => BlockIdentifierOrHash::Identifier(BlockIdentifier::default()),
        };
        Ok(EthSimulateRequest { payload, block })
    }

    async fn handle(&self, context: RpcApiContext) -> Result<Value, RpcErr> {
        self.to_owned_request()
            .simulate(context, |blocks| Ok(serde_json::to_value(blocks)?))
            .await
    }
}

impl TypedRpcHandler for EthSimulateRequest {
    type Output = Box<RawValue>;

    async fn handle_typed(&self, context: &RpcApiContext) -> Result<Box<RawValue>, RpcErr> {
        self.to_owned_request().simulate_raw(context.clone()).await
    }
}

impl EthSimulateRequest {
    /// [`TypedRpcHandler::call_direct`] that hands the parsed request to the simulation
    /// rather than lending it, so its calls and override sets are moved into the engine's
    /// block specs instead of copied. The blocks are serialized once, on the blocking pool,
    /// into the bytes the response carries.
    pub(crate) async fn call_owned(
        req: &crate::utils::RpcRequest,
        context: &RpcApiContext,
    ) -> Result<crate::response::RpcOutput, RpcErr> {
        let request = Self::parse(&req.params)?;
        crate::rpc::record_rpc_call(
            req,
            Box::pin(async move {
                request
                    .simulate(context.clone(), |blocks| {
                        let capacity = blocks.json_len_estimate();
                        crate::response::RpcOutput::serialize_with_capacity(blocks, capacity)
                    })
                    .await
            }),
        )
        .await
    }

    /// A copy of the request, for the entry points that only borrow it.
    fn to_owned_request(&self) -> Self {
        Self {
            payload: self.payload.clone(),
            block: self.block.clone(),
        }
    }

    /// The simulation's blocks, serialized on the blocking pool along with the simulation.
    async fn simulate_raw(self, context: RpcApiContext) -> Result<Box<RawValue>, RpcErr> {
        self.simulate(context, |blocks| {
            serde_json::value::to_raw_value(blocks)
                .map_err(|error| RpcErr::Internal(error.to_string()))
        })
        .await
    }

    /// Runs the simulation and hands the response's blocks to `finish`, on the blocking pool,
    /// for it to serialize them.
    async fn simulate<T: Send + 'static>(
        self,
        context: RpcApiContext,
        finish: fn(&StreamingSimulatedBlocks<'_>) -> Result<T, RpcErr>,
    ) -> Result<T, RpcErr> {
        let base_header = match self.block.resolve_block_header(&context.storage).await? {
            Some(header) => header,
            // The result schema is an array, so eth_call's `Null` convention
            // does not apply; unresolvable base blocks are an error.
            None => return Err(RpcErr::ServerError("header not found".to_owned())),
        };
        let chain_config = context.storage.get_chain_config();
        let vm_type = context.blockchain.vm_type()?;
        // Acquire bounded queue + execution permit BEFORE materializing up to 256 block specs
        // and state overrides, sharing `SIMULATE_TIMEOUT` across queue wait + execution.
        let started = std::time::Instant::now();
        let permit = crate::eth::acquire_rpc_evm_permit(
            crate::eth::RpcEvmClass::Heavy,
            Some(SIMULATE_TIMEOUT),
            "eth_simulateV1 timeout",
        )
        .await?;
        let return_full_transactions = self.payload.return_full_transactions;
        let mut request = SimulationRequest {
            blocks: block_state_calls_to_specs(
                self.payload.block_state_calls,
                &base_header,
                &chain_config,
                vm_type,
            )?,
            base: base_header,
            validation: self.payload.validation,
            trace_transfers: self.payload.trace_transfers,
            gas_cap: context.rpc_gas_cap,
            cancelled: None,
        };
        let remaining = SIMULATE_TIMEOUT
            .checked_sub(started.elapsed())
            .ok_or_else(|| RpcErr::Internal("eth_simulateV1 timeout".to_string()))?;
        let blockchain: Arc<Blockchain> = context.blockchain.clone();

        // Up to 256 blocks of EVM execution, so run it on the bounded RPC EVM blocking pool
        // with cooperative cancellation so a timed-out simulation stops promptly instead of
        // burning CPU in the background.
        crate::eth::spawn_rpc_evm_blocking_with_timeout(
            permit,
            remaining,
            "eth_simulateV1 timeout",
            move |cancelled| {
                request.cancelled = Some(Arc::clone(&cancelled));
                let simulated = blockchain
                    .simulate_v1(request)
                    .map_err(simulation_error_to_rpc)?;
                if cancelled.load(std::sync::atomic::Ordering::Relaxed) {
                    return Err(RpcErr::Internal("eth_simulateV1 timeout".to_string()));
                }
                let blocks = StreamingSimulatedBlocks {
                    blocks: &simulated,
                    full_transactions: return_full_transactions,
                };
                // Refused before it is written: a response takes about twice the memory of what it
                // is written from.
                if blocks.json_len_estimate() > MAX_BATCH_RESPONSE_BYTES {
                    return Err(simulation_error_to_rpc(SimulationError::ClientLimit(
                        format!("response exceeds {MAX_BATCH_RESPONSE_BYTES} bytes"),
                    )));
                }
                finish(&blocks)
            },
        )
        .await
    }
}

fn invalid_params(message: String) -> RpcErr {
    RpcErr::MethodError {
        code: -32602,
        message,
        data: None,
    }
}

fn block_state_calls_to_specs(
    entries: Vec<BlockStateCall>,
    base_header: &ethrex_common::types::BlockHeader,
    chain_config: &ChainConfig,
    vm_type: VMType,
) -> Result<Vec<SimulationBlockSpec>, RpcErr> {
    let mut specs = Vec::with_capacity(entries.len());
    let mut prev_number = base_header.number;
    let mut prev_timestamp = base_header.timestamp;
    for entry in entries {
        let number = match entry
            .block_overrides
            .as_ref()
            .and_then(|overrides| overrides.number)
        {
            Some(number) => number,
            None => prev_number
                .checked_add(1)
                .ok_or_else(|| invalid_params("block number overflow".to_string()))?,
        };
        if number <= prev_number {
            return Err(simulation_error_to_rpc(
                SimulationError::BlockNumberNotAscending {
                    given: number,
                    prev: prev_number,
                },
            ));
        }
        if number - base_header.number > MAX_SIMULATE_BLOCKS {
            return Err(simulation_error_to_rpc(SimulationError::TooManyBlocks));
        }
        for _ in (prev_number + 1)..number {
            prev_timestamp = prev_timestamp
                .checked_add(12)
                .ok_or_else(|| invalid_params("block timestamp overflow".to_string()))?;
        }
        let time_override = entry
            .block_overrides
            .as_ref()
            .and_then(|overrides| overrides.time);
        let timestamp = match time_override {
            Some(time) => {
                if time <= prev_timestamp {
                    return Err(simulation_error_to_rpc(
                        SimulationError::TimestampNotAscending {
                            given: time,
                            prev: prev_timestamp,
                        },
                    ));
                }
                time
            }
            None => prev_timestamp
                .checked_add(12)
                .ok_or_else(|| invalid_params("block timestamp overflow".to_string()))?,
        };
        prev_number = number;
        prev_timestamp = timestamp;
        specs.push(block_state_call_to_spec(
            entry,
            timestamp,
            chain_config,
            vm_type,
        )?);
    }
    Ok(specs)
}

/// Convert one JSON `blockStateCalls` entry into the engine's spec type.
///
/// This is the only place a `blockStateCalls` entry's override sets are consumed, so it is
/// also where the block-override fields this method cannot honor are refused. The
/// `eth_call` family gets those refusals from [`BlockOverrideSet::apply_to`], which this
/// path deliberately does not use: it builds a whole block rather than overlaying one
/// header, so it honors `withdrawals`, which `apply_to` rejects.
fn block_state_call_to_spec(
    entry: BlockStateCall,
    timestamp: u64,
    chain_config: &ChainConfig,
    vm_type: VMType,
) -> Result<SimulationBlockSpec, RpcErr> {
    let block_overrides = entry.block_overrides.unwrap_or_default();
    // Every field is mapped across by hand below, so anything left unmapped would parse
    // and then be silently ignored, answering with a plausible-looking but wrong result.
    // `blockHash` is the one field that cannot be honored, so it is refused with a reason.
    // `beaconRoot` *is* honored here, unlike on the `eth_call` family's `apply_to` path:
    // this engine runs the block's system calls, so the value reaches the EIP-4788 ring
    // buffer rather than just sitting on the header.
    if block_overrides.block_hash.is_some() {
        return Err(invalid_params(
            "blockHash is not supported: it is a reth/alloy extension, not part of the \
             eth_simulateV1 or geth Block Override Set"
                .to_string(),
        ));
    }
    let excess_blob_gas = block_overrides.resolved_excess_blob_gas(chain_config, timestamp);
    let fork = chain_config.fork(timestamp);
    let state_overrides = entry
        .state_overrides
        .map(|set| set.into_overrides(fork, vm_type))
        .transpose()?
        .unwrap_or_default();
    Ok(SimulationBlockSpec {
        overrides: SimBlockOverrides {
            number: block_overrides.number,
            time: block_overrides.time,
            gas_limit: block_overrides.gas_limit,
            coinbase: block_overrides.coinbase,
            prev_randao: block_overrides.random,
            base_fee_per_gas: block_overrides.base_fee_per_gas,
            excess_blob_gas,
            difficulty: block_overrides.difficulty,
            withdrawals: block_overrides.withdrawals.unwrap_or_default(),
            beacon_root: block_overrides.beacon_root,
        },
        state_overrides,
        calls: entry.calls,
    })
}

fn simulation_error_to_rpc(error: SimulationError) -> RpcErr {
    let message = error.to_string();
    let code = match &error {
        SimulationError::TooManyBlocks => -38026,
        SimulationError::BlockNumberNotAscending { .. } => -38020,
        SimulationError::TimestampNotAscending { .. } => -38021,
        SimulationError::BlockGasLimitReached { .. } => -38015,
        SimulationError::InvalidTx(validation_error) => validation_error_code(validation_error),
        SimulationError::InvalidParams(_) => -32602,
        SimulationError::ClientLimit(_) => -38026,
        SimulationError::Internal(_) => -32603,
    };
    RpcErr::MethodError {
        code,
        message,
        data: None,
    }
}

/// Spec error codes for transaction validation failures (geth
/// `internal/ethapi/errors.go` `txValidationError`).
fn validation_error_code(error: &TxValidationError) -> i32 {
    match error {
        TxValidationError::NonceMismatch { expected, actual } => {
            if actual < expected {
                -38010 // nonce too low
            } else {
                -38011 // nonce too high
            }
        }
        TxValidationError::NonceIsMax => -38011,
        TxValidationError::InsufficientMaxFeePerGas
        | TxValidationError::InsufficientMaxFeePerBlobGas { .. } => -38012,
        TxValidationError::IntrinsicGasTooLow
        | TxValidationError::IntrinsicGasBelowFloorGasCost => -38013,
        TxValidationError::InsufficientAccountFunds
        | TxValidationError::GasLimitPriceProductOverflow => -38014,
        TxValidationError::SenderNotEOA(_) => -38024,
        TxValidationError::InitcodeSizeExceeded { .. } => -38025,
        TxValidationError::PriorityGreaterThanMaxFeePerGas { .. }
        | TxValidationError::Type3TxPreFork
        | TxValidationError::Type3TxZeroBlobs
        | TxValidationError::Type3TxInvalidBlobVersionedHash
        | TxValidationError::Type3TxBlobCountExceeded { .. }
        | TxValidationError::Type3TxContractCreation
        | TxValidationError::Type4TxPreFork
        | TxValidationError::Type4TxAuthorizationListIsEmpty
        | TxValidationError::Type4TxContractCreation => -32602,
        // The spec's table has no code for the rest (an explicit gas above the EIP-7825
        // cap, say), and geth answers them from `txValidationError`'s default, which is
        // also an internal error.
        _ => -32603,
    }
}

/// The response as it was built before it was serialized straight from the engine's blocks: a
/// tree of the types `eth_getBlockByHash` answers with, flattened by serde. The oracle that
/// [`StreamingSimulatedBlocks`] must match byte for byte.
#[cfg(test)]
mod response_oracle {
    use super::StreamingSimulatedBlocks;
    use crate::{
        types::{
            block::{BlockBodyWrapper, FullBlockBody, RpcBlock},
            receipt::RpcLog,
            transaction::RpcTransaction,
        },
        utils::RpcErr,
    };
    use bytes::Bytes;
    use ethrex_blockchain::simulate::{SimulatedBlock, SimulatedCallError};
    use ethrex_common::{H256, serde_utils};
    use ethrex_crypto::NativeCrypto;
    use ethrex_rlp::encode::RLPEncode;
    use serde::Serialize;

    /// `blocks` serialized the way the oracle does.
    pub(super) fn json(blocks: &StreamingSimulatedBlocks<'_>) -> Result<String, RpcErr> {
        let built = blocks
            .blocks
            .iter()
            .map(|block| build_simulated_block(block.clone(), blocks.full_transactions))
            .collect::<Result<Vec<_>, _>>()?;
        Ok(serde_json::to_string(&built)?)
    }

    #[derive(Debug, Serialize)]
    pub(super) struct RpcSimulatedBlock {
        #[serde(flatten)]
        pub block: RpcBlock,
        pub calls: Vec<SimulateCallResult>,
    }

    #[derive(Debug, Serialize)]
    #[serde(rename_all = "camelCase")]
    pub(super) struct SimulateCallResult {
        /// "0x1" success / "0x0" failure.
        #[serde(with = "serde_utils::bool")]
        pub status: bool,
        #[serde(with = "serde_utils::bytes")]
        pub return_data: Bytes,
        #[serde(with = "serde_utils::u64::hex_str")]
        pub gas_used: u64,
        /// Gas consumed before refunds.
        #[serde(with = "serde_utils::u64::hex_str")]
        pub max_used_gas: u64,
        /// Always serialized; empty for failed calls.
        pub logs: Vec<RpcLog>,
        #[serde(skip_serializing_if = "Option::is_none")]
        pub error: Option<SimulateCallErrorJson>,
    }

    #[derive(Debug, Serialize)]
    pub(super) struct SimulateCallErrorJson {
        pub code: i32,
        pub message: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        pub data: Option<String>,
    }

    pub(super) fn build_simulated_block(
        simulated: SimulatedBlock,
        return_full_transactions: bool,
    ) -> Result<RpcSimulatedBlock, RpcErr> {
        let block_hash = simulated.block.header.hash();
        let block_number = simulated.block.header.number;
        let block_timestamp = simulated.block.header.timestamp;
        let tx_hashes: Vec<H256> = simulated
            .block
            .body
            .transactions
            .iter()
            .map(|tx| tx.hash(&NativeCrypto))
            .collect();

        let mut log_index: u64 = 0;
        let calls = simulated
            .calls
            .into_iter()
            .enumerate()
            .map(|(tx_index, call)| {
                let logs = call
                    .logs
                    .into_iter()
                    .map(|log| {
                        let rpc_log = RpcLog {
                            log: log.into(),
                            log_index,
                            removed: false,
                            transaction_hash: tx_hashes.get(tx_index).copied().unwrap_or_default(),
                            transaction_index: tx_index as u64,
                            block_hash,
                            block_number,
                            block_timestamp,
                        };
                        log_index += 1;
                        rpc_log
                    })
                    .collect();
                SimulateCallResult {
                    status: call.success,
                    return_data: call.return_data,
                    gas_used: call.gas_used,
                    max_used_gas: call.max_used_gas,
                    logs,
                    error: call.error.map(|error| match error {
                        SimulatedCallError::Revert { output } => {
                            let data = format!("0x{}", hex::encode(&output));
                            SimulateCallErrorJson {
                                code: 3,
                                message: "execution reverted".to_string(),
                                data: Some(data),
                            }
                        }
                        SimulatedCallError::Halt { reason } => SimulateCallErrorJson {
                            code: -32015,
                            message: reason,
                            data: None,
                        },
                    }),
                }
            })
            .collect();

        let block = if return_full_transactions {
            // RpcBlock::build recovers senders from signatures, which are zeroed
            // in simulated transactions — build the full body from the engine's
            // out-of-band senders instead.
            let size = simulated.block.length() as u64;
            let transactions = simulated
                .block
                .body
                .transactions
                .into_iter()
                .zip(tx_hashes)
                .enumerate()
                .map(|(index, (tx, hash))| {
                    RpcTransaction::build_with_sender_and_hash(
                        tx,
                        Some(block_number),
                        Some(block_hash),
                        Some(simulated.block.header.timestamp),
                        Some(index),
                        simulated.senders.get(index).copied().unwrap_or_default(),
                        hash,
                    )
                })
                .collect();
            RpcBlock {
                hash: block_hash,
                size,
                header: simulated.block.header,
                body: BlockBodyWrapper::Full(FullBlockBody {
                    transactions,
                    uncles: Vec::new(),
                    withdrawals: simulated.block.body.withdrawals.unwrap_or_default(),
                }),
            }
        } else {
            RpcBlock::build(
                simulated.block.header,
                simulated.block.body,
                block_hash,
                false,
            )?
        };
        Ok(RpcSimulatedBlock { block, calls })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::utils::RpcErrorMetadata;
    use bytes::Bytes;
    use ethrex_common::types::{BlockBody, BlockHeader, Log, Receipt, TxKind};
    use ethrex_common::{Address, U256};
    use serde_json::json;

    fn parse(params: Vec<Value>) -> Result<EthSimulateRequest, RpcErr> {
        EthSimulateRequest::parse(&crate::test_utils::raw_params(&Some(params)))
    }

    fn error_code(err: RpcErr) -> i32 {
        RpcErrorMetadata::from(err).code
    }

    #[test]
    fn parse_defaults_block_to_latest_and_flags_to_false() {
        let is_latest = |request: &EthSimulateRequest| {
            matches!(
                request.block,
                BlockIdentifierOrHash::Identifier(BlockIdentifier::Tag(_))
            )
        };
        let request = parse(vec![json!({"blockStateCalls": [{}]})]).unwrap();
        assert!(is_latest(&request));
        assert!(!request.payload.trace_transfers);
        assert!(!request.payload.validation);
        assert!(!request.payload.return_full_transactions);
        // Explicit null block param behaves like a missing one.
        let request = parse(vec![json!({"blockStateCalls": [{}]}), Value::Null]).unwrap();
        assert!(is_latest(&request));
    }

    #[test]
    fn parse_accepts_tag_number_and_hash_block_params() {
        for block in [
            json!("latest"),
            json!("0x10"),
            json!("0x1234567890123456789012345678901234567890123456789012345678901234"),
            json!({"blockNumber": "0x10"}),
        ] {
            parse(vec![json!({"blockStateCalls": [{}]}), block]).unwrap();
        }
    }

    #[test]
    fn parse_rejects_wrong_arity() {
        assert!(parse(vec![]).is_err());
        assert!(
            parse(vec![
                json!({"blockStateCalls": [{}]}),
                json!("latest"),
                json!("extra")
            ])
            .is_err()
        );
    }

    #[test]
    fn parse_maps_payload_errors_to_invalid_params() {
        // Missing blockStateCalls.
        assert_eq!(error_code(parse(vec![json!({})]).unwrap_err()), -32602);
        // Empty blockStateCalls.
        assert_eq!(
            error_code(parse(vec![json!({"blockStateCalls": []})]).unwrap_err()),
            -32602
        );
        // Unknown payload key.
        assert_eq!(
            error_code(parse(vec![json!({"blockStateCalls": [{}], "bogus": true})]).unwrap_err()),
            -32602
        );
        // Unknown blockStateCall key.
        assert_eq!(
            error_code(parse(vec![json!({"blockStateCalls": [{"bogus": true}]})]).unwrap_err()),
            -32602
        );
    }

    #[test]
    fn parse_rejects_too_many_block_state_calls() {
        let entries: Vec<Value> = (0..257).map(|_| json!({})).collect();
        let err = parse(vec![json!({"blockStateCalls": entries})]).unwrap_err();
        assert_eq!(error_code(err), -38026);
    }

    #[test]
    fn parse_rejects_too_many_calls() {
        let calls = vec![json!({}); MAX_SIMULATE_CALLS_PER_BLOCK + 1];
        let err = parse(vec![json!({"blockStateCalls": [{"calls": calls}]})]).unwrap_err();
        assert_eq!(error_code(err), -38026);

        let err = parse(vec![json!({"blockStateCalls": [
            {"calls": vec![json!({}); MAX_SIMULATE_CALLS_PER_BLOCK]},
            {"calls": vec![json!({}); MAX_SIMULATE_CALLS_PER_BLOCK]},
            {"calls": [{}]},
        ]})])
        .unwrap_err();
        assert_eq!(error_code(err), -38026);
    }

    #[test]
    fn overrides_use_each_blocks_effective_timestamp() {
        let destination = Address::repeat_byte(0xaa);
        let state_overrides = serde_json::from_value(json!({
            "0x000000000000000000000000000000000000000b": {
                "movePrecompileToAddress": destination,
            }
        }))
        .unwrap();
        let entries = vec![
            BlockStateCall {
                block_overrides: Some(BlockOverrideSet {
                    time: Some(988),
                    ..Default::default()
                }),
                ..Default::default()
            },
            BlockStateCall {
                state_overrides: Some(state_overrides),
                ..Default::default()
            },
        ];
        let base = BlockHeader {
            timestamp: 976,
            ..Default::default()
        };
        let chain_config = ChainConfig {
            cancun_time: Some(0),
            prague_time: Some(1000),
            ..Default::default()
        };
        let specs = block_state_calls_to_specs(entries, &base, &chain_config, VMType::L1)
            .expect("the second block is at Prague activation");
        assert_eq!(
            specs[1].state_overrides[&Address::from_low_u64_be(0x0b)].move_precompile_to,
            Some(destination)
        );
    }

    #[test]
    fn parse_call_objects_with_missing_fields() {
        // `{}` and from-only call objects are valid; missing `to` is a create.
        let request = parse(vec![json!({"blockStateCalls": [{"calls": [
            {},
            {"from": "0xc000000000000000000000000000000000000000"},
            {"input": "0x00"},
            {"data": "0x00"},
        ]}]})])
        .unwrap();
        let calls = &request.payload.block_state_calls[0].calls;
        assert_eq!(calls.len(), 4);
        assert!(matches!(calls[0].to, TxKind::Create));
        assert_eq!(calls[0].from, Address::zero());
        assert_eq!(calls[2].input, calls[3].input);
    }

    #[test]
    fn simulate_error_codes_map_to_spec() {
        assert_eq!(
            error_code(simulation_error_to_rpc(SimulationError::TooManyBlocks)),
            -38026
        );
        assert_eq!(
            error_code(simulation_error_to_rpc(SimulationError::ClientLimit(
                "preview branch overlay budget of 1 bytes exceeded".to_string()
            ))),
            -38026
        );
        assert_eq!(
            error_code(simulation_error_to_rpc(
                SimulationError::BlockNumberNotAscending { given: 1, prev: 2 }
            )),
            -38020
        );
        assert_eq!(
            error_code(simulation_error_to_rpc(
                SimulationError::TimestampNotAscending { given: 1, prev: 2 }
            )),
            -38021
        );
        assert_eq!(
            error_code(simulation_error_to_rpc(
                SimulationError::BlockGasLimitReached {
                    requested: 2,
                    remaining: 1
                }
            )),
            -38015
        );
        assert_eq!(
            error_code(simulation_error_to_rpc(SimulationError::InvalidTx(
                TxValidationError::NonceMismatch {
                    expected: 5,
                    actual: 1
                }
            ))),
            -38010
        );
        assert_eq!(
            error_code(simulation_error_to_rpc(SimulationError::InvalidTx(
                TxValidationError::NonceMismatch {
                    expected: 1,
                    actual: 5
                }
            ))),
            -38011
        );
        assert_eq!(
            error_code(simulation_error_to_rpc(SimulationError::InvalidTx(
                TxValidationError::InsufficientMaxFeePerGas
            ))),
            -38012
        );
        assert_eq!(
            error_code(simulation_error_to_rpc(SimulationError::InvalidTx(
                TxValidationError::IntrinsicGasTooLow
            ))),
            -38013
        );
        assert_eq!(
            error_code(simulation_error_to_rpc(SimulationError::InvalidTx(
                TxValidationError::InsufficientAccountFunds
            ))),
            -38014
        );
    }

    /// Exact-JSON tripwire for the block's fields written inline next to `calls`: a
    /// change in the serialized shape of simulate results should fail here, not in hive.
    #[test]
    fn serialize_simulated_block_shape() {
        let header = BlockHeader {
            number: 101,
            timestamp: 1012,
            gas_limit: 30_000_000,
            base_fee_per_gas: Some(0),
            ..Default::default()
        };
        let body = BlockBody {
            transactions: vec![],
            ommers: vec![],
            withdrawals: None,
        };
        let block = Block::new(header, body);
        let hash = block.header.hash();
        let simulated = SimulatedBlock {
            block,
            block_hash: hash,
            receipts: Vec::<Receipt>::new(),
            calls: vec![
                SimulatedCallResult {
                    success: true,
                    return_data: Bytes::new(),
                    gas_used: 21000,
                    max_used_gas: 21000,
                    logs: vec![Log {
                        address: Address::repeat_byte(0xee),
                        topics: vec![H256::zero()],
                        data: Bytes::from_static(&[0x01]),
                    }],
                    error: None,
                },
                SimulatedCallResult {
                    success: false,
                    return_data: Bytes::new(),
                    gas_used: 30000,
                    max_used_gas: 30000,
                    logs: vec![],
                    error: Some(SimulatedCallError::Revert {
                        output: Bytes::from_static(&[0xab, 0xcd]),
                    }),
                },
            ],
            senders: vec![Address::zero(), Address::zero()],
        };
        let value = serde_json::to_value(StreamingSimulatedBlocks {
            blocks: &[simulated],
            full_transactions: false,
        })
        .unwrap();
        let value = &value[0];

        // Block fields are flattened at the top level.
        assert_eq!(value["number"], json!("0x65"));
        assert_eq!(value["hash"], json!(format!("{hash:#x}")));
        assert!(value["transactions"].is_array());
        // Success call: status/gas/maxUsedGas/logs with blockTimestamp.
        let success = &value["calls"][0];
        assert_eq!(success["status"], json!("0x1"));
        assert_eq!(success["gasUsed"], json!("0x5208"));
        assert_eq!(success["maxUsedGas"], json!("0x5208"));
        assert_eq!(success["returnData"], json!("0x"));
        assert!(success.get("error").is_none());
        let log = &success["logs"][0];
        assert_eq!(log["logIndex"], json!("0x0"));
        assert_eq!(log["transactionIndex"], json!("0x0"));
        assert_eq!(log["blockNumber"], json!("0x65"));
        assert_eq!(log["blockTimestamp"], json!("0x3f4"));
        assert_eq!(log["removed"], json!(false));
        // Failed call: status 0x0, empty logs, revert error with data.
        let failure = &value["calls"][1];
        assert_eq!(failure["status"], json!("0x0"));
        assert_eq!(failure["logs"], json!([]));
        assert_eq!(failure["error"]["code"], json!(3));
        assert_eq!(failure["error"]["data"], json!("0xabcd"));
    }

    /// A transaction of each type with a fee market and lists, every quantity at its longest.
    fn longest_transactions() -> Vec<Transaction> {
        use ethrex_common::types::{
            AuthorizationTuple, EIP2930Transaction, EIP4844Transaction, EIP7702Transaction,
            LegacyTransaction,
        };
        let to = Address::repeat_byte(0xff);
        let hash = H256::repeat_byte(0xff);
        let access_list = vec![(to, vec![hash; 3]), (to, vec![])];
        let data = Bytes::from(vec![0xff; 300]);
        vec![
            Transaction::LegacyTransaction(LegacyTransaction {
                nonce: u64::MAX,
                gas_price: U256::MAX,
                gas: u64::MAX,
                to: TxKind::Call(to),
                value: U256::MAX,
                data: data.clone(),
                v: U256::MAX,
                r: U256::MAX,
                s: U256::MAX,
                ..Default::default()
            }),
            Transaction::EIP2930Transaction(EIP2930Transaction {
                chain_id: u64::MAX,
                nonce: u64::MAX,
                gas_price: U256::MAX,
                gas_limit: u64::MAX,
                to: TxKind::Create,
                value: U256::MAX,
                data: data.clone(),
                access_list: access_list.clone(),
                signature_y_parity: U256::one(),
                signature_r: U256::MAX,
                signature_s: U256::MAX,
                ..Default::default()
            }),
            Transaction::EIP4844Transaction(EIP4844Transaction {
                chain_id: u64::MAX,
                nonce: u64::MAX,
                max_priority_fee_per_gas: U256::MAX,
                max_fee_per_gas: U256::MAX,
                gas: u64::MAX,
                to,
                value: U256::MAX,
                data: data.clone(),
                access_list: access_list.clone(),
                max_fee_per_blob_gas: U256::MAX,
                blob_versioned_hashes: vec![hash; 9],
                signature_y_parity: U256::one(),
                signature_r: U256::MAX,
                signature_s: U256::MAX,
                ..Default::default()
            }),
            Transaction::EIP7702Transaction(EIP7702Transaction {
                chain_id: u64::MAX,
                nonce: u64::MAX,
                max_priority_fee_per_gas: U256::MAX,
                max_fee_per_gas: U256::MAX,
                gas_limit: u64::MAX,
                to,
                value: U256::MAX,
                data,
                access_list,
                authorization_list: vec![
                    AuthorizationTuple {
                        chain_id: U256::MAX,
                        address: to,
                        nonce: u64::MAX,
                        y_parity: U256::MAX,
                        r_signature: U256::MAX,
                        s_signature: U256::MAX,
                    };
                    3
                ],
                signature_y_parity: U256::one(),
                signature_r: U256::MAX,
                signature_s: U256::MAX,
                ..Default::default()
            }),
        ]
    }

    /// Calls that succeed without logs and with small and large ones, revert and halt.
    fn call_results() -> Vec<SimulatedCallResult> {
        let result = |logs: Vec<Log>, error: Option<SimulatedCallError>| SimulatedCallResult {
            success: error.is_none(),
            return_data: Bytes::from(vec![0xab; if error.is_none() { 40 } else { 0 }]),
            gas_used: u64::MAX,
            max_used_gas: u64::MAX,
            logs,
            error,
        };
        let log = |topics: usize, data: usize| Log {
            address: Address::repeat_byte(0xff),
            topics: vec![H256::repeat_byte(0xff); topics],
            data: Bytes::from(vec![0xff; data]),
        };
        vec![
            result(vec![], None),
            result(vec![log(0, 0), log(4, 500)], None),
            result(
                vec![],
                Some(SimulatedCallError::Revert {
                    output: Bytes::from(vec![0xcd; 100]),
                }),
            ),
            result(
                vec![],
                Some(SimulatedCallError::Halt {
                    reason: "out of gas".to_string(),
                }),
            ),
        ]
    }

    fn simulated_block(
        header: &BlockHeader,
        transactions: Vec<Transaction>,
        withdrawals: Option<Vec<ethrex_common::types::Withdrawal>>,
        calls: Vec<SimulatedCallResult>,
    ) -> SimulatedBlock {
        SimulatedBlock {
            block_hash: header.hash(),
            senders: (0..transactions.len() as u64)
                .map(|index| Address::from_low_u64_be(u64::MAX - index))
                .collect(),
            block: Block::new(
                header.clone(),
                BlockBody {
                    transactions,
                    ommers: vec![],
                    withdrawals,
                },
            ),
            receipts: vec![],
            calls,
        }
    }

    /// The response SHALL be, byte for byte, what serializing the block, its header and its
    /// body flattened gave: for a header of every fork, with full transactions of every type
    /// and hashes, with absent, empty and present withdrawals, for calls that succeed without
    /// logs and with many, revert and halt, and for several blocks and none; and it SHALL be
    /// written without growing the buffer sized for it.
    #[test]
    fn streamed_blocks_match_the_flattened_response() {
        use crate::response::RpcOutput;
        use crate::types::block::test::{headers_of_each_fork, transaction_of_each_type};
        use ethrex_common::types::Withdrawal;

        let withdrawal = Withdrawal {
            index: u64::MAX,
            validator_index: u64::MAX,
            address: Address::repeat_byte(0xff),
            amount: u64::MAX,
        };
        let bodies = [
            (0..0).map(transaction_of_each_type).collect(),
            (0..7).map(transaction_of_each_type).collect(),
            longest_transactions(),
        ];
        let mut chains = vec![vec![]];
        for header in headers_of_each_fork() {
            for withdrawals in [None, Some(vec![]), Some(vec![withdrawal.clone(); 2])] {
                let blocks = bodies.iter().flat_map(|transactions| {
                    // Fewer calls than transactions, and more: the logs of a call without a
                    // transaction still count.
                    [
                        vec![],
                        call_results(),
                        [call_results(), call_results()].concat(),
                    ]
                    .map(|calls| {
                        simulated_block(&header, transactions.clone(), withdrawals.clone(), calls)
                    })
                });
                chains.push(blocks.collect());
            }
        }
        for blocks in &chains {
            for full_transactions in [false, true] {
                let answer = StreamingSimulatedBlocks {
                    blocks,
                    full_transactions,
                };
                let expected = response_oracle::json(&answer).unwrap();
                assert_eq!(serde_json::to_string(&answer).unwrap(), expected);

                let estimate = answer.json_len_estimate();
                assert!(
                    expected.len() <= estimate,
                    "{} bytes in a buffer of {estimate}",
                    expected.len()
                );
                let RpcOutput::Raw(raw) =
                    RpcOutput::serialize_with_capacity(&answer, estimate).unwrap()
                else {
                    panic!("serialized as bytes");
                };
                assert_eq!(raw.as_ref(), expected.as_bytes());
            }
        }

        let logged: Vec<Value> = serde_json::from_str(
            &response_oracle::json(&StreamingSimulatedBlocks {
                blocks: &chains[1][5..6],
                full_transactions: false,
            })
            .unwrap(),
        )
        .unwrap();
        let indexes: Vec<&Value> = logged[0]["calls"]
            .as_array()
            .unwrap()
            .iter()
            .flat_map(|call| call["logs"].as_array().unwrap())
            .map(|log| &log["logIndex"])
            .collect();
        assert_eq!(indexes, ["0x0", "0x1", "0x2", "0x3"]);
    }

    /// Each transaction, whole or as its hash, and each call's result SHALL add to the
    /// estimated length at least what it adds to the serialized one, so that a block of many
    /// does not outgrow the room its fixed fields leave.
    #[test]
    fn length_estimates_cover_what_each_part_adds() {
        let measure = |transactions: Vec<Transaction>, calls, full_transactions| {
            let header = BlockHeader {
                number: u64::MAX,
                ..Default::default()
            };
            let answer = StreamingSimulatedBlocks {
                blocks: &[simulated_block(&header, transactions, None, calls)],
                full_transactions,
            };
            let written = serde_json::to_vec(&answer).unwrap().len();
            (written, answer.json_len_estimate())
        };
        // The second of two, which has a comma before it.
        let assert_covered = |one: (usize, usize), two: (usize, usize), part: &str| {
            let (written, estimated) = (two.0 - one.0, two.1 - one.1);
            assert!(
                written <= estimated,
                "{part} adds {written} bytes, estimated {estimated}"
            );
        };
        for transaction in longest_transactions() {
            for full in [false, true] {
                let of = |count| measure(vec![transaction.clone(); count], vec![], full);
                let part = format!("full: {full}, {:?}", transaction.tx_type());
                assert_covered(of(1), of(2), &part);
            }
        }
        for call in call_results() {
            let of = |count| measure(vec![], vec![call.clone(); count], false);
            assert_covered(of(1), of(2), &format!("{call:?}"));
        }
    }

    #[test]
    fn block_override_aliases_parse() {
        let set: BlockOverrideSet = serde_json::from_value(json!({
            "feeRecipient": "0x000000000000000000000000000000000000beef",
            "prevRandao": "0x000000000000000000000000000000000000000000000000000000000000dead",
            "blobBaseFee": "0x100",
            "withdrawals": [],
        }))
        .unwrap();
        assert!(set.coinbase.is_some());
        assert!(set.random.is_some());
        assert!(set.blob_base_fee_per_gas.is_some());
        assert_eq!(set.withdrawals.as_deref(), Some(&[][..]));
        assert!(!set.is_empty());
    }

    #[test]
    fn block_state_calls_to_specs_rejects_timestamp_overflow_with_invalid_params() {
        let base_header = BlockHeader {
            number: 1,
            timestamp: 1_000,
            ..Default::default()
        };
        let chain_config = ChainConfig::default();

        // Block 1 sets time = u64::MAX - 5, block 2 omits time (+12 overflows u64).
        let req = parse(vec![json!({
            "blockStateCalls": [
                {"blockOverrides": {"time": format!("{:#x}", u64::MAX - 5)}},
                {}
            ]
        })])
        .unwrap();
        let err = block_state_calls_to_specs(
            req.payload.block_state_calls,
            &base_header,
            &chain_config,
            VMType::L1,
        )
        .unwrap_err();
        assert_eq!(error_code(err), -32602);

        // Gap-block overflow: block 1 sets time = u64::MAX - 5, block 2 jumps to number 4.
        let req = parse(vec![json!({
            "blockStateCalls": [
                {"blockOverrides": {"time": format!("{:#x}", u64::MAX - 5)}},
                {"blockOverrides": {"number": "0x4", "time": format!("{:#x}", u64::MAX)}}
            ]
        })])
        .unwrap();
        let err = block_state_calls_to_specs(
            req.payload.block_state_calls,
            &base_header,
            &chain_config,
            VMType::L1,
        )
        .unwrap_err();
        assert_eq!(error_code(err), -32602);
    }
}

/// End-to-end scenarios ported from the execution-apis `eth_simulateV1` `.io`
/// corpus, adapted to the `fixtures/genesis/l1.json` in-memory chain (the
/// hive fixtures use a pre-merge genesis ethrex cannot import, so responses
/// are asserted by JSON path rather than whole-body equality).
#[cfg(test)]
mod integration_tests {
    use crate::rpc::map_http_requests;
    use crate::test_utils::{default_context_with_storage, setup_store};
    use crate::utils::{RpcErr, RpcErrorMetadata, RpcRequest};
    use serde_json::{Value, json};

    /// Funded EOA from fixtures/genesis/l1.json (10^9 ETH).
    const RICH: &str = "0x00000a8d3f37af8def18832962ee008d8dca4f7b";
    /// Fresh addresses with no genesis state.
    const FRESH_A: &str = "0xc000000000000000000000000000000000000000";
    const FRESH_B: &str = "0xc100000000000000000000000000000000000000";

    /// Runs against the Amsterdam-activated genesis, for EIP-8037 / EIP-7928 behaviour.
    async fn simulate_amsterdam(params: Value) -> Result<Value, RpcErr> {
        let storage = crate::test_utils::setup_store_amsterdam().await;
        let context = default_context_with_storage(storage).await;
        let request: RpcRequest = serde_json::from_value(json!({
            "jsonrpc": "2.0", "id": 1, "method": "eth_simulateV1", "params": params,
        }))
        .unwrap();
        map_http_requests(&request, context.clone()).await
    }

    /// Two calls that both create state: one writes a fresh storage slot, one creates a
    /// fresh account. Used to compare the block's `gasUsed` against the naive sum.
    fn state_creating_calls() -> Value {
        json!([{
            "blockStateCalls": [{
                // SSTORE(key=2, value=1): creates a storage slot, so state gas > 0.
                "stateOverrides": { FRESH_A: { "code": "0x6001600255" } },
                "calls": [
                    {"from": RICH, "to": FRESH_A, "gas": "0x100000"},
                    {"from": RICH, "to": FRESH_B, "value": "0x1", "gas": "0x100000"},
                ],
            }],
        }, "latest"])
    }

    /// Two calls under a 400_000 block gas limit, sized so the second fits the two
    /// EIP-8037 dimensions but not the pre-Amsterdam single budget.
    fn two_call_budget_request() -> Value {
        json!([{
            "blockStateCalls": [{
                "blockOverrides": { "gasLimit": "0x61a80" },
                "stateOverrides": { FRESH_A: { "code": "0x6001600255" } },
                "calls": [
                    {"from": RICH, "to": FRESH_A, "gas": "0x30d40"},
                    {"from": RICH, "to": FRESH_B, "value": "0x1", "gas": "0x46cd0"},
                ],
            }],
        }, "latest"])
    }

    fn block_and_call_gas(result: &Value) -> (u64, u64) {
        let block = &result.as_array().unwrap()[0];
        let hex = |v: &Value| {
            u64::from_str_radix(v.as_str().unwrap().trim_start_matches("0x"), 16).unwrap()
        };
        let block_gas = hex(&block["gasUsed"]);
        let call_sum = block["calls"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| hex(&c["gasUsed"]))
            .sum();
        (block_gas, call_sum)
    }

    async fn simulate(params: Value) -> Result<Value, RpcErr> {
        simulate_with_gas_cap(params, crate::DEFAULT_RPC_GAS_CAP).await
    }

    /// Like `simulate`, on a node started with `--rpc.gascap <rpc_gas_cap>`.
    async fn simulate_with_gas_cap(params: Value, rpc_gas_cap: u64) -> Result<Value, RpcErr> {
        let storage = setup_store().await;
        let mut context = default_context_with_storage(storage).await;
        context.rpc_gas_cap = rpc_gas_cap;
        let request: RpcRequest = serde_json::from_value(json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "eth_simulateV1",
            "params": params,
        }))
        .unwrap();
        map_http_requests(&request, context.clone()).await
    }

    fn error_code(err: RpcErr) -> i32 {
        RpcErrorMetadata::from(err).code
    }

    /// A response longer than a whole batch may be is refused, though what it would be written
    /// from, half as long, is within the simulation's own limit.
    #[tokio::test]
    async fn a_response_past_the_batch_budget_is_refused() {
        // RETURN of the first MiB of memory, two characters a byte once written.
        let simulate = |calls: usize| {
            let call = json!({"from": RICH, "to": FRESH_A, "gas": "0x400000"});
            let params = json!([{
                "blockStateCalls": [{
                    "blockOverrides": { "gasLimit": "0x3b9aca00" },
                    "stateOverrides": { FRESH_A: { "code": "0x621000006000f3" } },
                    "calls": vec![call; calls],
                }],
            }, "latest"]);
            simulate_with_gas_cap(params, 0)
        };
        let result = simulate(2).await.unwrap();
        let data = result[0]["calls"][1]["returnData"].as_str().unwrap();
        assert_eq!(data.len(), 2 + (2 << 20));
        assert_eq!(error_code(simulate(32).await.unwrap_err()), -38026);
    }

    /// Bytecode clearing storage slots 1..=n (`PUSH1 0; PUSH1 s; SSTORE` each, then
    /// STOP), with those slots pre-set to 1 by a state override. Mirrors geth's
    /// `clearSlots` helper in `core/eip8037_test.go`, so the gas figures below can be
    /// compared against the assertions geth makes on its own implementation.
    fn clear_slots(n: u8) -> (String, Value) {
        let mut code = String::from("0x");
        let mut state = serde_json::Map::new();
        for slot in 1..=n {
            // PUSH1 0x00; PUSH1 slot; SSTORE
            code.push_str(&format!("600060{slot:02x}55"));
            state.insert(format!("0x{slot:064x}"), json!(format!("0x{:064x}", 1)));
        }
        code.push_str("00"); // STOP
        (code, Value::Object(state))
    }

    /// `maxUsedGas` is the pre-refund figure, so a refunded call must report more of it
    /// than `gasUsed`, and with the refund hitting the EIP-3529 cap the two are related
    /// exactly by that cap. This is geth's own `TestRefundCappedAt20Percent` assertion
    /// (`core/eip8037_test.go`) applied through `eth_simulateV1`, and it pins the
    /// pre-Amsterdam reconstruction `gas_spent + gas_refunded` -- the report carries no
    /// pre-refund field before EIP-7778, so that sum is the only route to it.
    #[tokio::test]
    async fn max_used_gas_is_the_pre_refund_figure() {
        let (code, state) = clear_slots(3);
        let result = simulate(json!([{
            "blockStateCalls": [{
                "stateOverrides": { FRESH_A: { "code": code, "state": state } },
                "calls": [{"from": RICH, "to": FRESH_A, "gas": "0x100000"}],
            }],
        }, "latest"]))
        .await
        .unwrap();
        let call = &result.as_array().unwrap()[0]["calls"][0];
        let hex = |v: &Value| {
            u64::from_str_radix(v.as_str().unwrap().trim_start_matches("0x"), 16).unwrap()
        };
        let (gas_used, max_used) = (hex(&call["gasUsed"]), hex(&call["maxUsedGas"]));
        assert!(
            max_used > gas_used,
            "a refunded call must report maxUsedGas {max_used} above gasUsed {gas_used}"
        );
        // EIP-3529: refund is capped at a fifth of the pre-refund gas, and 3 cleared
        // slots (3 x 4800) exceed that cap, so the cap is what is applied.
        assert_eq!(
            gas_used,
            max_used - max_used / 5,
            "gasUsed should be maxUsedGas less the capped refund"
        );
    }

    /// The EIP-7623 calldata floor case, where ethrex and geth/reth part company.
    /// geth reports `max(pre_refund, floor)` (`settleGas`'s `peakUsed`) and reth
    /// `total_gas_spent().max(floor_gas())`; ethrex reconstructs `gas_spent +
    /// gas_refunded`, and once the floor binds `gas_spent` is the floor, so the refund
    /// is added on top of it instead of being absorbed by it.
    ///
    /// Pinned rather than fixed: before EIP-7778 the report sets `gas_used ==
    /// gas_spent`, so the pre-refund figure is not recoverable here at all once the
    /// floor has replaced it. Closing this needs that figure surfaced on
    /// `ExecutionReport`. The assertion below is the current behaviour; if it starts
    /// failing because `maxUsedGas` dropped to the floor, that gap was closed and this
    /// test should become an equality against `floor`.
    #[tokio::test]
    async fn max_used_gas_over_reports_when_the_calldata_floor_binds() {
        let (code, state) = clear_slots(1);
        // 1000 zero calldata bytes: EIP-7623 floor = 21000 + 10 * 1000 tokens = 31000,
        // which exceeds what this cheap call spends after its refund.
        let data = format!("0x{}", "00".repeat(1000));
        let result = simulate(json!([{
            "blockStateCalls": [{
                "stateOverrides": { FRESH_A: { "code": code, "state": state } },
                "calls": [{"from": RICH, "to": FRESH_A, "gas": "0x100000", "input": data}],
            }],
        }, "latest"]))
        .await
        .unwrap();
        let call = &result.as_array().unwrap()[0]["calls"][0];
        let hex = |v: &Value| {
            u64::from_str_radix(v.as_str().unwrap().trim_start_matches("0x"), 16).unwrap()
        };
        let (gas_used, max_used) = (hex(&call["gasUsed"]), hex(&call["maxUsedGas"]));
        const FLOOR: u64 = 21_000 + 10 * 1_000;
        const SSTORE_CLEAR_REFUND: u64 = 4_800;
        assert_eq!(
            gas_used, FLOOR,
            "the EIP-7623 floor should have replaced the post-refund gas"
        );
        // This call's pre-refund gas (~30_006) is under the floor, so geth's
        // `max(pre_refund, floor)` and reth's `total_gas_spent().max(floor_gas())`
        // both come out at FLOOR. ethrex adds the refund on top of the floor instead.
        assert_eq!(
            max_used,
            FLOOR + SSTORE_CLEAR_REFUND,
            "known divergence: geth and reth both report {FLOOR} here"
        );
    }

    #[tokio::test]
    async fn simple_transfer_with_balance_override() {
        // `ethSimulate-simple.io`: fund a fresh account via stateOverrides,
        // then transfer out of it.
        let result = simulate(json!([{
            "blockStateCalls": [{
                "stateOverrides": {FRESH_A: {"balance": "0xde0b6b3a7640000"}},
                "calls": [{"from": FRESH_A, "to": FRESH_B, "value": "0x1"}],
            }],
        }, "latest"]))
        .await
        .unwrap();
        let blocks = result.as_array().unwrap();
        assert_eq!(blocks.len(), 1);
        // Genesis is block 0, so the simulated block is 1.
        assert_eq!(blocks[0]["number"], json!("0x1"));
        let call = &blocks[0]["calls"][0];
        assert_eq!(call["status"], json!("0x1"));
        assert_eq!(call["gasUsed"], json!("0x5208"));
        assert_eq!(call["maxUsedGas"], json!("0x5208"));
        assert_eq!(call["returnData"], json!("0x"));
        assert_eq!(call["logs"], json!([]));
        // Hash-only transactions by default.
        assert!(blocks[0]["transactions"][0].is_string());
    }

    /// The bytes `eth_simulateV1` answers with on the public endpoints SHALL be the
    /// typed result's serialization, byte for byte, and those of the flattened response the
    /// same simulation gave, for single and gap-filled block chains, with hashes or full
    /// transactions, with validation on or off.
    #[tokio::test]
    async fn owned_simulation_bytes_match_the_typed_result() {
        use crate::response::RpcOutput;
        use crate::rpc::{RpcHandler, TypedRpcHandler};
        let storage = setup_store().await;
        let context = default_context_with_storage(storage).await;
        let payloads = [
            json!([{"blockStateCalls": [{}]}, "latest"]),
            json!([{
                "blockStateCalls": [
                    {
                        "stateOverrides": {FRESH_A: {"balance": "0xde0b6b3a7640000"}},
                        "calls": [{"from": FRESH_A, "to": FRESH_B, "value": "0x1"}],
                    },
                    {"blockOverrides": {"number": "0x5"}},
                    {"calls": [{"from": RICH, "to": FRESH_B, "value": "0x2"}]},
                ],
                "returnFullTransactions": true,
                "traceTransfers": true,
            }, "latest"]),
            json!([{
                "blockStateCalls": [{
                    "calls": [{
                        "from": RICH, "to": FRESH_A, "value": "0x3",
                        "maxFeePerGas": "0xe8d4a51000", "maxPriorityFeePerGas": "0x1",
                    }],
                }],
                "validation": true,
            }, "latest"]),
        ];
        for params in payloads {
            let request: RpcRequest = serde_json::from_value(json!({
                "jsonrpc": "2.0", "id": 1, "method": "eth_simulateV1", "params": params,
            }))
            .unwrap();
            let owned = super::EthSimulateRequest::call_owned(&request, &context)
                .await
                .unwrap();
            let RpcOutput::Raw(owned) = owned else {
                panic!("the simulation must be answered with its serialized blocks");
            };
            let typed = super::EthSimulateRequest::parse(&request.params)
                .unwrap()
                .handle_typed(&context)
                .await
                .unwrap();
            assert_eq!(
                owned.as_ref(),
                serde_json::to_vec(&typed).unwrap().as_slice(),
                "{params}"
            );
            let flattened = super::EthSimulateRequest::parse(&request.params)
                .unwrap()
                .simulate(context.clone(), super::response_oracle::json)
                .await
                .unwrap();
            assert_eq!(owned.as_ref(), flattened.as_bytes(), "{params}");
        }
    }

    /// Eight chained blocks, each overriding the storage of a contract in another way before
    /// writing to it, followed by a logging value transfer, a call that logs and reverts, and a
    /// read of the parent's hash.
    #[cfg(feature = "ethrexdb")]
    fn overriding_blocks(validation: bool) -> Value {
        const STORE: &str = "0xc200000000000000000000000000000000000000";
        const LOG: &str = "0xc300000000000000000000000000000000000000";
        const REVERT: &str = "0xc400000000000000000000000000000000000000";
        const BLOCK_HASH: &str = "0xc500000000000000000000000000000000000000";
        let word = |n: u64| format!("0x{n:064x}");
        let slots = |entries: &[(u64, u64)]| -> Value {
            entries
                .iter()
                .map(|(slot, value)| (word(*slot), json!(word(*value))))
                .collect::<serde_json::Map<_, _>>()
                .into()
        };
        let call = |to: &str, value: u64, input: String| {
            let mut call = json!({
                "from": RICH, "to": to, "gas": "0x30d40",
                "value": format!("{value:#x}"), "input": input,
            });
            if validation {
                call["maxFeePerGas"] = json!("0xe8d4a51000");
                call["maxPriorityFeePerGas"] = json!("0x1");
            }
            call
        };
        let blocks: Vec<Value> = [
            (json!({"state": slots(&[(5, 5)])}), (6, 6)),
            (json!({"stateDiff": slots(&[(7, 7)])}), (5, 0)),
            (json!({"stateDiff": slots(&[(6, 0), (8, 8)])}), (1, 1)),
            (json!({"stateDiff": slots(&[(8, 0)])}), (7, 0)),
            (json!({"state": {}}), (2, 2)),
            (json!({"stateDiff": slots(&[(2, 0), (3, 0)])}), (2, 3)),
            (json!({"state": slots(&[(8, 8)])}), (8, 0)),
            (json!({"balance": "0x9"}), (9, 9)),
        ]
        .into_iter()
        .enumerate()
        .map(|(parent, (mut store, (slot, value)))| {
            // SSTORE(calldata[0..32], calldata[32..64]).
            store["code"] = json!("0x6020356000355500");
            json!({
                "stateOverrides": {
                    STORE: store,
                    // LOG2 of the caller and the value; LOG1 then REVERT; BLOCKHASH.
                    LOG: {"code": "0x343360006000a200"},
                    REVERT: {"code": "0x607760006000a160206000fd"},
                    BLOCK_HASH: {"code": "0x6000354060005260206000f3"},
                },
                "calls": [
                    call(STORE, 0, format!("{}{:064x}", word(slot), value)),
                    call(LOG, 3, "0x".to_string()),
                    call(REVERT, 0, "0x".to_string()),
                    call(BLOCK_HASH, 0, word(parent as u64)),
                ],
            })
        })
        .collect();
        json!(blocks)
    }

    /// The bytes answered for eight blocks of storage overrides, writes, logs, reverts and
    /// `BLOCKHASH` reads SHALL be the same from a node on EthrexDB, whose preview branch
    /// computes the roots, as from one on tries, with and without validation, traced
    /// transfers and full transactions.
    #[cfg(feature = "ethrexdb")]
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn simulation_bytes_from_ethrexdb_match_the_ones_from_tries() {
        use crate::response::RpcOutput;
        use ethrex_storage::{EngineType, Store};

        let dir = tempfile::tempdir().unwrap();
        let mut inline = Store::new(dir.path(), EngineType::EthrexDbHybrid).unwrap();
        let genesis = include_str!("../../../../fixtures/genesis/l1.json");
        inline
            .add_initial_state(serde_json::from_str(genesis).unwrap())
            .await
            .unwrap();
        assert!(inline.is_inline_merkle_v2());
        let inline = default_context_with_storage(inline).await;
        let tries = default_context_with_storage(setup_store().await).await;
        for options in 0..8 {
            let [validation, trace_transfers, full] = [1, 2, 4].map(|bit| options & bit != 0);
            let request: RpcRequest = serde_json::from_value(json!({
                "jsonrpc": "2.0", "id": 1, "method": "eth_simulateV1", "params": [{
                    "blockStateCalls": overriding_blocks(validation),
                    "validation": validation,
                    "traceTransfers": trace_transfers,
                    "returnFullTransactions": full,
                }, "latest"],
            }))
            .unwrap();
            let mut answers = Vec::new();
            for context in [&tries, &inline] {
                let RpcOutput::Raw(bytes) =
                    super::EthSimulateRequest::call_owned(&request, context)
                        .await
                        .unwrap()
                else {
                    panic!("the simulation must be answered with its serialized blocks");
                };
                answers.push(String::from_utf8(bytes.to_vec()).unwrap());
            }
            assert_eq!(answers[0], answers[1], "options {options:03b}");

            let blocks: Vec<Value> = serde_json::from_str(&answers[0]).unwrap();
            assert_eq!(blocks.len(), 8);
            for (index, block) in blocks.iter().enumerate() {
                let statuses: Vec<&Value> = block["calls"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|call| &call["status"])
                    .collect();
                assert_eq!(statuses, ["0x1", "0x1", "0x0", "0x1"], "block {index}");
                assert_eq!(block["calls"][3]["returnData"], block["parentHash"]);
                assert_eq!(block["transactions"][0].is_object(), full);
                let logs = block["calls"][1]["logs"].as_array().unwrap().len();
                assert_eq!(logs, if trace_transfers { 2 } else { 1 });
                if index > 0 {
                    assert_eq!(block["parentHash"], blocks[index - 1]["hash"]);
                    assert_ne!(block["stateRoot"], blocks[index - 1]["stateRoot"]);
                }
            }
        }
    }

    #[tokio::test]
    async fn empty_block_state_call_produces_empty_block() {
        // `ethSimulate-empty.io`.
        let result = simulate(json!([{"blockStateCalls": [{}]}, "latest"]))
            .await
            .unwrap();
        let blocks = result.as_array().unwrap();
        assert_eq!(blocks.len(), 1);
        assert_eq!(blocks[0]["calls"], json!([]));
        assert_eq!(blocks[0]["transactions"], json!([]));
        assert_eq!(blocks[0]["gasUsed"], json!("0x0"));
    }

    #[tokio::test]
    async fn block_numbers_must_ascend() {
        // `ethSimulate-block-num-order-38020.io`.
        let err = simulate(json!([{
            "blockStateCalls": [
                {"blockOverrides": {"number": "0x10"}},
                {"blockOverrides": {"number": "0x5"}},
            ],
        }, "latest"]))
        .await
        .unwrap_err();
        assert_eq!(error_code(err), -38020);
    }

    #[tokio::test]
    async fn timestamps_must_increase() {
        // `ethSimulate-block-timestamp-order-38021.io`: equal timestamps are
        // rejected too.
        let err = simulate(json!([{
            "blockStateCalls": [
                {"blockOverrides": {"time": "0x6668e112"}},
                {"blockOverrides": {"time": "0x6668e112"}},
            ],
        }, "latest"]))
        .await
        .unwrap_err();
        assert_eq!(error_code(err), -38021);
    }

    /// Like geth, a call without `validation` may spend its whole gas limit on execution
    /// after Amsterdam, as `eth_call` may; with it, the EIP-8037 cap of 2^24 holds as for a
    /// real transaction. The callee returns the gas left at entry when that is at least
    /// 20M and reverts otherwise.
    #[tokio::test]
    async fn execution_gas_cap_is_lifted_only_without_validation() {
        const CONTRACT: &str = "0x000000000000000000000000000000000000c0de";
        const NEEDS_20M_CODE: &str = "0x5a6301312d0081106011575f5260205ff35b5f5ffd";
        let request = |validation: bool| {
            json!([{
                "validation": validation,
                "blockStateCalls": [{
                    "stateOverrides": {CONTRACT: {"code": NEEDS_20M_CODE}},
                    "calls": [{
                        "from": RICH,
                        "to": CONTRACT,
                        "nonce": "0x0",
                        "gas": "0x17d7840", // 25,000,000, the block gas limit
                        "maxFeePerGas": "0x77359400",
                    }],
                }],
            }, "latest"])
        };
        let lifted = simulate_amsterdam(request(false)).await.unwrap();
        assert_eq!(lifted[0]["calls"][0]["status"], "0x1", "{lifted}");
        let capped = simulate_amsterdam(request(true)).await.unwrap();
        assert_eq!(capped[0]["calls"][0]["status"], "0x0", "{capped}");
    }

    /// The request's gas budget is the node's `--rpc.gascap`: a call without `gas` gets
    /// at most what is left of it, so a cap below a transfer's 21000 starves it, and `0`
    /// lifts the cap.
    #[tokio::test]
    async fn gas_budget_is_the_rpc_gas_cap() {
        let transfer = json!([{
            "blockStateCalls": [{
                "calls": [{"from": RICH, "to": FRESH_B, "value": "0x1"}],
            }],
        }, "latest"]);
        let err = simulate_with_gas_cap(transfer.clone(), 20_000)
            .await
            .unwrap_err();
        assert_eq!(error_code(err), -38013);
        for rpc_gas_cap in [0, 21_000] {
            let result = simulate_with_gas_cap(transfer.clone(), rpc_gas_cap)
                .await
                .unwrap();
            assert_eq!(result[0]["calls"][0]["status"], "0x1", "cap {rpc_gas_cap}");
        }
    }

    #[tokio::test]
    async fn explicit_gas_above_block_limit_aborts() {
        // `ethSimulate-run-out-of-gas-in-block-38015.io` (adapted): a small
        // gasLimit override plus an explicit call gas beyond it.
        let err = simulate(json!([{
            "blockStateCalls": [{
                "blockOverrides": {"gasLimit": "0x5208"},
                "calls": [{"from": RICH, "to": FRESH_B, "gas": "0x10000"}],
            }],
        }, "latest"]))
        .await
        .unwrap_err();
        assert_eq!(error_code(err), -38015);
    }

    #[tokio::test]
    async fn validation_requires_base_fee() {
        // `ethSimulate-basefee-too-low-with-validation-38012.io`: with
        // validation the block keeps a real base fee, so zero-fee calls fail.
        let err = simulate(json!([{
            "validation": true,
            "blockStateCalls": [{
                "calls": [{"from": RICH, "to": FRESH_B, "value": "0x1"}],
            }],
        }, "latest"]))
        .await
        .unwrap_err();
        assert_eq!(error_code(err), -38012);
    }

    #[tokio::test]
    async fn relaxed_base_fee_override_matches_geth() {
        let result = simulate(json!([{
            "blockStateCalls": [{
                "blockOverrides": {"baseFeePerGas": "0x7"},
                "stateOverrides": {FRESH_A: {"code": "0x4860005260206000f3"}},
                "calls": [
                    {"from": RICH, "to": FRESH_A},
                    {"from": RICH, "to": FRESH_A, "maxFeePerGas": "0x1"},
                ],
            }],
        }, "latest"]))
        .await
        .unwrap();
        let calls = result[0]["calls"].as_array().unwrap();
        assert_eq!(calls[0]["status"], "0x1", "{calls:?}");
        assert_eq!(calls[1]["status"], "0x1", "{calls:?}");
        assert_eq!(
            calls[0]["returnData"],
            json!("0x0000000000000000000000000000000000000000000000000000000000000000")
        );
        assert_eq!(
            calls[1]["returnData"],
            json!("0x0000000000000000000000000000000000000000000000000000000000000007")
        );
    }

    #[tokio::test]
    async fn gas_price_and_access_list_produce_eip2930() {
        let result = simulate(json!([{
            "returnFullTransactions": true,
            "blockStateCalls": [{
                "calls": [{
                    "from": RICH,
                    "to": FRESH_B,
                    "value": "0x1",
                    "gasPrice": "0x1",
                    "accessList": [{
                        "address": FRESH_B,
                        "storageKeys": [
                            "0x0000000000000000000000000000000000000000000000000000000000000001"
                        ],
                    }],
                }],
            }],
        }, "latest"]))
        .await
        .unwrap();
        assert_eq!(result[0]["calls"][0]["status"], "0x1");
        let tx = &result[0]["transactions"][0];
        assert_eq!(tx["type"], "0x1");
        assert_eq!(tx["accessList"][0]["address"], FRESH_B);
        assert_eq!(
            tx["accessList"][0]["storageKeys"].as_array().unwrap().len(),
            1
        );
    }

    #[tokio::test]
    async fn mixed_legacy_and_dynamic_fees_are_rejected() {
        let err = simulate(json!([{
            "blockStateCalls": [{
                "calls": [{
                    "from": RICH,
                    "to": FRESH_B,
                    "gasPrice": "0x1",
                    "maxFeePerGas": "0x2",
                }],
            }],
        }, "latest"]))
        .await
        .unwrap_err();
        assert_eq!(error_code(err), -32602);
    }

    #[tokio::test]
    async fn insufficient_funds_aborts() {
        // `ethSimulate-simple-no-funds.io`: value transfers from an unfunded
        // account fail the balance check in both validation modes.
        let err = simulate(json!([{
            "blockStateCalls": [{
                "calls": [{"from": FRESH_A, "to": FRESH_B, "value": "0x1"}],
            }],
        }, "latest"]))
        .await
        .unwrap_err();
        assert_eq!(error_code(err), -38014);
    }

    /// A nonce-gapped call (explicit nonce above the account nonce) under
    /// `validation: true` — the sender is funded and the fees cover the real
    /// base fee, so the nonce check is the one that fires.
    fn gapped_nonce_call(validation: bool) -> Value {
        json!([{
            "validation": validation,
            "blockStateCalls": [{
                "calls": [{
                    "from": RICH,
                    "to": FRESH_B,
                    "nonce": "0x5",
                    "gas": "0x5208",
                    "maxFeePerGas": "0x77359400",
                }],
            }],
        }, "latest"])
    }

    #[tokio::test]
    async fn validation_enforces_nonce_too_high() {
        // Unlike lax simulators, a gapped nonce must abort the request with
        // -38011 under validation, matching geth.
        let err = simulate(gapped_nonce_call(true)).await.unwrap_err();
        assert_eq!(error_code(err), -38011);
    }

    #[tokio::test]
    async fn validation_enforces_nonce_too_low() {
        // Account nonce raised to 0xa via override; explicit nonce 0x1 is
        // stale -> -38010 under validation.
        let err = simulate(json!([{
            "validation": true,
            "blockStateCalls": [{
                "stateOverrides": {RICH: {"nonce": "0xa"}},
                "calls": [{
                    "from": RICH,
                    "to": FRESH_B,
                    "nonce": "0x1",
                    "gas": "0x5208",
                    "maxFeePerGas": "0x77359400",
                }],
            }],
        }, "latest"]))
        .await
        .unwrap_err();
        assert_eq!(error_code(err), -38010);
    }

    #[tokio::test]
    async fn validation_accepts_correct_nonce() {
        // Same call with the right nonce sanity-checks that validation mode
        // does not over-reject.
        let result = simulate(json!([{
            "validation": true,
            "blockStateCalls": [{
                "calls": [{
                    "from": RICH,
                    "to": FRESH_B,
                    "nonce": "0x0",
                    "gas": "0x5208",
                    "maxFeePerGas": "0x77359400",
                }],
            }],
        }, "latest"]))
        .await
        .unwrap();
        assert_eq!(result[0]["calls"][0]["status"], json!("0x1"));
    }

    #[tokio::test]
    async fn gapped_nonce_passes_without_validation() {
        // `ethSimulate-transaction-too-high-nonce.io`: without validation the
        // explicit gapped nonce is ignored, like eth_call.
        let result = simulate(gapped_nonce_call(false)).await.unwrap();
        assert_eq!(result[0]["calls"][0]["status"], json!("0x1"));
    }

    #[tokio::test]
    async fn trace_transfers_emits_synthetic_log() {
        // `ethSimulate-eth-send-should-produce-logs.io`.
        let result = simulate(json!([{
            "traceTransfers": true,
            "blockStateCalls": [{
                "calls": [{"from": RICH, "to": FRESH_B, "value": "0x7b"}],
            }],
        }, "latest"]))
        .await
        .unwrap();
        let call = &result[0]["calls"][0];
        assert_eq!(call["status"], json!("0x1"));
        let log = &call["logs"][0];
        assert_eq!(
            log["address"],
            json!("0xeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee")
        );
        assert_eq!(
            log["topics"][0],
            json!("0xddf252ad1be2c89b69c2b068fc378daa952ba7f163c4a11628f55a4df523b3ef")
        );
        // Topics 1/2 are the padded from/to addresses; data is the value.
        assert_eq!(
            log["topics"][1],
            json!(format!("0x000000000000000000000000{}", &RICH[2..]))
        );
        assert_eq!(
            log["data"],
            json!("0x000000000000000000000000000000000000000000000000000000000000007b")
        );
        assert_eq!(log["logIndex"], json!("0x0"));
        assert_eq!(log["removed"], json!(false));
        assert!(log["blockTimestamp"].is_string());
        // The synthetic log stays out of the block's logs bloom.
        assert_eq!(
            result[0]["logsBloom"],
            json!(format!("0x{}", "0".repeat(512)))
        );
    }

    #[tokio::test]
    async fn trace_transfers_still_emits_the_sentinel_log_on_amsterdam() {
        // EIP-7708 adds a consensus transfer log from SYSTEM_ADDRESS, but it does not
        // stand in for the traceTransfers sentinel: geth's tracer is fork-independent,
        // and a client filtering on 0xeee...eeee must not see the flag empty out the
        // moment Amsterdam activates.
        let result = simulate_amsterdam(json!([{
            "traceTransfers": true,
            "blockStateCalls": [{
                "calls": [{"from": RICH, "to": FRESH_B, "value": "0x7b"}],
            }],
        }, "latest"]))
        .await
        .unwrap();
        let call = &result[0]["calls"][0];
        assert_eq!(call["status"], json!("0x1"));
        let addresses: Vec<&str> = call["logs"]
            .as_array()
            .unwrap()
            .iter()
            .map(|log| log["address"].as_str().unwrap())
            .collect();
        assert_eq!(
            addresses,
            vec![
                "0xfffffffffffffffffffffffffffffffffffffffe",
                "0xeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee",
            ]
        );
        // Only the consensus log is a real one, so only it reaches the block's bloom.
        assert_ne!(
            result[0]["logsBloom"],
            json!(format!("0x{}", "0".repeat(512)))
        );
    }

    /// Bytecode performing `CALLCODE(gas: 10000, target, value: 1)` with empty calldata
    /// and no return buffer. The opcode pops `gas, address, value, argsOffset, argsLen,
    /// retOffset, retLen`, so the pushes run in the reverse of that order.
    fn callcode_to(target: &str) -> String {
        format!("0x6000600060006000600173{}612710f200", &target[2..])
    }

    /// A traceTransfers request calling FRESH_A, which `overrides` sets up to CALLCODE
    /// another account with value.
    fn callcode_request(overrides: Value) -> Value {
        json!([{
            "traceTransfers": true,
            "blockStateCalls": [{
                "stateOverrides": overrides,
                "calls": [{"from": RICH, "to": FRESH_A, "gas": "0x100000"}],
            }],
        }, "latest"])
    }

    fn padded(address: &str) -> Value {
        json!(format!("0x000000000000000000000000{}", &address[2..]))
    }

    #[tokio::test]
    async fn callcode_trace_log_names_the_callee() {
        let result = simulate(callcode_request(json!({
            FRESH_A: {"code": callcode_to(FRESH_B), "balance": "0xde0b6b3a7640000"},
        })))
        .await
        .unwrap();
        let call = &result[0]["calls"][0];
        assert_eq!(call["status"], json!("0x1"));
        let log = &call["logs"][0];
        assert_eq!(
            log["address"],
            json!("0xeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee")
        );
        // geth's OnEnter hook excludes DELEGATECALL and nothing else, and names the
        // callee it entered rather than the caller the value stays with.
        assert_eq!(log["topics"][1], padded(FRESH_A));
        assert_eq!(log["topics"][2], padded(FRESH_B));
    }

    #[tokio::test]
    async fn callcode_trace_log_names_the_callee_when_the_callee_delegates() {
        // The call kind used to be inferred from `to == msg_sender && code_address != to`,
        // a condition an EIP-7702 delegation on the target falsifies. Resolving the
        // delegation must not change which address the log names.
        const DELEGATE: &str = "0xc200000000000000000000000000000000000000";
        let result = simulate(callcode_request(json!({
            FRESH_A: {"code": callcode_to(FRESH_B), "balance": "0xde0b6b3a7640000"},
            FRESH_B: {"code": format!("0xef0100{}", &DELEGATE[2..])},
        })))
        .await
        .unwrap();
        let call = &result[0]["calls"][0];
        assert_eq!(call["status"], json!("0x1"));
        let log = &call["logs"][0];
        assert_eq!(log["topics"][1], padded(FRESH_A));
        assert_eq!(log["topics"][2], padded(FRESH_B));
    }

    #[tokio::test]
    async fn state_carries_across_simulated_blocks() {
        // `ethSimulate-transfer-over-BlockStateCalls.io` (adapted): block 1
        // funds FRESH_A from the rich account; block 2 spends from FRESH_A.
        let result = simulate(json!([{
            "blockStateCalls": [
                {"calls": [{"from": RICH, "to": FRESH_A, "value": "0xde0b6b3a7640000"}]},
                {"calls": [{"from": FRESH_A, "to": FRESH_B, "value": "0x1"}]},
            ],
        }, "latest"]))
        .await
        .unwrap();
        let blocks = result.as_array().unwrap();
        assert_eq!(blocks.len(), 2);
        assert_eq!(blocks[0]["calls"][0]["status"], json!("0x1"));
        assert_eq!(blocks[1]["calls"][0]["status"], json!("0x1"));
        assert_eq!(blocks[0]["number"], json!("0x1"));
        assert_eq!(blocks[1]["number"], json!("0x2"));
        // Chained parent hash: block 2's parentHash is block 1's hash.
        assert_eq!(blocks[1]["parentHash"], blocks[0]["hash"]);
        // State roots differ (both blocks mutate state).
        assert_ne!(blocks[0]["stateRoot"], blocks[1]["stateRoot"]);
    }

    #[tokio::test]
    async fn gap_blocks_are_included_in_response() {
        // `ethSimulate-blocknumber-increment.io` (adapted): jumping to
        // base+3 yields the two gap blocks as well.
        let result = simulate(json!([{
            "blockStateCalls": [{"blockOverrides": {"number": "0x3"}}],
        }, "latest"]))
        .await
        .unwrap();
        let blocks = result.as_array().unwrap();
        assert_eq!(blocks.len(), 3);
        let numbers: Vec<&Value> = blocks.iter().map(|b| &b["number"]).collect();
        assert_eq!(numbers, vec![&json!("0x1"), &json!("0x2"), &json!("0x3")]);
        // Timestamps advance by 12 per block.
        let ts: Vec<u64> = blocks
            .iter()
            .map(|b| {
                u64::from_str_radix(
                    b["timestamp"].as_str().unwrap().trim_start_matches("0x"),
                    16,
                )
                .unwrap()
            })
            .collect();
        assert_eq!(ts[1] - ts[0], 12);
        assert_eq!(ts[2] - ts[1], 12);
    }

    #[tokio::test]
    async fn return_full_transactions() {
        // `ethSimulate-simple-validation-fulltx.io` (adapted, without
        // validation): transactions come back as objects.
        let result = simulate(json!([{
            "returnFullTransactions": true,
            "blockStateCalls": [{
                "calls": [{"from": RICH, "to": FRESH_B, "value": "0x1"}],
            }],
        }, "latest"]))
        .await
        .unwrap();
        let tx = &result[0]["transactions"][0];
        assert!(tx.is_object());
        // Spec default tx type is EIP-1559 (0x2).
        assert_eq!(tx["type"], json!("0x2"));
        assert_eq!(tx["nonce"], json!("0x0"));
        assert!(tx["hash"].is_string());
    }

    #[tokio::test]
    async fn block_overrides_reflect_in_result_header() {
        // `ethSimulate-override-block-num.io` (adapted) + simulate-spelled
        // field names (feeRecipient/prevRandao).
        let result = simulate(json!([{
            "blockStateCalls": [{
                "blockOverrides": {
                    "number": "0x5",
                    "time": "0x6668e200",
                    "gasLimit": "0x1000000",
                    "feeRecipient": "0x000000000000000000000000000000000000beef",
                    "baseFeePerGas": "0x7",
                },
            }],
        }, "latest"]))
        .await
        .unwrap();
        let block = result.as_array().unwrap().last().unwrap().clone();
        assert_eq!(block["number"], json!("0x5"));
        assert_eq!(block["timestamp"], json!("0x6668e200"));
        assert_eq!(block["gasLimit"], json!("0x1000000"));
        assert_eq!(
            block["miner"],
            json!("0x000000000000000000000000000000000000beef")
        );
        assert_eq!(block["baseFeePerGas"], json!("0x7"));
    }

    /// `beaconRoot` and `blockHash` are modelled on `BlockOverrideSet` only so they can be
    /// refused with a reason. This handler maps block-override fields across by hand
    /// rather than going through `BlockOverrideSet::apply_to`, so the refusal has to be
    /// enforced here too: without it both fields parse and are then ignored, and the
    /// response looks plausible while disregarding what was asked.
    #[tokio::test]
    async fn unsupported_block_overrides_are_refused() {
        let value =
            json!({"0x1": "0x00000000000000000000000000000000000000000000000000000000000000ff"});
        let err = simulate(json!([{
            "blockStateCalls": [{ "blockOverrides": { "blockHash": value } }],
        }, "latest"]))
        .await
        .expect_err("an override that cannot be honored must not be silently dropped");
        let message = err.to_string();
        assert!(
            message.contains("blockHash"),
            "the refusal should name the field, got: {message}"
        );
        assert_eq!(error_code(err), -32602);
    }

    /// EIP-4788 beacon-roots predeploy, present in `fixtures/genesis/l1.json` with its
    /// canonical code. Called with a 32-byte timestamp it returns the root stored for
    /// that timestamp, which is how a simulated contract would observe the override.
    const BEACON_ROOTS: &str = "0x000f3df6d732807ef1319fb7b8bb8522d0beac02";
    /// A timestamp after the base block's, used as both the `time` override and the
    /// beacon-roots lookup key.
    const BEACON_TIME: &str = "0x6668e200";
    /// [`BEACON_TIME`] as the 32-byte big-endian word the predeploy expects.
    const BEACON_TIME_WORD: &str =
        "0x000000000000000000000000000000000000000000000000000000006668e200";
    const BEACON_ROOT: &str = "0x00000000000000000000000000000000000000000000000000000000000000ff";

    /// A call that supplies no `gas` is granted the block's remaining gas, which from
    /// Amsterdam on is the per-dimension budget. The callee reads `GAS` and returns it, so
    /// the granted limit is observable: anything above the single-budget 274_974 can only
    /// come from the per-dimension 302_080, since what the callee sees is strictly less
    /// than what it was granted.
    ///
    /// This is the half of the rule the explicit-gas tests do not reach — they exercise
    /// the rejection, this exercises the budget the inferred limit is drawn from.
    #[tokio::test]
    async fn amsterdam_inferred_gas_limit_uses_the_per_dimension_budget() {
        // GAS, MSTORE(0), RETURN(0, 32).
        const GAS_PROBE_CODE: &str = "0x5a60005260206000f3";
        const GAS_PROBE: &str = "0xc200000000000000000000000000000000000000";
        let result = simulate_amsterdam(json!([{
            "blockStateCalls": [{
                "blockOverrides": { "gasLimit": "0x61a80" },
                "stateOverrides": {
                    FRESH_A: { "code": "0x6001600255" },
                    GAS_PROBE: { "code": GAS_PROBE_CODE },
                },
                "calls": [
                    {"from": RICH, "to": FRESH_A, "gas": "0x30d40"},
                    {"from": RICH, "to": GAS_PROBE},
                ],
            }],
        }, "latest"]))
        .await
        .expect("the gas-probing call should run");
        let call = &result.as_array().unwrap()[0]["calls"][1];
        let gas_seen = u64::from_str_radix(
            call["returnData"]
                .as_str()
                .expect("the probe returns a word")
                .trim_start_matches("0x"),
            16,
        )
        .expect("the probe returns a gas value");
        assert!(
            gas_seen > 274_974,
            "a call supplying no gas should draw on the per-dimension budget (302_080), \
             not the single budget (274_974); the callee saw only {gas_seen}"
        );
    }

    /// EIP-8037 inclusion is per dimension: the room left for the next call is
    /// `min(limit - sum_regular, limit - sum_state)`, which is *more* than the
    /// pre-Amsterdam `limit - sum_total`. Applying the 1D rule on Amsterdam refuses calls
    /// a real Amsterdam block would include. reth gates the same rule on the fork
    /// (`enable_amsterdam_eip8037`) rather than on `validation`, so this holds in the
    /// default relaxed mode too.
    ///
    /// Block limit 400_000. The first call spends regular 97_920 / state 27_106
    /// (125_026 together). The second asks 290_000: over the 1D remainder of 274_974,
    /// but inside both dimensions (302_080 regular, 372_894 state). Its gas limit also
    /// has to cover the call itself — a transfer creating a fresh account costs ~204_600
    /// on Amsterdam, since account creation is charged to the state dimension.
    #[tokio::test]
    async fn amsterdam_inclusion_uses_per_dimension_budgets() {
        let result = simulate_amsterdam(two_call_budget_request())
            .await
            .expect("the second call fits both gas dimensions");
        let calls = result.as_array().unwrap()[0]["calls"]
            .as_array()
            .unwrap()
            .clone();
        assert_eq!(calls.len(), 2);
        assert_eq!(
            calls[1]["status"],
            json!("0x1"),
            "second call failed: {}",
            calls[1]
        );
    }

    /// Control for the test above: widening the budget to two dimensions must not amount
    /// to removing the check. 320_000 still exceeds the *regular* dimension's 302_080
    /// while fitting the state dimension's 372_894, so it has to be refused — which also
    /// proves the regular dimension is the one being consulted, not just the looser of
    /// the two.
    #[tokio::test]
    async fn amsterdam_inclusion_still_refuses_a_call_over_one_dimension() {
        let err = simulate_amsterdam(json!([{
            "blockStateCalls": [{
                "blockOverrides": { "gasLimit": "0x61a80" },
                "stateOverrides": { FRESH_A: { "code": "0x6001600255" } },
                "calls": [
                    {"from": RICH, "to": FRESH_A, "gas": "0x30d40"},
                    {"from": RICH, "to": FRESH_B, "value": "0x1", "gas": "0x4e200"},
                ],
            }],
        }, "latest"]))
        .await
        .expect_err("320_000 exceeds the regular dimension's remaining 302_080");
        assert_eq!(error_code(err), -38015);
    }

    /// EIP-7928: an Amsterdam block commits to its Block Access List, so a simulated
    /// Amsterdam block must carry a `blockAccessListHash`. geth builds a construction BAL
    /// in `simulate.go` and assembles the block with it; reth enables a per-block BAL
    /// builder in `simulate_v1`, Amsterdam-gated. (nethermind deliberately does not, for
    /// an implementation reason of its own.)
    #[tokio::test]
    async fn amsterdam_simulated_block_commits_to_its_access_list() {
        let result = simulate_amsterdam(state_creating_calls()).await.unwrap();
        let block = &result.as_array().unwrap()[0];
        let hash = block["blockAccessListHash"]
            .as_str()
            .unwrap_or_else(|| panic!("no blockAccessListHash on an Amsterdam block: {block}"));
        assert_ne!(hash, "0x", "blockAccessListHash must be a real commitment");
    }

    /// The commitment has to be derived from what the block actually touched, not a
    /// constant empty-BAL hash: a block whose call writes storage must not share its
    /// commitment with one that runs no calls at all.
    #[tokio::test]
    async fn access_list_commitment_reflects_what_the_block_touched() {
        let with_calls = simulate_amsterdam(state_creating_calls()).await.unwrap();
        let without_calls = simulate_amsterdam(json!([{
            "blockStateCalls": [{}],
        }, "latest"]))
        .await
        .unwrap();
        let hash_of = |r: &Value| {
            r.as_array().unwrap()[0]["blockAccessListHash"]
                .as_str()
                .map(str::to_owned)
        };
        let touched = hash_of(&with_calls).expect("commitment on the block with calls");
        let empty = hash_of(&without_calls).expect("commitment on the empty block");
        assert_ne!(
            touched, empty,
            "the commitment does not depend on the block's accesses"
        );
    }

    /// The BAL must include the pre-execution system calls, which is only true if
    /// recording is enabled *before* they run — the ordering the payload builder uses
    /// (`vm.enable_bal_recording()` then `set_bal_index(0)`, both ahead of the system
    /// calls). Two blocks differing only in `beaconRoot` write different values into the
    /// EIP-4788 ring buffer, so their commitments must differ. Enable recording after the
    /// system calls instead and both come out identical.
    #[tokio::test]
    async fn access_list_commitment_includes_the_pre_execution_system_calls() {
        async fn commitment(beacon_root: &str) -> String {
            let result = simulate_amsterdam(json!([{
                "blockStateCalls": [{
                    "blockOverrides": { "time": BEACON_TIME, "beaconRoot": beacon_root },
                }],
            }, "latest"]))
            .await
            .expect("simulation should succeed");
            result.as_array().unwrap()[0]["blockAccessListHash"]
                .as_str()
                .expect("an Amsterdam block commits to its access list")
                .to_owned()
        }
        let one =
            commitment("0x0000000000000000000000000000000000000000000000000000000000000001").await;
        let two =
            commitment("0x0000000000000000000000000000000000000000000000000000000000000002").await;
        assert_ne!(
            one, two,
            "the commitment omits the EIP-4788 system-call writes, so recording starts \
             too late to cover the pre-execution phase"
        );
    }

    /// Control: pre-Amsterdam there is no such commitment, so the field must be absent
    /// rather than zero — which is also what pins the two tests above to the fork gate.
    #[tokio::test]
    async fn pre_amsterdam_block_has_no_access_list_commitment() {
        let result = simulate(state_creating_calls()).await.unwrap();
        let block = &result.as_array().unwrap()[0];
        assert!(
            block.get("blockAccessListHash").is_none(),
            "pre-Amsterdam blocks must not carry a blockAccessListHash: {block}"
        );
    }

    /// EIP-8037: a block's gas is `max(sum_regular, sum_state)`, not the sum of the two
    /// dimensions (`PayloadBuildContext::gas_used`). So once calls create state, the
    /// block's `gasUsed` must come out *below* the naive sum of the per-call figures.
    /// reth applies the same rule in simulation, gated on the fork rather than on
    /// `validation`.
    #[tokio::test]
    async fn amsterdam_block_gas_is_the_max_of_both_dimensions() {
        let result = simulate_amsterdam(state_creating_calls()).await.unwrap();
        let (block_gas, call_sum) = block_and_call_gas(&result);
        assert!(
            block_gas < call_sum,
            "EIP-8037 block gas should be max(regular, state), so below the naive sum \
             {call_sum}; got {block_gas}"
        );
    }

    /// Control for the rule above: pre-Amsterdam a block's gas *is* the sum, so the same
    /// calls must produce equality. This is what pins the assertion above to the fork
    /// gate rather than to some unrelated gas change.
    #[tokio::test]
    async fn pre_amsterdam_block_gas_is_the_sum() {
        let result = simulate(state_creating_calls()).await.unwrap();
        let (block_gas, call_sum) = block_and_call_gas(&result);
        assert_eq!(
            block_gas, call_sum,
            "pre-Amsterdam the block's gas is the plain sum of its transactions"
        );
    }

    /// A `beaconRoot` override must reach the header of the simulated block.
    #[tokio::test]
    async fn beacon_root_override_reaches_the_simulated_header() {
        let result = simulate(json!([{
            "blockStateCalls": [{
                "blockOverrides": { "time": BEACON_TIME, "beaconRoot": BEACON_ROOT },
            }],
        }, "latest"]))
        .await
        .expect("a beaconRoot override should be honored");
        let block = result.as_array().unwrap().last().unwrap();
        assert_eq!(block["parentBeaconBlockRoot"], json!(BEACON_ROOT));
    }

    /// The override must also be *written into the EIP-4788 ring buffer*, not merely
    /// stamped on the header. This is what separates `eth_simulateV1` from the
    /// `eth_call` family: the engine runs the block's system calls, so a simulated
    /// contract reading `BEACON_ROOTS_ADDRESS` observes the overridden root. On the
    /// `eth_call` path nothing runs system contracts, which is exactly why
    /// `BlockOverrideSet::apply_to` refuses the field there.
    #[tokio::test]
    async fn beacon_root_override_is_observable_through_the_predeploy() {
        let result = simulate(json!([{
            "blockStateCalls": [{
                "blockOverrides": { "time": BEACON_TIME, "beaconRoot": BEACON_ROOT },
                "calls": [{"from": RICH, "to": BEACON_ROOTS, "input": BEACON_TIME_WORD}],
            }],
        }, "latest"]))
        .await
        .expect("a beaconRoot override should be honored");
        let call = &result.as_array().unwrap()[0]["calls"][0];
        assert_eq!(call["status"], json!("0x1"), "the read reverted: {call}");
        assert_eq!(
            call["returnData"],
            json!(BEACON_ROOT),
            "the beacon-roots predeploy did not return the overridden root: {call}"
        );
    }

    /// Identity / datacopy precompile: it echoes its calldata, so a relocation either
    /// dispatched it (output == input) or it did not (output empty), with no ambiguous
    /// middle ground.
    const IDENTITY: &str = "0x0000000000000000000000000000000000000004";
    /// Where these tests relocate it to.
    const RELOCATED: &str = "0x0000000000000000000000000000000000000aaa";
    const PAYLOAD: &str = "0x11223344";

    /// One simulated block with `state_overrides`, calling `to` with [`PAYLOAD`].
    async fn simulate_call_to(to: &str, state_overrides: Value) -> Value {
        let result = simulate(json!([{
            "blockStateCalls": [{
                "stateOverrides": state_overrides,
                "calls": [{"from": RICH, "to": to, "input": PAYLOAD}],
            }],
        }, "latest"]))
        .await
        .expect("the simulation itself should succeed");
        result.as_array().unwrap()[0]["calls"][0].clone()
    }

    /// A relocated precompile must dispatch at its destination inside a simulated block,
    /// as it already does on the `eth_call` path. The engine builds its own `Evm`, so the
    /// relocations have to be installed there too.
    #[tokio::test]
    async fn moved_precompile_executes_at_destination() {
        let call = simulate_call_to(
            RELOCATED,
            json!({ IDENTITY: { "movePrecompileToAddress": RELOCATED } }),
        )
        .await;
        assert_eq!(call["status"], json!("0x1"), "call failed: {call}");
        assert!(
            call["returnData"]
                .as_str()
                .is_some_and(|data| data.contains("11223344")),
            "the identity precompile did not run at the relocated address; got: {call}"
        );
    }

    /// Control for the test above: with no relocation the destination is an empty
    /// account, so the echo cannot be coming from anywhere but the move.
    #[tokio::test]
    async fn destination_without_relocation_returns_no_data() {
        let call = simulate_call_to(RELOCATED, json!({})).await;
        assert_eq!(call["returnData"], json!("0x"), "got: {call}");
    }

    /// The vacated address stops behaving as a precompile: geth drops any overridden
    /// address from the active set, turning 0x04 into a regular (here, empty) account,
    /// so the call succeeds returning nothing.
    #[tokio::test]
    async fn vacated_precompile_address_is_a_normal_account() {
        let call = simulate_call_to(
            IDENTITY,
            json!({ IDENTITY: { "movePrecompileToAddress": RELOCATED } }),
        )
        .await;
        assert_eq!(
            call["returnData"],
            json!("0x"),
            "0x04 still echoed after being overridden: {call}"
        );
    }

    /// Relocations are per block, not cumulative. geth derives a fresh active-precompile
    /// set for each simulated block, whereas the *account* overlay deliberately does
    /// accumulate — so this pins the one of the two that is easy to get wrong. Block 2
    /// sends no overrides, so 0x04 must dispatch as a precompile again and the
    /// destination must be an empty account.
    ///
    /// Fails if the relocations are installed once outside the per-block loop, or unioned
    /// across blocks the way the account overlay is.
    #[tokio::test]
    async fn relocations_do_not_carry_into_later_simulated_blocks() {
        let echoes = |call: &Value| {
            call["returnData"]
                .as_str()
                .is_some_and(|data| data.contains("11223344"))
        };
        let result = simulate(json!([{
            "blockStateCalls": [
                {
                    "stateOverrides": { IDENTITY: { "movePrecompileToAddress": RELOCATED } },
                    "calls": [{"from": RICH, "to": RELOCATED, "input": PAYLOAD}],
                },
                {
                    "calls": [
                        {"from": RICH, "to": RELOCATED, "input": PAYLOAD},
                        {"from": RICH, "to": IDENTITY, "input": PAYLOAD},
                    ],
                },
            ],
        }, "latest"]))
        .await
        .expect("the simulation itself should succeed");
        let blocks = result.as_array().unwrap();

        let relocated_in_block_1 = &blocks[0]["calls"][0];
        assert!(
            echoes(relocated_in_block_1),
            "the relocation should hold in the block that requested it; got: \
             {relocated_in_block_1}"
        );

        let relocated_in_block_2 = &blocks[1]["calls"][0];
        assert_eq!(
            relocated_in_block_2["returnData"],
            json!("0x"),
            "the relocation leaked into a block that did not request it: \
             {relocated_in_block_2}"
        );

        let identity_in_block_2 = &blocks[1]["calls"][1];
        assert!(
            echoes(identity_in_block_2),
            "0x04 should be a precompile again once no override suppresses it; got: \
             {identity_in_block_2}"
        );
    }

    /// SHA-256 precompile, and an account the tests below point at it with an
    /// EIP-7702 delegation designator.
    const SHA256: &str = "0x0000000000000000000000000000000000000002";
    const DELEGATOR: &str = "0xc300000000000000000000000000000000000000";

    /// An override on a precompile address lasts one block, but the code it wrote
    /// stays in the accumulated state. In a later block the precompile is active
    /// again, and EIP-7702 says a delegation to a precompile runs empty code, so the
    /// delegation must return nothing instead of the stale block-1 bytecode
    /// (ethereum/execution-apis#981). Reproduces issue #7588.
    #[tokio::test]
    async fn delegation_to_restored_precompile_runs_empty_code() {
        let result = simulate(json!([{
            "blockStateCalls": [
                {
                    "stateOverrides": {
                        // PUSH1 0x2a PUSH1 0 MSTORE PUSH1 32 PUSH1 0 RETURN
                        SHA256: { "code": "0x602a60005260206000f3" },
                        DELEGATOR: { "code": "0xef01000000000000000000000000000000000000000002" },
                    },
                    "calls": [{"from": RICH, "to": DELEGATOR, "input": "0x1234"}],
                },
                {
                    "calls": [
                        {"from": RICH, "to": DELEGATOR, "input": "0x1234"},
                        {"from": RICH, "to": SHA256, "input": "0x1234"},
                    ],
                },
            ],
        }, "latest"]))
        .await
        .expect("the simulation itself should succeed");
        let blocks = result.as_array().unwrap();

        let delegated_in_block_1 = &blocks[0]["calls"][0];
        assert_eq!(
            delegated_in_block_1["returnData"],
            json!("0x000000000000000000000000000000000000000000000000000000000000002a"),
            "the override code should run while 0x02 is overridden: {delegated_in_block_1}"
        );

        let delegated_in_block_2 = &blocks[1]["calls"][0];
        assert_eq!(delegated_in_block_2["status"], json!("0x1"));
        assert_eq!(
            delegated_in_block_2["returnData"],
            json!("0x"),
            "a delegation to the restored precompile ran the stale override code: \
             {delegated_in_block_2}"
        );

        let direct_in_block_2 = &blocks[1]["calls"][1];
        assert_eq!(
            direct_in_block_2["returnData"],
            json!("0x3a103a4e5729ad68c02a678ae39accfbc0ae208096437401b7ceab63cca0622f"),
            "0x02 should run SHA-256 again in block 2: {direct_in_block_2}"
        );
    }

    /// The same for a contract that reaches the delegation through each CALL-family opcode,
    /// which resolves delegations apart from the top-level call above.
    #[tokio::test]
    async fn nested_call_to_delegated_restored_precompile_runs_empty_code() {
        for (name, value_argument, opcode) in [
            ("CALL", "6000", "f1"),
            ("CALLCODE", "6000", "f2"),
            ("DELEGATECALL", "", "f4"),
            ("STATICCALL", "", "fa"),
        ] {
            // Calls DELEGATOR and returns `success << 8 | returndatasize`, which tells
            // empty code (0x0100) from the 32 bytes of the override code (0x0120) and from
            // a failed call: PUSH1 8 SHL RETURNDATASIZE OR PUSH1 0 MSTORE, then RETURN.
            let caller = format!(
                "0x6020600060006000{value_argument}73{}5a{opcode}60081b3d1760005260206000f3",
                &DELEGATOR[2..]
            );
            let call = json!({"from": RICH, "to": FRESH_A});
            let result = simulate(json!([{
                "blockStateCalls": [
                    {
                        "stateOverrides": {
                            SHA256: { "code": "0x602a60005260206000f3" },
                            DELEGATOR: { "code": "0xef01000000000000000000000000000000000000000002" },
                            FRESH_A: { "code": caller },
                        },
                        "calls": [call],
                    },
                    { "calls": [call] },
                ],
            }, "latest"]))
            .await
            .expect("the simulation itself should succeed");
            for (block, expected) in [(0, "0120"), (1, "0100")] {
                assert_eq!(
                    result[block]["calls"][0]["returnData"],
                    json!(format!("0x{}{expected}", "00".repeat(30))),
                    "{name} in simulated block {}: {result}",
                    block + 1
                );
            }
        }
    }

    /// Control for `delegation_to_restored_precompile_runs_empty_code`: when a later block
    /// overrides the precompile again (here by moving it away), it is out of the active set
    /// in that block, so the delegation runs the code the address holds.
    #[tokio::test]
    async fn delegation_to_overridden_precompile_runs_its_code_in_later_block() {
        let result = simulate(json!([{
            "blockStateCalls": [
                {
                    "stateOverrides": {
                        SHA256: { "code": "0x602a60005260206000f3" },
                        DELEGATOR: { "code": "0xef01000000000000000000000000000000000000000002" },
                    },
                },
                {
                    "stateOverrides": { SHA256: { "movePrecompileToAddress": RELOCATED } },
                    "calls": [{"from": RICH, "to": DELEGATOR, "input": "0x1234"}],
                },
            ],
        }, "latest"]))
        .await
        .expect("the simulation itself should succeed");
        let call = &result.as_array().unwrap()[1]["calls"][0];
        assert_eq!(
            call["returnData"],
            json!("0x000000000000000000000000000000000000000000000000000000000000002a"),
            "0x02 is overridden in block 2, so the delegation should run its code: {call}"
        );
    }

    /// A `movePrecompileToAddress` destination dispatches the moved precompile, but it is
    /// not one of the fork's own precompile addresses, so a delegation to it runs the code
    /// the destination holds.
    #[tokio::test]
    async fn delegation_to_move_destination_runs_its_code() {
        let delegation = format!("0xef0100{}", &RELOCATED[2..]);
        let result = simulate(json!([{
            "blockStateCalls": [
                {
                    // PUSH1 0x2a PUSH1 0 MSTORE PUSH1 32 PUSH1 0 RETURN
                    "stateOverrides": { RELOCATED: { "code": "0x602a60005260206000f3" } },
                },
                {
                    "stateOverrides": {
                        SHA256: { "movePrecompileToAddress": RELOCATED },
                        DELEGATOR: { "code": delegation },
                    },
                    "calls": [
                        {"from": RICH, "to": DELEGATOR, "input": "0x1234"},
                        {"from": RICH, "to": RELOCATED, "input": "0x1234"},
                    ],
                },
            ],
        }, "latest"]))
        .await
        .expect("the simulation itself should succeed");
        let calls = &result.as_array().unwrap()[1]["calls"];
        assert_eq!(
            calls[0]["returnData"],
            json!("0x000000000000000000000000000000000000000000000000000000000000002a"),
            "a delegation to the move destination should run its code: {calls}"
        );
        assert_eq!(
            calls[1]["returnData"],
            json!("0x3a103a4e5729ad68c02a678ae39accfbc0ae208096437401b7ceab63cca0622f"),
            "a direct call to the move destination should run SHA-256: {calls}"
        );
    }
}
