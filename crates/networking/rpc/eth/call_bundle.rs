//! `eth_callBundle` (Flashbots), compatible with reth's implementation and alloy's types.

use std::fmt;
use std::io::Write;
use std::sync::{Arc, atomic::Ordering};
use std::time::{Duration, Instant};

use bytes::Bytes;
use ethrex_blockchain::call_bundle::{
    CallBundleBlockEnv, CallBundleError, CallBundleOptions, CallBundleReplay, CallBundleResult,
    CallBundleTxResult, call_bundle_next_header,
};
use ethrex_common::{
    Address, H256, U256,
    constants::GAS_PER_BLOB,
    serde_utils,
    types::{
        BlobsBundle, BlockHeader, ChainConfig, Transaction, TxType, WrappedEIP4844Transaction,
    },
};
use ethrex_crypto::NativeCrypto;
use ethrex_rlp::decode::RLPDecode;
use ethrex_storage::Store;
use ethrex_vm::TxValidationError;
use serde::{
    Deserialize, Deserializer, Serialize, Serializer,
    de::{Error as _, Visitor},
};
use serde_json::{Value, value::RawValue};

use crate::{
    cache::map_each_in_order,
    response::{write_hex_json, write_json_array, write_str_json},
    rpc::{RpcApiContext, RpcHandler, TypedRpcHandler},
    types::{
        block_identifier::{BlockIdentifier, BlockTag},
        block_override::BlockOverrideSet,
        state_override::StateOverrideSet,
    },
    utils::RpcErr,
};

pub const MAX_CALL_BUNDLE_TXS: usize = 256;

/// How long a request may take, waiting for an execution slot included, when it sets no
/// `timeout`.
const DEFAULT_CALL_BUNDLE_TIMEOUT: Duration = Duration::from_millis(5_000);

/// The longest `timeout` honored; a request asking for more gets this.
const MAX_CALL_BUNDLE_TIMEOUT: Duration = Duration::from_millis(10_000);

/// Bundles of at least this many transactions decode them and recover their senders on the
/// RPC build pool; for fewer the hand-off costs more than it saves.
const PARALLEL_DECODE_MIN_TXS: usize = 8;

const CALL_BUNDLE_TIMEOUT_MESSAGE: &str = "eth_callBundle timeout";

/// reth's fallback before Cancun.
const PRE_CANCUN_MAX_BLOBS: u64 = 6;

const TRANSACTION_REJECTED: i32 = -32003;

/// alloy's `EthCallBundle`.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CallBundleRequest {
    #[serde(deserialize_with = "serde_utils::bytes::vec::deserialize")]
    pub txs: Vec<Bytes>,
    #[serde(deserialize_with = "serde_utils::u64::hex_or_dec::deserialize")]
    pub block_number: u64,
    #[serde(deserialize_with = "deserialize_state_block")]
    pub state_block_number: BlockIdentifier,
    #[serde(default)]
    pub coinbase: Option<Address>,
    #[serde(
        default,
        deserialize_with = "serde_utils::u64::hex_or_dec_opt::deserialize"
    )]
    pub timestamp: Option<u64>,
    /// Milliseconds the request may take, waiting for an execution slot included. Absent or
    /// zero means the default of 5000; more than 10000 is cut to 10000. When it runs out the
    /// request fails and the bundle stops between transactions or inside one.
    #[serde(
        default,
        deserialize_with = "serde_utils::u64::hex_or_dec_opt::deserialize"
    )]
    pub timeout: Option<u64>,
    #[serde(
        default,
        deserialize_with = "serde_utils::u64::hex_or_dec_opt::deserialize"
    )]
    pub gas_limit: Option<u64>,
    #[serde(default, deserialize_with = "deserialize_opt_u256")]
    pub difficulty: Option<U256>,
    /// Must fit in 64 bits; a larger value is rejected rather than cut down.
    #[serde(default, deserialize_with = "deserialize_opt_u128")]
    pub base_fee: Option<u128>,
    /// Hashes of the transactions allowed to revert, a field of bundles sent for inclusion.
    /// A simulation has nothing to drop: every transaction runs, reverting or not, and is
    /// reported with its outcome, so the hashes are checked to be 32-byte hashes and
    /// otherwise have no effect. A request gets the same response with or without them.
    #[allow(dead_code)]
    #[serde(default)]
    pub reverting_tx_hashes: Option<Vec<H256>>,
    /// State Override Set, applied on top of the state block (after the replayed
    /// transactions when `transactionIndex` is set).
    #[serde(default)]
    pub state_overrides: Option<StateOverrideSet>,
    /// Block Override Set for the bundle block. A field also given at the top level must
    /// carry the same value there. `withdrawals` and `blockHash` are refused: a bundle
    /// processes no withdrawals, and block hashes come from the chain.
    #[serde(default)]
    pub block_overrides: Option<BlockOverrideSet>,
    /// Runs the first `transactionIndex` transactions of the canonical block at
    /// `blockNumber`, which must be a child of the state block, before the bundle, so the
    /// bundle sees the state in the middle of that block. A negative index, which some
    /// clients send to mean none, is the same as an absent one.
    #[serde(default, deserialize_with = "deserialize_transaction_index")]
    pub transaction_index: Option<u64>,
}

/// `0x`-prefixed hex digits or decimal digits, with the radix to read them in.
fn quantity_digits(text: &str) -> Option<(&str, u32)> {
    let (digits, radix) = match text.strip_prefix("0x").or_else(|| text.strip_prefix("0X")) {
        Some(hex) => (hex, 16),
        None => (text, 10),
    };
    (!digits.is_empty() && digits.chars().all(|c| c.is_digit(radix))).then_some((digits, radix))
}

/// A block tag, a `0x` hex or decimal block number string, or a JSON integer.
fn deserialize_state_block<'de, D: Deserializer<'de>>(d: D) -> Result<BlockIdentifier, D::Error> {
    struct StateBlockVisitor;

    impl Visitor<'_> for StateBlockVisitor {
        type Value = BlockIdentifier;

        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("a block tag, a hex or decimal block number string, or a block number")
        }

        fn visit_u64<E: serde::de::Error>(self, number: u64) -> Result<Self::Value, E> {
            Ok(BlockIdentifier::Number(number))
        }

        fn visit_str<E: serde::de::Error>(self, text: &str) -> Result<Self::Value, E> {
            for (name, tag) in [
                ("latest", BlockTag::Latest),
                ("finalized", BlockTag::Finalized),
                ("safe", BlockTag::Safe),
                ("earliest", BlockTag::Earliest),
                ("pending", BlockTag::Pending),
            ] {
                if text.eq_ignore_ascii_case(name) {
                    return Ok(BlockIdentifier::Tag(tag));
                }
            }
            quantity_digits(text)
                .and_then(|(digits, radix)| u64::from_str_radix(digits, radix).ok())
                .map(BlockIdentifier::Number)
                .ok_or_else(|| E::custom(format!("invalid block number or tag {text:?}")))
        }
    }

    d.deserialize_any(StateBlockVisitor)
}

/// A `U256` quantity: a JSON integer, a `0x` hex string or a decimal string, read without
/// building a JSON tree. Absent or `null` is `None` and an empty string zero.
fn deserialize_opt_u256<'de, D: Deserializer<'de>>(d: D) -> Result<Option<U256>, D::Error> {
    struct QuantityVisitor;

    impl<'de> Visitor<'de> for QuantityVisitor {
        type Value = Option<U256>;

        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("a number or a string for a u256 value")
        }

        fn visit_none<E: serde::de::Error>(self) -> Result<Self::Value, E> {
            Ok(None)
        }

        fn visit_unit<E: serde::de::Error>(self) -> Result<Self::Value, E> {
            Ok(None)
        }

        fn visit_some<D: Deserializer<'de>>(self, d: D) -> Result<Self::Value, D::Error> {
            d.deserialize_any(self)
        }

        fn visit_u64<E: serde::de::Error>(self, value: u64) -> Result<Self::Value, E> {
            Ok(Some(U256::from(value)))
        }

        fn visit_str<E: serde::de::Error>(self, text: &str) -> Result<Self::Value, E> {
            if text.is_empty() {
                return Ok(Some(U256::zero()));
            }
            quantity_digits(text)
                .and_then(|(digits, radix)| U256::from_str_radix(digits, radix).ok())
                .map(Some)
                .ok_or_else(|| E::custom(format!("Failed to deserialize u256 value {text:?}")))
        }
    }

    d.deserialize_option(QuantityVisitor)
}

/// `transactionIndex`: a JSON integer or a `0x` hex or decimal string. Absent, `null`, an
/// empty string and a negative integer are all `None`.
fn deserialize_transaction_index<'de, D: Deserializer<'de>>(d: D) -> Result<Option<u64>, D::Error> {
    struct IndexVisitor;

    impl<'de> Visitor<'de> for IndexVisitor {
        type Value = Option<u64>;

        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("a transaction index")
        }

        fn visit_none<E: serde::de::Error>(self) -> Result<Self::Value, E> {
            Ok(None)
        }

        fn visit_unit<E: serde::de::Error>(self) -> Result<Self::Value, E> {
            Ok(None)
        }

        fn visit_some<D: Deserializer<'de>>(self, d: D) -> Result<Self::Value, D::Error> {
            d.deserialize_any(self)
        }

        fn visit_u64<E: serde::de::Error>(self, index: u64) -> Result<Self::Value, E> {
            Ok(Some(index))
        }

        fn visit_i64<E: serde::de::Error>(self, index: i64) -> Result<Self::Value, E> {
            Ok(u64::try_from(index).ok())
        }

        fn visit_str<E: serde::de::Error>(self, text: &str) -> Result<Self::Value, E> {
            if text.is_empty() {
                return Ok(None);
            }
            quantity_digits(text)
                .and_then(|(digits, radix)| u64::from_str_radix(digits, radix).ok())
                .map(Some)
                .ok_or_else(|| E::custom(format!("invalid transaction index {text:?}")))
        }
    }

    d.deserialize_option(IndexVisitor)
}

fn deserialize_opt_u128<'de, D: Deserializer<'de>>(d: D) -> Result<Option<u128>, D::Error> {
    deserialize_opt_u256(d)?
        .map(|value| u128::try_from(value).map_err(|_| D::Error::custom("number too large")))
        .transpose()
}

/// alloy's `EthCallBundleResponse`.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CallBundleResponse {
    pub bundle_hash: H256,
    #[serde(with = "serde_utils::u256::dec_str")]
    pub bundle_gas_price: U256,
    #[serde(with = "serde_utils::u256::dec_str")]
    pub coinbase_diff: U256,
    #[serde(with = "serde_utils::u256::dec_str")]
    pub eth_sent_to_coinbase: U256,
    #[serde(with = "serde_utils::u256::dec_str")]
    pub gas_fees: U256,
    pub results: Vec<CallBundleTxResponse>,
    pub state_block_number: u64,
    pub total_gas_used: u64,
}

/// alloy's `EthCallBundleTransactionResult`.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CallBundleTxResponse {
    #[serde(with = "serde_utils::u256::dec_str")]
    pub coinbase_diff: U256,
    #[serde(with = "serde_utils::u256::dec_str")]
    pub eth_sent_to_coinbase: U256,
    pub from_address: Address,
    #[serde(with = "serde_utils::u256::dec_str")]
    pub gas_fees: U256,
    #[serde(with = "serde_utils::u256::dec_str")]
    pub gas_price: U256,
    pub gas_used: u64,
    pub to_address: Option<Address>,
    pub tx_hash: H256,
    #[serde(
        skip_serializing_if = "Option::is_none",
        serialize_with = "serialize_opt_bytes"
    )]
    pub value: Option<Bytes>,
    #[serde(
        skip_serializing_if = "Option::is_none",
        serialize_with = "serialize_opt_bytes"
    )]
    pub revert: Option<Bytes>,
    /// Why the transaction failed, absent when it succeeded: `"execution reverted"` for a
    /// `REVERT`, whose data `revert` carries, and the halt's reason (`"out of gas"`,
    /// `"invalid opcode"`, ...) otherwise, `revert` then being empty. A failed transaction
    /// never fails the bundle; the ones after it still run.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

fn serialize_opt_bytes<S: Serializer>(value: &Option<Bytes>, s: S) -> Result<S::Ok, S::Error> {
    match value {
        Some(bytes) => serde_utils::bytes::serialize(bytes, s),
        None => s.serialize_none(),
    }
}

impl From<CallBundleTxResult> for CallBundleTxResponse {
    fn from(result: CallBundleTxResult) -> Self {
        let (value, revert) = if result.success {
            (Some(result.output), None)
        } else {
            (None, Some(result.output))
        };
        CallBundleTxResponse {
            coinbase_diff: result.coinbase_diff,
            eth_sent_to_coinbase: result.eth_sent_to_coinbase,
            from_address: result.from,
            gas_fees: result.gas_fees,
            gas_price: result.gas_price,
            gas_used: result.gas_used,
            to_address: result.to,
            tx_hash: result.tx_hash,
            value,
            revert,
            error: result.error,
        }
    }
}

impl From<CallBundleResult> for CallBundleResponse {
    fn from(result: CallBundleResult) -> Self {
        CallBundleResponse {
            bundle_hash: result.bundle_hash,
            bundle_gas_price: result.bundle_gas_price,
            coinbase_diff: result.coinbase_diff,
            eth_sent_to_coinbase: result.eth_sent_to_coinbase,
            gas_fees: result.gas_fees,
            results: result.results.into_iter().map(Into::into).collect(),
            state_block_number: result.state_block_number,
            total_gas_used: result.total_gas_used,
        }
    }
}

/// Room for the JSON of `result` with every field at its longest but `error`: a longer one
/// grows the buffer.
fn call_bundle_json_capacity(result: &CallBundleResult) -> usize {
    const FIELDS: usize = 768;
    result.results.iter().fold(FIELDS, |total, tx| {
        total
            .saturating_add(FIELDS)
            .saturating_add(tx.output.len().saturating_mul(2))
    })
}

/// Appends `result` to `out` as the JSON [`CallBundleResponse`] serializes it to, byte for
/// byte, without building one or the strings its fields serialize through.
fn write_call_bundle_result_json(
    result: &CallBundleResult,
    out: &mut Vec<u8>,
) -> serde_json::Result<()> {
    out.extend_from_slice(b"{\"bundleHash\":");
    write_hex_json(out, result.bundle_hash.as_bytes());
    out.extend_from_slice(b",\"bundleGasPrice\":");
    write_decimal_json(out, result.bundle_gas_price)?;
    out.extend_from_slice(b",\"coinbaseDiff\":");
    write_decimal_json(out, result.coinbase_diff)?;
    out.extend_from_slice(b",\"ethSentToCoinbase\":");
    write_decimal_json(out, result.eth_sent_to_coinbase)?;
    out.extend_from_slice(b",\"gasFees\":");
    write_decimal_json(out, result.gas_fees)?;
    out.extend_from_slice(b",\"results\":");
    write_json_array(out, &result.results, write_tx_result_json)?;
    out.extend_from_slice(b",\"stateBlockNumber\":");
    serde_json::to_writer(&mut *out, &result.state_block_number)?;
    out.extend_from_slice(b",\"totalGasUsed\":");
    serde_json::to_writer(&mut *out, &result.total_gas_used)?;
    out.push(b'}');
    Ok(())
}

/// Appends `result` to `out` as [`CallBundleTxResponse`] serializes it.
fn write_tx_result_json(out: &mut Vec<u8>, result: &CallBundleTxResult) -> serde_json::Result<()> {
    out.extend_from_slice(b"{\"coinbaseDiff\":");
    write_decimal_json(out, result.coinbase_diff)?;
    out.extend_from_slice(b",\"ethSentToCoinbase\":");
    write_decimal_json(out, result.eth_sent_to_coinbase)?;
    out.extend_from_slice(b",\"fromAddress\":");
    write_hex_json(out, result.from.as_bytes());
    out.extend_from_slice(b",\"gasFees\":");
    write_decimal_json(out, result.gas_fees)?;
    out.extend_from_slice(b",\"gasPrice\":");
    write_decimal_json(out, result.gas_price)?;
    out.extend_from_slice(b",\"gasUsed\":");
    serde_json::to_writer(&mut *out, &result.gas_used)?;
    out.extend_from_slice(b",\"toAddress\":");
    match &result.to {
        Some(to) => write_hex_json(out, to.as_bytes()),
        None => out.extend_from_slice(b"null"),
    }
    out.extend_from_slice(b",\"txHash\":");
    write_hex_json(out, result.tx_hash.as_bytes());
    out.extend_from_slice(if result.success {
        b",\"value\":".as_slice()
    } else {
        b",\"revert\":"
    });
    write_hex_json(out, &result.output);
    if let Some(error) = &result.error {
        out.extend_from_slice(b",\"error\":");
        write_str_json(out, error)?;
    }
    out.push(b'}');
    Ok(())
}

/// Appends `value` to `out` as a JSON string of its decimal digits.
fn write_decimal_json(out: &mut Vec<u8>, value: U256) -> serde_json::Result<()> {
    write!(out, "\"{value}\"").map_err(serde_json::Error::io)
}

struct BundleTx {
    tx: Transaction,
    sender: Address,
    blobs_bundle: Option<BlobsBundle>,
}

impl RpcHandler for CallBundleRequest {
    fn parse(params: &Option<Vec<Box<RawValue>>>) -> Result<CallBundleRequest, RpcErr> {
        let params = params
            .as_ref()
            .ok_or(RpcErr::BadParams("No params provided".to_owned()))?;
        if params.len() != 1 {
            return Err(RpcErr::BadParams(format!(
                "Expected one param, got {}",
                params.len()
            )));
        }
        let request: CallBundleRequest = serde_json::from_str(params[0].get())
            .map_err(|error| RpcErr::BadParams(error.to_string()))?;
        if request.txs.is_empty() {
            return Err(RpcErr::InvalidParams("bundle missing txs".to_string()));
        }
        if request.block_number == 0 {
            return Err(RpcErr::InvalidParams(
                "bundle missing blockNumber".to_string(),
            ));
        }
        if request.txs.len() > MAX_CALL_BUNDLE_TXS {
            return Err(RpcErr::LimitExceeded(format!(
                "too many transactions in bundle: {} > {MAX_CALL_BUNDLE_TXS}",
                request.txs.len()
            )));
        }
        // Fails early on a base fee past 64 bits or conflicting block fields.
        request.block_fields()?;
        Ok(request)
    }

    async fn handle(&self, context: RpcApiContext) -> Result<Value, RpcErr> {
        Ok(serde_json::to_value(self.handle_typed(&context).await?)?)
    }
}

impl TypedRpcHandler for CallBundleRequest {
    type Output = CallBundleResponse;

    async fn handle_typed(&self, context: &RpcApiContext) -> Result<CallBundleResponse, RpcErr> {
        self.execute(
            context.clone(),
            || (self.txs.clone(), self.state_overrides.clone()),
            |result| Ok(result.into()),
        )
        .await
    }
}

impl CallBundleRequest {
    /// [`TypedRpcHandler::call_direct`] that hands the parsed bundle to the execution
    /// rather than lending it, so its raw transactions and state overrides are moved
    /// instead of copied, and that serializes the response on the blocking pool into the
    /// bytes it is answered with.
    pub(crate) async fn call_owned(
        req: &crate::utils::RpcRequest,
        context: &RpcApiContext,
    ) -> Result<crate::response::RpcOutput, RpcErr> {
        let mut request = Self::parse(&req.params)?;
        crate::rpc::record_rpc_call(
            req,
            Box::pin(async move {
                let raw_txs = std::mem::take(&mut request.txs);
                let state_overrides = request.state_overrides.take();
                request
                    .execute(
                        context.clone(),
                        move || (raw_txs, state_overrides),
                        |result| {
                            let mut json = Vec::with_capacity(call_bundle_json_capacity(&result));
                            write_call_bundle_result_json(&result, &mut json)
                                .map_err(|error| RpcErr::Internal(error.to_string()))?;
                            Ok(crate::response::RpcOutput::Raw(json.into()))
                        },
                    )
                    .await
            }),
        )
        .await
    }

    /// Runs the bundle and hands its result to `finish`, on the blocking pool. `bundle`
    /// gives the raw transactions and the state overrides once an execution slot is held.
    async fn execute<T: Send + 'static>(
        &self,
        context: RpcApiContext,
        bundle: impl FnOnce() -> (Vec<Bytes>, Option<StateOverrideSet>),
        finish: fn(CallBundleResult) -> Result<T, RpcErr>,
    ) -> Result<T, RpcErr> {
        // One deadline for the whole request: reading the chain, waiting for an execution
        // slot, decoding and running the bundle.
        let started = Instant::now();
        let budget = self.time_budget();
        let fields = self.block_fields()?;
        let gas_cap = context.rpc_gas_cap;
        if let Some(gas_limit) = fields.gas_limit
            && gas_cap != 0
            && gas_limit > gas_cap
        {
            return Err(RpcErr::ServerError("intrinsic gas too high".to_string()));
        }

        let Some(parent) = self
            .state_block_number
            .resolve_block_header(&context.storage)
            .await?
        else {
            return Err(block_not_found(&self.state_block_number));
        };

        let chain_config = context.storage.get_chain_config();
        let env = CallBundleBlockEnv {
            number: fields.number,
            coinbase: fields.coinbase,
            timestamp: fields.timestamp,
            gas_limit: fields
                .gas_limit
                .unwrap_or_else(|| default_gas_limit(&parent, gas_cap)),
            difficulty: fields.difficulty,
            base_fee: fields.base_fee,
        };
        let mut header =
            call_bundle_next_header(&parent, &env, &chain_config).ok_or_else(|| {
                RpcErr::Internal("the state block has no valid excess blob gas".to_owned())
            })?;
        if let Some(overrides) = &self.block_overrides {
            apply_header_overrides(overrides, &mut header, &chain_config);
        }
        // The execution slot comes before the replayed block is read and the raw bundle
        // transactions are cloned, so requests waiting for one hold neither in memory.
        let permit = crate::eth::acquire_rpc_evm_permit(
            crate::eth::RpcEvmClass::Heavy,
            Some(budget.saturating_sub(started.elapsed())),
            "eth_callBundle queue timeout",
        )
        .await?;
        let (raw_txs, state_overrides) = bundle();
        let blockchain = context.blockchain.clone();
        let transaction_index = self.transaction_index;
        let bundle_number = fields.number;
        // Offload state pinning, reading the replayed block, transaction RLP decoding,
        // secp256k1 sender recovery, KZG blob validation, and bundle EVM execution together so
        // storage reads and up to 256 signed txs never block Tokio workers.
        crate::eth::spawn_rpc_evm_blocking_with_timeout(
            permit,
            budget.saturating_sub(started.elapsed()),
            CALL_BUNDLE_TIMEOUT_MESSAGE,
            move |cancelled| {
                if cancelled.load(Ordering::Acquire) {
                    return Err(RpcErr::Internal(CALL_BUNDLE_TIMEOUT_MESSAGE.to_string()));
                }
                // Pinned first, once the bundle holds an execution slot, and before the
                // replayed block is read: a durable checkpoint can prune the state while the
                // request waits, and the bundle must then fail as a pruned state, not run on a
                // later one.
                let state_view = Arc::new(crate::eth::account::pin_state(
                    &context.storage,
                    &context.blockchain,
                    &parent,
                )?);
                let replay = transaction_index
                    .map(|index| {
                        replay_before_bundle(&context.storage, &parent, bundle_number, index)
                    })
                    .transpose()?;
                let decoded = decode_bundle_txs(&raw_txs)?;
                validate_blobs(&decoded, &header, &chain_config)?;
                let state_overrides = match state_overrides.filter(|set| !set.is_empty()) {
                    Some(set) => Some(Arc::new(set.into_overrides(
                        chain_config.fork(header.timestamp),
                        blockchain.vm_type()?,
                    )?)),
                    None => None,
                };
                let txs: Vec<(Transaction, Address)> = decoded
                    .into_iter()
                    .map(|bundle_tx| (bundle_tx.tx, bundle_tx.sender))
                    .collect();
                blockchain
                    .call_bundle_with_options(
                        &parent,
                        &header,
                        &txs,
                        CallBundleOptions {
                            state_overrides,
                            replay,
                            cancelled: Some(cancelled),
                            state_view: Some(state_view),
                        },
                    )
                    .map_err(call_bundle_error_to_rpc)
                    .and_then(finish)
            },
        )
        .await
    }
}

/// The bundle block's environment as the request sets it, from its top-level fields and
/// from its `blockOverrides`.
#[derive(Debug, PartialEq)]
struct BundleBlockFields {
    number: u64,
    coinbase: Option<Address>,
    timestamp: Option<u64>,
    gas_limit: Option<u64>,
    difficulty: Option<U256>,
    base_fee: Option<u64>,
}

impl CallBundleRequest {
    /// The time the request may take: `timeout` milliseconds, the default when it is absent
    /// or zero, and never more than the maximum.
    fn time_budget(&self) -> Duration {
        match self.timeout {
            None | Some(0) => DEFAULT_CALL_BUNDLE_TIMEOUT,
            Some(millis) => Duration::from_millis(millis).min(MAX_CALL_BUNDLE_TIMEOUT),
        }
    }

    /// Merges the top-level block fields with `blockOverrides`, rejecting a field set in
    /// both places to different values, a base fee past 64 bits, and the overrides a bundle
    /// cannot honor.
    fn block_fields(&self) -> Result<BundleBlockFields, RpcErr> {
        let base_fee = self
            .base_fee
            .map(|base_fee| {
                u64::try_from(base_fee).map_err(|_| {
                    RpcErr::InvalidParams(format!("baseFee {base_fee} does not fit in 64 bits"))
                })
            })
            .transpose()?;
        let Some(overrides) = &self.block_overrides else {
            return Ok(BundleBlockFields {
                number: self.block_number,
                coinbase: self.coinbase,
                timestamp: self.timestamp,
                gas_limit: self.gas_limit,
                difficulty: self.difficulty,
                base_fee,
            });
        };
        if overrides.withdrawals.is_some() {
            return Err(RpcErr::BadParams(
                "withdrawals is not supported: a bundle runs transactions only, so there are \
                 no withdrawals to process"
                    .to_string(),
            ));
        }
        if overrides.block_hash.is_some() {
            return Err(RpcErr::BadParams(
                "blockHash is not supported: block hashes come from the chain".to_string(),
            ));
        }
        if overrides.beacon_root.is_some() && self.transaction_index.is_some() {
            return Err(RpcErr::BadParams(
                "beaconRoot cannot be combined with transactionIndex: the replayed block's \
                 system calls run with that block's own header"
                    .to_string(),
            ));
        }
        Ok(BundleBlockFields {
            number: merge_block_field("blockNumber", Some(self.block_number), overrides.number)?
                .unwrap_or(self.block_number),
            coinbase: merge_block_field("coinbase", self.coinbase, overrides.coinbase)?,
            timestamp: merge_block_field("timestamp", self.timestamp, overrides.time)?,
            gas_limit: merge_block_field("gasLimit", self.gas_limit, overrides.gas_limit)?,
            difficulty: merge_block_field("difficulty", self.difficulty, overrides.difficulty)?,
            base_fee: merge_block_field("baseFee", base_fee, overrides.base_fee_per_gas)?,
        })
    }
}

/// The value of a block field set at the top level, in `blockOverrides`, or in both to the
/// same value; set in both to different values it is an error.
fn merge_block_field<T: PartialEq>(
    name: &str,
    top_level: Option<T>,
    overridden: Option<T>,
) -> Result<Option<T>, RpcErr> {
    match (top_level, overridden) {
        (Some(top_level), Some(overridden)) if top_level != overridden => {
            Err(RpcErr::InvalidParams(format!(
                "{name} is set at the top level and in blockOverrides to different values"
            )))
        }
        (top_level, overridden) => Ok(top_level.or(overridden)),
    }
}

/// The overrides with no top-level counterpart: `prevRandao`, `blobBaseFee` (as the
/// `excess_blob_gas` that yields it) and `beaconRoot`, which reaches the EIP-4788 contract
/// through the bundle block's system call.
fn apply_header_overrides(
    overrides: &BlockOverrideSet,
    header: &mut BlockHeader,
    chain_config: &ChainConfig,
) {
    if let Some(random) = overrides.random {
        header.prev_randao = random;
    }
    if let Some(excess_blob_gas) =
        overrides.resolved_excess_blob_gas(chain_config, header.timestamp)
    {
        header.excess_blob_gas = Some(excess_blob_gas);
    }
    if let Some(beacon_root) = overrides.beacon_root {
        header.parent_beacon_block_root = Some(beacon_root);
    }
    header.hash = Default::default();
}

/// The bundle block's gas limit when the request sets none: the state block's, capped by
/// the node's RPC gas cap when it has one.
fn default_gas_limit(parent: &BlockHeader, gas_cap: u64) -> u64 {
    if gas_cap == 0 {
        parent.gas_limit
    } else {
        parent.gas_limit.min(gas_cap)
    }
}

/// The canonical block at `number` and how many of its transactions run before the
/// bundle, checked to be a child of the state block holding at least `index` transactions.
fn replay_before_bundle(
    storage: &Store,
    parent: &BlockHeader,
    number: u64,
    index: u64,
) -> Result<CallBundleReplay, RpcErr> {
    let block = storage
        .get_canonical_block_hash_sync(number)?
        .map(|hash| storage.get_block_by_hash_sync(hash))
        .transpose()?
        .flatten()
        .ok_or_else(|| {
            RpcErr::InvalidParams(format!(
                "transactionIndex needs block {number}, which is not in the chain"
            ))
        })?;
    if block.header.parent_hash != parent.hash() {
        return Err(RpcErr::InvalidParams(format!(
            "transactionIndex needs block {number} to be a child of the state block {}",
            parent.number
        )));
    }
    let count = block.body.transactions.len();
    let transaction_count = usize::try_from(index)
        .ok()
        .filter(|index| *index <= count)
        .ok_or_else(|| {
            RpcErr::InvalidParams(format!(
                "transactionIndex {index} is past the {count} transactions of block {number}"
            ))
        })?;
    Ok(CallBundleReplay {
        block,
        transaction_count,
    })
}

/// Decodes every raw transaction and recovers its sender, on the RPC build pool for
/// bundles of [`PARALLEL_DECODE_MIN_TXS`] or more. The transactions keep their order, and
/// when several are invalid the first one's error is reported, as decoding them one by one
/// would.
fn decode_bundle_txs(raw_txs: &[Bytes]) -> Result<Vec<BundleTx>, RpcErr> {
    map_each_in_order(raw_txs, PARALLEL_DECODE_MIN_TXS, |raw| {
        decode_bundle_tx(raw)
    })
    .into_iter()
    .collect()
}

/// Blob transactions must carry their sidecar, as reth decodes pooled transactions.
fn decode_bundle_tx(raw: &[u8]) -> Result<BundleTx, RpcErr> {
    if raw.is_empty() {
        return Err(RpcErr::InvalidParams("empty transaction data".to_string()));
    }
    let undecodable = || RpcErr::InvalidParams("failed to decode signed transaction".to_string());
    let (tx, blobs_bundle) = if raw[0] == TxType::EIP4844 as u8 {
        let wrapped = WrappedEIP4844Transaction::decode(&raw[1..]).map_err(|_| undecodable())?;
        if wrapped.blobs_bundle.blobs.is_empty() {
            return Err(undecodable());
        }
        (
            Transaction::EIP4844Transaction(wrapped.tx),
            Some(wrapped.blobs_bundle),
        )
    } else {
        // Hashes the bytes it decodes, once: that hash is the transaction's, and looks its
        // sender up among the ones this node recovered before.
        match Transaction::decode_canonical_seeded(raw, &NativeCrypto).map_err(|_| undecodable())? {
            Transaction::PrivilegedL2Transaction(_) => return Err(undecodable()),
            tx => (tx, None),
        }
    };
    let sender = tx
        .sender(&NativeCrypto)
        .map_err(|_| RpcErr::InvalidParams("invalid transaction signature".to_string()))?;
    Ok(BundleTx {
        tx,
        sender,
        blobs_bundle,
    })
}

fn validate_blobs(
    txs: &[BundleTx],
    header: &BlockHeader,
    chain_config: &ChainConfig,
) -> Result<(), RpcErr> {
    let blob_gas_used: u64 = txs
        .iter()
        .map(|bundle_tx| bundle_tx.tx.blob_versioned_hashes().len() as u64)
        .sum::<u64>()
        .saturating_mul(u64::from(GAS_PER_BLOB));
    if blob_gas_used == 0 {
        return Ok(());
    }
    let max_blob_gas = chain_config
        .get_fork_blob_schedule(header.timestamp)
        .map_or(PRE_CANCUN_MAX_BLOBS, |schedule| u64::from(schedule.max))
        * u64::from(GAS_PER_BLOB);
    if blob_gas_used > max_blob_gas {
        return Err(RpcErr::InvalidParams(format!(
            "blob gas usage exceeds the limit of {max_blob_gas} gas per block."
        )));
    }
    let fork = chain_config.fork(header.timestamp);
    for bundle_tx in txs {
        if let (Transaction::EIP4844Transaction(blob_tx), Some(blobs_bundle)) =
            (&bundle_tx.tx, &bundle_tx.blobs_bundle)
        {
            validate_sidecar(blob_tx, blobs_bundle, fork)?;
        }
    }
    Ok(())
}

#[cfg(feature = "c-kzg")]
fn validate_sidecar(
    tx: &ethrex_common::types::EIP4844Transaction,
    blobs_bundle: &BlobsBundle,
    fork: ethrex_common::types::Fork,
) -> Result<(), RpcErr> {
    blobs_bundle
        .validate(tx, fork)
        .map_err(|error| RpcErr::InvalidParams(error.to_string()))
}

#[cfg(not(feature = "c-kzg"))]
fn validate_sidecar(
    _tx: &ethrex_common::types::EIP4844Transaction,
    _blobs_bundle: &BlobsBundle,
    _fork: ethrex_common::types::Fork,
) -> Result<(), RpcErr> {
    Err(RpcErr::InvalidParams(
        "blob transactions need KZG support, which this build lacks".to_string(),
    ))
}

fn block_not_found(block: &BlockIdentifier) -> RpcErr {
    let block = match block {
        BlockIdentifier::Number(number) => format!("{number:#x}"),
        tag => tag.to_string(),
    };
    RpcErr::MethodError {
        code: -32001,
        message: format!("block not found: {block}"),
        data: None,
    }
}

fn call_bundle_error_to_rpc(error: CallBundleError) -> RpcErr {
    match error {
        CallBundleError::FeeCapTooLow | CallBundleError::InvalidChainId => {
            RpcErr::ServerError(error.to_string())
        }
        CallBundleError::InvalidTx(error) => invalid_tx_error(&error),
        CallBundleError::BlockGasLimitReached { .. } => {
            RpcErr::ServerError("intrinsic gas too high".to_string())
        }
        CallBundleError::InvalidReplay(message) => RpcErr::InvalidParams(message),
        CallBundleError::Cancelled => RpcErr::Internal(CALL_BUNDLE_TIMEOUT_MESSAGE.to_string()),
        CallBundleError::Internal(message) => RpcErr::Internal(message),
    }
}

/// reth's codes: `-32000` for nonce, intrinsic gas and fee-cap failures, `-32003` otherwise.
fn invalid_tx_error(error: &TxValidationError) -> RpcErr {
    let rejected = |message: String| RpcErr::MethodError {
        code: TRANSACTION_REJECTED,
        message,
        data: None,
    };
    match error {
        TxValidationError::NonceMismatch { expected, actual } if actual < expected => {
            RpcErr::ServerError(format!(
                "nonce too low: next nonce {expected}, tx nonce {actual}"
            ))
        }
        TxValidationError::NonceMismatch { .. } => {
            RpcErr::ServerError("nonce too high".to_string())
        }
        TxValidationError::IntrinsicGasTooLow => {
            RpcErr::ServerError("intrinsic gas too low".to_string())
        }
        TxValidationError::GasAllowanceExceeded { .. }
        | TxValidationError::TxMaxGasLimitExceeded { .. } => {
            RpcErr::ServerError("intrinsic gas too high".to_string())
        }
        TxValidationError::InsufficientMaxFeePerGas => {
            RpcErr::ServerError("max fee per gas less than block base fee".to_string())
        }
        TxValidationError::NonceIsMax => rejected("nonce has max value".to_string()),
        TxValidationError::InsufficientAccountFunds
        | TxValidationError::GasLimitPriceProductOverflow => {
            rejected("insufficient funds for gas * price + value".to_string())
        }
        TxValidationError::IntrinsicGasBelowFloorGasCost => {
            rejected("gas floor exceeds the gas limit".to_string())
        }
        TxValidationError::InitcodeSizeExceeded { .. } => {
            rejected("max initcode size exceeded".to_string())
        }
        TxValidationError::PriorityGreaterThanMaxFeePerGas { .. } => {
            rejected("max priority fee per gas higher than max fee per gas".to_string())
        }
        TxValidationError::InsufficientMaxFeePerBlobGas { .. } => {
            rejected("max fee per blob gas less than block blob gas fee".to_string())
        }
        TxValidationError::SenderNotEOA(_) => rejected("sender is not an EOA".to_string()),
        TxValidationError::Type1TxPreFork
        | TxValidationError::Type2TxPreFork
        | TxValidationError::Type3TxPreFork
        | TxValidationError::Type4TxPreFork
        | TxValidationError::FrameTxPreFork => {
            rejected("transaction type not supported".to_string())
        }
        TxValidationError::Type3TxZeroBlobs => {
            rejected("blob transaction missing blob hashes".to_string())
        }
        TxValidationError::Type3TxInvalidBlobVersionedHash => {
            rejected("blob hash version mismatch".to_string())
        }
        TxValidationError::Type3TxBlobCountExceeded {
            actual_blob_count, ..
        } => rejected(format!(
            "blob transaction exceeds max blobs per block; got {actual_blob_count}"
        )),
        TxValidationError::Type3TxContractCreation => {
            rejected("blob transaction is a create transaction".to_string())
        }
        TxValidationError::Type4TxAuthorizationListIsEmpty => {
            rejected("EIP-7702 authorization list has invalid fields".to_string())
        }
        other => rejected(other.to_string()),
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;
    use crate::cache::pool_dispatches;
    use crate::rpc::{DEFAULT_RPC_GAS_CAP, map_http_requests};
    use crate::test_utils::{TEST_GENESIS, context_without_p2p};
    use crate::utils::{RpcErrorMetadata, RpcRequest};
    use ethrex_common::types::{
        Block, BlockBody, EIP1559Transaction, EIP4844Transaction, Genesis, GenesisAccount,
        LegacyTransaction, TxKind,
    };
    use ethrex_crypto::Crypto;
    use ethrex_storage::{EngineType, Store};
    use secp256k1::SecretKey;
    use serde_json::json;
    use std::str::FromStr;

    const CHAIN_ID: u64 = 9;
    const GWEI: u64 = 1_000_000_000;
    const NEXT_BASE_FEE: u64 = GWEI - GWEI / 8;
    const ETHER: u128 = 1_000_000_000_000_000_000;

    /// `CALL(gas, COINBASE, CALLVALUE, 0, 0, 0, 0)`: forwards the call's value to the
    /// block's coinbase.
    const PAYER: Address = Address::repeat_byte(0xa1);
    const PAYER_CODE: &str = "600060006000600034415af100";
    /// `REVERT` with the 4 bytes `0xdeadbeef`.
    const REVERTER: Address = Address::repeat_byte(0xa2);
    const REVERTER_CODE: &str = "63deadbeef6000526004601cfd";
    /// Returns NUMBER, TIMESTAMP, BASEFEE, COINBASE and GASLIMIT as five words.
    const ENV: Address = Address::repeat_byte(0xa3);
    const ENV_CODE: &str = "436000524260205248604052416060524560805260a06000f3";
    /// Returns `BLOCKHASH(NUMBER - 1)`.
    const HASHER: Address = Address::repeat_byte(0xa4);
    const HASHER_CODE: &str = "600143034060005260206000f3";
    /// `INVALID`: halts on its first instruction.
    const INVALID: Address = Address::repeat_byte(0xa5);
    const INVALID_CODE: &str = "fe";
    /// `JUMPDEST; PUSH1 0; JUMP`: loops until its gas runs out.
    const LOOPER: Address = Address::repeat_byte(0xa6);
    const LOOPER_CODE: &str = "5b600056";
    const FRESH: Address = Address::repeat_byte(0xb1);
    /// EIP-4788 beacon roots contract.
    const BEACON_ROOTS: Address = ethrex_common::H160([
        0x00, 0x0f, 0x3d, 0xf6, 0xd7, 0x32, 0x80, 0x7e, 0xf1, 0x31, 0x9f, 0xb7, 0xb8, 0xbb, 0x85,
        0x22, 0xd0, 0xbe, 0xac, 0x02,
    ]);
    /// EIP-2935 block hash history contract.
    const HISTORY: Address = ethrex_common::H160([
        0x00, 0x00, 0xf9, 0x08, 0x27, 0xf1, 0xc5, 0x3a, 0x10, 0xcb, 0x7a, 0x02, 0x33, 0x5b, 0x17,
        0x53, 0x20, 0x00, 0x29, 0x35,
    ]);

    fn key(byte: u8) -> SecretKey {
        SecretKey::from_byte_array(&[byte; 32]).unwrap()
    }

    fn rich() -> SecretKey {
        key(0x11)
    }

    fn poor() -> SecretKey {
        key(0x22)
    }

    fn address_of(secret: &SecretKey) -> Address {
        let public = secp256k1::PublicKey::from_secret_key(secp256k1::SECP256K1, secret)
            .serialize_uncompressed();
        Address::from_slice(&NativeCrypto.keccak256(&public[1..])[12..])
    }

    async fn store() -> Store {
        let mut store = Store::new("call-bundle-test", EngineType::InMemory).unwrap();
        store.add_initial_state(genesis()).await.unwrap();
        store
    }

    fn genesis() -> Genesis {
        let mut genesis: Genesis = serde_json::from_str(TEST_GENESIS).unwrap();
        genesis.alloc.insert(
            address_of(&rich()),
            GenesisAccount {
                code: Bytes::new(),
                storage: Default::default(),
                balance: U256::from(1_000u128 * ETHER),
                nonce: 0,
            },
        );
        for (address, code) in [
            (PAYER, PAYER_CODE),
            (REVERTER, REVERTER_CODE),
            (ENV, ENV_CODE),
            (HASHER, HASHER_CODE),
            (INVALID, INVALID_CODE),
            (LOOPER, LOOPER_CODE),
        ] {
            genesis.alloc.insert(
                address,
                GenesisAccount {
                    code: Bytes::from(hex::decode(code).unwrap()),
                    storage: Default::default(),
                    balance: U256::zero(),
                    nonce: 1,
                },
            );
        }
        genesis
    }

    async fn add_block_1(store: &Store) -> BlockHeader {
        let genesis = store.get_block_header(0).unwrap().unwrap();
        let header = BlockHeader {
            parent_hash: genesis.hash(),
            number: 1,
            state_root: genesis.state_root,
            gas_limit: genesis.gas_limit,
            gas_used: 20_000_000,
            timestamp: genesis.timestamp + 12,
            base_fee_per_gas: Some(NEXT_BASE_FEE),
            coinbase: Address::repeat_byte(0xbe),
            hash: Default::default(),
            ..genesis
        };
        let block = Block::new(header.clone(), BlockBody::default());
        let hash = block.hash();
        store.add_block(block).await.unwrap();
        store
            .forkchoice_update(vec![], 1, hash, None, None)
            .await
            .unwrap();
        header
    }

    /// Adds block 1, holding `txs`, on top of the genesis and makes it canonical.
    async fn add_block_1_with(store: &Store, txs: Vec<Transaction>) -> BlockHeader {
        let genesis = store.get_block_header(0).unwrap().unwrap();
        let header = BlockHeader {
            parent_hash: genesis.hash(),
            number: 1,
            timestamp: genesis.timestamp + 12,
            base_fee_per_gas: Some(NEXT_BASE_FEE),
            coinbase: Address::repeat_byte(0xbe),
            hash: Default::default(),
            ..genesis
        };
        let block = Block::new(
            header.clone(),
            BlockBody {
                transactions: txs,
                ..Default::default()
            },
        );
        let hash = block.hash();
        store.add_block(block).await.unwrap();
        store
            .forkchoice_update(vec![], 1, hash, None, None)
            .await
            .unwrap();
        header
    }

    fn sign(mut tx: Transaction, secret: &SecretKey) -> Transaction {
        if let Transaction::LegacyTransaction(legacy) = &mut tx {
            legacy.v = U256::from(35 + 2 * CHAIN_ID);
        }
        let (payload, _) = tx.signing_payload().unwrap().unwrap();
        let message = secp256k1::Message::from_digest(NativeCrypto.keccak256(&payload));
        let (recovery_id, signature) = secp256k1::SECP256K1
            .sign_ecdsa_recoverable(&message, secret)
            .serialize_compact();
        let r = U256::from_big_endian(&signature[..32]);
        let s = U256::from_big_endian(&signature[32..]);
        let parity = i32::from(recovery_id) != 0;
        match &mut tx {
            Transaction::LegacyTransaction(legacy) => {
                legacy.r = r;
                legacy.s = s;
                legacy.v = U256::from(35 + 2 * CHAIN_ID + u64::from(parity));
            }
            Transaction::EIP1559Transaction(eip1559) => {
                eip1559.signature_r = r;
                eip1559.signature_s = s;
                eip1559.signature_y_parity = U256::from(u8::from(parity));
            }
            _ => unreachable!("only legacy and EIP-1559 test transactions"),
        }
        tx
    }

    struct Tx {
        nonce: u64,
        to: TxKind,
        value: u128,
        gas: u64,
        max_fee: u64,
        priority_fee: u64,
        data: Bytes,
        chain_id: u64,
    }

    impl Default for Tx {
        fn default() -> Self {
            Tx {
                nonce: 0,
                to: TxKind::Call(FRESH),
                value: 0,
                gas: 21_000,
                max_fee: 2 * GWEI,
                priority_fee: GWEI,
                data: Bytes::new(),
                chain_id: CHAIN_ID,
            }
        }
    }

    impl Tx {
        fn signed(self, secret: &SecretKey) -> Transaction {
            sign(
                Transaction::EIP1559Transaction(EIP1559Transaction {
                    chain_id: self.chain_id,
                    nonce: self.nonce,
                    max_priority_fee_per_gas: U256::from(self.priority_fee),
                    max_fee_per_gas: U256::from(self.max_fee),
                    gas_limit: self.gas,
                    to: self.to,
                    value: U256::from(self.value),
                    data: self.data,
                    ..Default::default()
                }),
                secret,
            )
        }
    }

    fn raw(tx: &Transaction) -> String {
        format!("0x{}", hex::encode(tx.encode_canonical_to_vec()))
    }

    fn hash(tx: &Transaction) -> String {
        format!("{:#x}", tx.hash(&NativeCrypto))
    }

    async fn call_bundle_on(store: Store, bundle: Value) -> Result<Value, RpcErr> {
        let context = context_without_p2p(store);
        let request: RpcRequest = serde_json::from_value(json!({
            "jsonrpc": "2.0", "id": 1, "method": "eth_callBundle", "params": [bundle],
        }))
        .unwrap();
        map_http_requests(&request, context.clone()).await
    }

    async fn call_bundle(bundle: Value) -> Result<Value, RpcErr> {
        call_bundle_on(store().await, bundle).await
    }

    fn error(err: RpcErr) -> (i32, String) {
        let metadata = RpcErrorMetadata::from(err);
        (metadata.code, metadata.message)
    }

    async fn call_bundle_err(bundle: Value) -> (i32, String) {
        error(call_bundle(bundle).await.unwrap_err())
    }

    fn wei(value: &Value) -> u128 {
        value.as_str().unwrap().parse().unwrap()
    }

    fn word(output: &str, index: usize) -> U256 {
        let bytes = hex::decode(output.trim_start_matches("0x")).unwrap();
        U256::from_big_endian(&bytes[index * 32..(index + 1) * 32])
    }

    /// On EthrexDB a state block below the durable checkpoint SHALL be reported as pruned
    /// history once the node is synced, before any block to replay is read, and one inside the
    /// retained window SHALL run.
    #[cfg(feature = "ethrexdb")]
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn ethrexdb_state_blocks_below_the_durable_checkpoint_are_pruned() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::new(dir.path(), EngineType::EthrexDbHybrid).unwrap();
        store.add_initial_state(genesis()).await.unwrap();
        let mut head = store.get_block_header(0).unwrap().unwrap();
        for _ in 0..130 {
            head = crate::test_utils::add_ethrexdb_block(&store, &head).await;
        }
        assert_eq!(
            store.wait_for_inline_merkle_v2_checkpoints_for_test().await,
            None
        );
        assert_eq!(store.inline_merkle_v2_durable_head_block().unwrap().0, 2);
        let context = context_without_p2p(store);
        context.blockchain.set_synced();
        let bundle = |state_block: &str| {
            let request: RpcRequest = serde_json::from_value(json!({
                "jsonrpc": "2.0", "id": 1, "method": "eth_callBundle", "params": [{
                    "txs": [raw(&Tx::default().signed(&rich()))],
                    "blockNumber": "0x83",
                    "stateBlockNumber": state_block,
                }],
            }))
            .unwrap();
            let context = context.clone();
            async move { map_http_requests(&request, context).await }
        };

        let (code, message) = error(bundle("0x1").await.unwrap_err());
        assert_eq!(code, 4444, "{message}");
        // A transaction index block 2 does not have, which reading it would report.
        let request: RpcRequest = serde_json::from_value(json!({
            "jsonrpc": "2.0", "id": 1, "method": "eth_callBundle", "params": [{
                "txs": [raw(&Tx::default().signed(&rich()))],
                "blockNumber": "0x2",
                "stateBlockNumber": "0x1",
                "transactionIndex": 1000,
            }],
        }))
        .unwrap();
        let (code, message) = error(
            map_http_requests(&request, context.clone())
                .await
                .unwrap_err(),
        );
        assert_eq!(code, 4444, "{message}");
        let response = bundle("0x2").await.unwrap();
        assert_eq!(response["stateBlockNumber"], 2);
        assert_eq!(response["results"][0]["gasUsed"], 21_000);
    }

    /// On EthrexDB, a state block whose state a durable checkpoint seals away while the bundle
    /// opens it SHALL be reported as pruned history, not as an internal error.
    #[cfg(feature = "ethrexdb")]
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn ethrexdb_state_sealed_while_the_bundle_opens_it_is_pruned() {
        use ethrex_storage::backend::ethrexdb_hybrid::EthrexDbHybridBackend;

        let dir = tempfile::tempdir().unwrap();
        let backend = Arc::new(EthrexDbHybridBackend::open(dir.path(), 16 * 1024 * 1024).unwrap());
        let mut store = Store::from_backend_for_test(backend.clone(), dir.path()).unwrap();
        store.add_initial_state(genesis()).await.unwrap();
        let mut head = store.get_block_header(0).unwrap().unwrap();
        for _ in 0..20 {
            head = crate::test_utils::add_ethrexdb_block(&store, &head).await;
        }
        assert_eq!(
            store.wait_for_inline_merkle_v2_checkpoints_for_test().await,
            None
        );
        // Old enough to be outside the recent heads' shared views, so its state is opened.
        let state_block = store.get_block_header(5).unwrap().unwrap();
        assert!(store.has_block_state(&state_block).unwrap());

        // Seal up to the tip right before the snapshot of the state block's state opens.
        let sealing = store.clone();
        let sealed_root = state_block.state_root;
        backend.set_snapshot_open_hook(Some(Arc::new(move |root| {
            if root == sealed_root {
                sealing.flush_all_cfs().unwrap();
            }
        })));
        let context = context_without_p2p(store.clone());
        context.blockchain.set_synced();
        let request: RpcRequest = serde_json::from_value(json!({
            "jsonrpc": "2.0", "id": 1, "method": "eth_callBundle", "params": [{
                "txs": [raw(&Tx::default().signed(&rich()))],
                "blockNumber": "0x6",
                "stateBlockNumber": "0x5",
            }],
        }))
        .unwrap();
        let response = map_http_requests(&request, context.clone()).await;
        // Drops the store handle the hook holds.
        backend.set_snapshot_open_hook(None);

        let (code, message) = error(response.unwrap_err());
        assert_eq!(code, 4444, "{message}");
        assert!(!store.has_block_state(&state_block).unwrap());
    }

    #[tokio::test]
    async fn plain_transfer() {
        let tx = Tx {
            value: ETHER,
            ..Default::default()
        }
        .signed(&rich());
        let response = call_bundle(json!({
            "txs": [raw(&tx)], "blockNumber": "0x1", "stateBlockNumber": "latest",
        }))
        .await
        .unwrap();
        let fees = 21_000 * u128::from(GWEI);
        let result = &response["results"][0];
        assert_eq!(result["txHash"], hash(&tx));
        assert_eq!(result["fromAddress"], format!("{:#x}", address_of(&rich())));
        assert_eq!(result["toAddress"], format!("{FRESH:#x}"));
        assert_eq!(result["gasUsed"], 21_000);
        assert_eq!(result["gasPrice"], GWEI.to_string());
        assert_eq!(result["gasFees"], fees.to_string());
        assert_eq!(result["coinbaseDiff"], fees.to_string());
        assert_eq!(result["ethSentToCoinbase"], "0");
        assert_eq!(result["value"], "0x");
        assert!(result.get("revert").is_none());
        assert_eq!(response["coinbaseDiff"], fees.to_string());
        assert_eq!(response["gasFees"], fees.to_string());
        assert_eq!(response["ethSentToCoinbase"], "0");
        assert_eq!(response["bundleGasPrice"], GWEI.to_string());
        assert_eq!(response["totalGasUsed"], 21_000);
        assert_eq!(response["stateBlockNumber"], 0);
    }

    /// The bytes `eth_callBundle` answers with on the public endpoints SHALL be the typed
    /// response's serialization, byte for byte, for transfers, reverts and state overrides.
    #[tokio::test]
    async fn owned_bundle_bytes_match_the_typed_response() {
        use crate::response::RpcOutput;
        let reverting = Tx {
            to: TxKind::Call(REVERTER),
            gas: 100_000,
            ..Default::default()
        }
        .signed(&rich());
        let first_transfer = Tx {
            value: ETHER,
            ..Default::default()
        }
        .signed(&rich());
        let transfer = Tx {
            nonce: 1,
            value: ETHER,
            ..Default::default()
        }
        .signed(&rich());
        let context = context_without_p2p(store().await);
        let bundles = [
            json!({
                "txs": [raw(&first_transfer)], "blockNumber": "0x1", "stateBlockNumber": "latest",
            }),
            json!({
                "txs": [raw(&reverting), raw(&transfer)], "blockNumber": "0x1",
                "stateBlockNumber": "latest", "coinbase": format!("{:#x}", Address::repeat_byte(0xcb)),
            }),
            json!({
                "txs": [raw(&reverting)], "blockNumber": "0x1", "stateBlockNumber": "latest",
                "stateOverrides": {format!("{FRESH:#x}"): {"balance": "0x1"}},
            }),
        ];
        for bundle in bundles {
            let request: RpcRequest = serde_json::from_value(json!({
                "jsonrpc": "2.0", "id": 1, "method": "eth_callBundle", "params": [bundle],
            }))
            .unwrap();
            let owned = CallBundleRequest::call_owned(&request, &context).await;
            let typed = CallBundleRequest::parse(&request.params)
                .unwrap()
                .handle_typed(&context)
                .await;
            match (owned, typed) {
                (Ok(RpcOutput::Raw(owned)), Ok(typed)) => assert_eq!(
                    owned.as_ref(),
                    serde_json::to_vec(&typed).unwrap().as_slice(),
                    "{bundle}"
                ),
                (owned, typed) => panic!("{bundle}: {owned:?} / {:?}", typed.map(|_| ())),
            }
        }
    }

    #[tokio::test]
    async fn direct_coinbase_payment_is_eth_sent_to_coinbase() {
        let coinbase = Address::repeat_byte(0xcb);
        let tx = Tx {
            to: TxKind::Call(PAYER),
            value: ETHER,
            gas: 100_000,
            ..Default::default()
        }
        .signed(&rich());
        let response = call_bundle(json!({
            "txs": [raw(&tx)], "blockNumber": "0x1", "stateBlockNumber": "0x0",
            "coinbase": format!("{coinbase:#x}"),
        }))
        .await
        .unwrap();
        let result = &response["results"][0];
        let gas_used = u128::from(result["gasUsed"].as_u64().unwrap());
        assert!(gas_used > 21_000);
        let fees = gas_used * u128::from(GWEI);
        assert_eq!(wei(&result["gasFees"]), fees);
        assert_eq!(wei(&result["ethSentToCoinbase"]), ETHER);
        assert_eq!(wei(&result["coinbaseDiff"]), ETHER + fees);
        assert_eq!(wei(&response["ethSentToCoinbase"]), ETHER);
        assert_eq!(wei(&response["coinbaseDiff"]), ETHER + fees);
        assert_eq!(
            wei(&response["bundleGasPrice"]),
            (ETHER + fees) / gas_used,
            "bundleGasPrice is coinbaseDiff / totalGasUsed"
        );
    }

    #[tokio::test]
    async fn gas_fees_use_the_effective_tip_over_the_next_base_fee() {
        let legacy = sign(
            Transaction::LegacyTransaction(LegacyTransaction {
                nonce: 0,
                gas_price: U256::from(3 * GWEI),
                gas: 21_000,
                to: TxKind::Call(FRESH),
                ..Default::default()
            }),
            &rich(),
        );
        let capped = Tx {
            nonce: 1,
            max_fee: GWEI + GWEI / 2,
            priority_fee: GWEI,
            ..Default::default()
        }
        .signed(&rich());
        let response = call_bundle(json!({
            "txs": [raw(&legacy), raw(&capped)], "blockNumber": "0x1", "stateBlockNumber": "latest",
        }))
        .await
        .unwrap();
        let legacy_tip = 3 * GWEI - NEXT_BASE_FEE;
        let capped_tip = GWEI + GWEI / 2 - NEXT_BASE_FEE;
        let results = &response["results"];
        assert_eq!(results[0]["gasPrice"], legacy_tip.to_string());
        assert_eq!(wei(&results[0]["gasFees"]), 21_000 * u128::from(legacy_tip));
        assert_eq!(results[1]["gasPrice"], capped_tip.to_string());
        assert_eq!(wei(&results[1]["gasFees"]), 21_000 * u128::from(capped_tip));
        let total = 21_000 * u128::from(legacy_tip + capped_tip);
        assert_eq!(wei(&response["gasFees"]), total);
        assert_eq!(wei(&response["coinbaseDiff"]), total);
        assert_eq!(response["totalGasUsed"], 42_000);
        assert_eq!(wei(&response["bundleGasPrice"]), total / 42_000);
    }

    #[tokio::test]
    async fn revert_is_a_result_and_the_bundle_continues() {
        let reverting = Tx {
            to: TxKind::Call(REVERTER),
            gas: 100_000,
            ..Default::default()
        }
        .signed(&rich());
        let transfer = Tx {
            nonce: 1,
            value: 1,
            ..Default::default()
        }
        .signed(&rich());
        let response = call_bundle(json!({
            "txs": [raw(&reverting), raw(&transfer)], "blockNumber": "0x1", "stateBlockNumber": "latest",
        }))
        .await
        .unwrap();
        let results = &response["results"];
        assert_eq!(results[0]["revert"], "0xdeadbeef");
        assert!(results[0].get("value").is_none());
        let reverted_gas = results[0]["gasUsed"].as_u64().unwrap();
        assert!(reverted_gas > 21_000);
        assert_eq!(
            wei(&results[0]["gasFees"]),
            u128::from(reverted_gas) * u128::from(GWEI)
        );
        assert_eq!(results[0]["coinbaseDiff"], results[0]["gasFees"]);
        assert_eq!(results[1]["value"], "0x");
        assert!(results[1].get("revert").is_none());
        assert_eq!(response["totalGasUsed"], reverted_gas + 21_000);
    }

    #[tokio::test]
    async fn transactions_chain_state() {
        let rich_to_poor = Tx {
            to: TxKind::Call(address_of(&poor())),
            value: ETHER,
            ..Default::default()
        }
        .signed(&rich());
        let rich_again = Tx {
            nonce: 1,
            ..Default::default()
        }
        .signed(&rich());
        let poor_spends = Tx {
            value: ETHER / 2,
            ..Default::default()
        }
        .signed(&poor());
        let response = call_bundle(json!({
            "txs": [raw(&rich_to_poor), raw(&rich_again), raw(&poor_spends)],
            "blockNumber": "0x1", "stateBlockNumber": "latest",
        }))
        .await
        .unwrap();
        let results = response["results"].as_array().unwrap();
        assert_eq!(results.len(), 3);
        assert!(results.iter().all(|result| result.get("revert").is_none()));
        assert_eq!(
            results[2]["fromAddress"],
            format!("{:#x}", address_of(&poor()))
        );
        assert_eq!(response["totalGasUsed"], 63_000);
    }

    #[tokio::test]
    async fn invalid_transactions_fail_the_bundle_with_reths_errors() {
        let nonce_too_high = Tx {
            nonce: 5,
            ..Default::default()
        }
        .signed(&rich());
        assert_eq!(
            call_bundle_err(json!({
                "txs": [raw(&nonce_too_high)], "blockNumber": "0x1", "stateBlockNumber": "latest",
            }))
            .await,
            (-32000, "nonce too high".to_string())
        );

        let first = Tx::default().signed(&rich());
        assert_eq!(
            call_bundle_err(json!({
                "txs": [raw(&first), raw(&first)], "blockNumber": "0x1", "stateBlockNumber": "latest",
            }))
            .await,
            (
                -32000,
                "nonce too low: next nonce 1, tx nonce 0".to_string()
            )
        );

        let unfunded = Tx::default().signed(&poor());
        assert_eq!(
            call_bundle_err(json!({
                "txs": [raw(&unfunded)], "blockNumber": "0x1", "stateBlockNumber": "latest",
            }))
            .await,
            (
                -32003,
                "insufficient funds for gas * price + value".to_string()
            )
        );

        let wrong_chain = Tx {
            chain_id: 1,
            ..Default::default()
        }
        .signed(&rich());
        assert_eq!(
            call_bundle_err(json!({
                "txs": [raw(&wrong_chain)], "blockNumber": "0x1", "stateBlockNumber": "latest",
            }))
            .await,
            (-32000, "invalid chain ID".to_string())
        );
    }

    #[tokio::test]
    async fn fee_cap_below_the_base_fee_is_rejected() {
        let tx = Tx::default().signed(&rich());
        assert_eq!(
            call_bundle_err(json!({
                "txs": [raw(&tx)], "blockNumber": "0x1", "stateBlockNumber": "latest",
                "baseFee": format!("{:#x}", 3 * GWEI),
            }))
            .await,
            (
                -32000,
                "max fee per gas less than block base fee".to_string()
            )
        );
        assert_eq!(
            call_bundle_err(json!({
                "txs": [raw(&tx)], "blockNumber": "0x1", "stateBlockNumber": "latest",
                "baseFee": format!("{:#x}", u64::MAX),
            }))
            .await
            .0,
            -32000
        );
    }

    #[tokio::test]
    async fn gas_limit_bounds() {
        let tx = Tx {
            gas: 100_000,
            ..Default::default()
        }
        .signed(&rich());
        assert_eq!(
            call_bundle_err(json!({
                "txs": [raw(&tx)], "blockNumber": "0x1", "stateBlockNumber": "latest",
                "gasLimit": DEFAULT_RPC_GAS_CAP + 1,
            }))
            .await,
            (-32000, "intrinsic gas too high".to_string())
        );
        assert_eq!(
            call_bundle_err(json!({
                "txs": [raw(&tx)], "blockNumber": "0x1", "stateBlockNumber": "latest",
                "gasLimit": "0xc350",
            }))
            .await,
            (-32000, "intrinsic gas too high".to_string())
        );
    }

    #[tokio::test]
    async fn the_bundle_has_to_fit_the_block_gas_limit() {
        let first = Tx::default().signed(&rich());
        let second = Tx {
            nonce: 1,
            ..Default::default()
        }
        .signed(&rich());
        // Each transaction fits the block on its own; together they do not.
        assert_eq!(
            call_bundle_err(json!({
                "txs": [raw(&first), raw(&second)], "blockNumber": "0x1",
                "stateBlockNumber": "latest", "gasLimit": 30_000,
            }))
            .await,
            (-32000, "intrinsic gas too high".to_string())
        );
        let response = call_bundle(json!({
            "txs": [raw(&first), raw(&second)], "blockNumber": "0x1",
            "stateBlockNumber": "latest", "gasLimit": 42_000,
        }))
        .await
        .unwrap();
        assert_eq!(response["totalGasUsed"], 42_000);
    }

    #[tokio::test]
    async fn blockhash_resolves_up_to_the_state_block_and_is_zero_past_it() {
        let store = store().await;
        let block_1 = add_block_1(&store).await;
        let tx = Tx {
            to: TxKind::Call(HASHER),
            gas: 100_000,
            ..Default::default()
        }
        .signed(&rich());
        let previous_hash = |block_number: &str| {
            let store = store.clone();
            let bundle = json!({
                "txs": [raw(&tx)], "blockNumber": block_number, "stateBlockNumber": "latest",
            });
            async move {
                let response = call_bundle_on(store, bundle).await.unwrap();
                response["results"][0]["value"]
                    .as_str()
                    .unwrap()
                    .to_string()
            }
        };
        // Right after the state block, BLOCKHASH(1) is the state block's hash.
        assert_eq!(previous_hash("0x2").await, format!("{:#x}", block_1.hash()));
        // Further ahead, BLOCKHASH(29) is a block that does not exist yet: zero, not an
        // error.
        assert_eq!(previous_hash("0x1e").await, format!("{:#x}", H256::zero()));
    }

    async fn env_words(store: Store, overrides: Value) -> (Value, [U256; 5]) {
        let tx = Tx {
            to: TxKind::Call(ENV),
            gas: 100_000,
            max_fee: 10 * GWEI,
            ..Default::default()
        }
        .signed(&rich());
        let mut bundle =
            json!({"txs": [raw(&tx)], "blockNumber": "0x64", "stateBlockNumber": "latest"});
        for (key, value) in overrides.as_object().unwrap() {
            bundle[key] = value.clone();
        }
        let response = call_bundle_on(store, bundle).await.unwrap();
        let value = response["results"][0]["value"]
            .as_str()
            .unwrap()
            .to_string();
        (response, [0, 1, 2, 3, 4].map(|index| word(&value, index)))
    }

    #[tokio::test]
    async fn block_env_defaults() {
        let store = store().await;
        let genesis = store.get_block_header(0).unwrap().unwrap();
        let (response, [number, timestamp, base_fee, coinbase, gas_limit]) =
            env_words(store, json!({})).await;
        assert_eq!(number, U256::from(100));
        assert_eq!(timestamp, U256::from(genesis.timestamp + 12));
        assert_eq!(base_fee, U256::from(NEXT_BASE_FEE));
        assert_eq!(coinbase, U256::from_big_endian(genesis.coinbase.as_bytes()));
        // The state block's gas limit, which the node's RPC gas cap does not lower.
        assert!(genesis.gas_limit < DEFAULT_RPC_GAS_CAP);
        assert_eq!(gas_limit, U256::from(genesis.gas_limit));
        assert_eq!(response["stateBlockNumber"], 0);
    }

    #[tokio::test]
    async fn block_env_overrides() {
        let coinbase = Address::repeat_byte(0xcb);
        let (response, [number, timestamp, base_fee, coinbase_word, gas_limit]) = env_words(
            store().await,
            json!({
                "blockNumber": 1234,
                "timestamp": 2_000_000_000u64,
                "baseFee": "0x7",
                "coinbase": format!("{coinbase:#x}"),
                "gasLimit": "30000000",
                "difficulty": "0x0",
            }),
        )
        .await;
        assert_eq!(number, U256::from(1234));
        assert_eq!(timestamp, U256::from(2_000_000_000u64));
        assert_eq!(base_fee, U256::from(7));
        assert_eq!(coinbase_word, U256::from_big_endian(coinbase.as_bytes()));
        assert_eq!(gas_limit, U256::from(30_000_000));
        assert_eq!(response["results"][0]["gasPrice"], GWEI.to_string());
    }

    #[tokio::test]
    async fn state_block_number_takes_numbers_and_tags() {
        let store = store().await;
        let block_1 = add_block_1(&store).await;
        let next_base_fee = NEXT_BASE_FEE + NEXT_BASE_FEE * 3 / 40;
        for (state_block, number) in [
            ("latest", 1),
            ("LATEST", 1),
            ("pending", 1),
            ("0x1", 1),
            ("0x0", 0),
            ("earliest", 0),
        ] {
            let (response, [_, timestamp, base_fee, coinbase, _]) =
                env_words(store.clone(), json!({ "stateBlockNumber": state_block })).await;
            assert_eq!(response["stateBlockNumber"], number, "{state_block}");
            if number == 1 {
                assert_eq!(timestamp, U256::from(block_1.timestamp + 12));
                assert_eq!(base_fee, U256::from(next_base_fee));
                assert_eq!(coinbase, U256::from_big_endian(block_1.coinbase.as_bytes()));
            }
        }
    }

    #[tokio::test]
    async fn unknown_state_block() {
        let tx = Tx::default().signed(&rich());
        assert_eq!(
            call_bundle_err(json!({
                "txs": [raw(&tx)], "blockNumber": "0x11", "stateBlockNumber": "0x10",
            }))
            .await,
            (-32001, "block not found: 0x10".to_string())
        );
        assert_eq!(
            call_bundle_err(json!({
                "txs": [raw(&tx)], "blockNumber": "0x11", "stateBlockNumber": 16,
            }))
            .await,
            (-32001, "block not found: 0x10".to_string())
        );
        assert_eq!(
            call_bundle_err(json!({
                "txs": [raw(&tx)], "blockNumber": "0x11", "stateBlockNumber": "16",
            }))
            .await,
            (-32001, "block not found: 0x10".to_string())
        );
    }

    #[tokio::test]
    async fn request_shape_errors() {
        let tx = raw(&Tx::default().signed(&rich()));
        assert_eq!(
            call_bundle_err(json!({"txs": [], "blockNumber": "0x1", "stateBlockNumber": "latest"}))
                .await,
            (-32602, "bundle missing txs".to_string())
        );
        assert_eq!(
            call_bundle_err(
                json!({"txs": [tx], "blockNumber": "0x0", "stateBlockNumber": "latest"})
            )
            .await,
            (-32602, "bundle missing blockNumber".to_string())
        );
        assert_eq!(
            call_bundle_err(json!({"txs": [tx], "stateBlockNumber": "latest"}))
                .await
                .0,
            -32602
        );
        assert_eq!(
            call_bundle_err(json!({"txs": [tx], "blockNumber": "0x1"}))
                .await
                .0,
            -32602
        );
        let too_many = vec![tx.clone(); MAX_CALL_BUNDLE_TXS + 1];
        assert_eq!(
            call_bundle_err(
                json!({"txs": too_many, "blockNumber": "0x1", "stateBlockNumber": "latest"})
            )
            .await
            .0,
            -32005
        );
    }

    #[tokio::test]
    async fn malformed_raw_transactions() {
        let bundle =
            |tx: &str| json!({"txs": [tx], "blockNumber": "0x1", "stateBlockNumber": "latest"});
        let undecodable = (-32602, "failed to decode signed transaction".to_string());
        assert_eq!(call_bundle_err(bundle("0x1234")).await, undecodable);
        assert_eq!(
            call_bundle_err(bundle("0x")).await,
            (-32602, "empty transaction data".to_string())
        );
        let trailing = format!("{}00", raw(&Tx::default().signed(&rich())));
        assert_eq!(call_bundle_err(bundle(&trailing)).await, undecodable);
        let blobless = Transaction::EIP4844Transaction(EIP4844Transaction {
            chain_id: CHAIN_ID,
            to: FRESH,
            blob_versioned_hashes: vec![H256::repeat_byte(1)],
            ..Default::default()
        });
        assert_eq!(call_bundle_err(bundle(&raw(&blobless))).await, undecodable);
        let unsigned = Transaction::EIP1559Transaction(EIP1559Transaction {
            chain_id: CHAIN_ID,
            gas_limit: 21_000,
            to: TxKind::Call(FRESH),
            ..Default::default()
        });
        assert_eq!(
            call_bundle_err(bundle(&raw(&unsigned))).await,
            (-32602, "invalid transaction signature".to_string())
        );
        assert_eq!(call_bundle_err(bundle("0xzz")).await.0, -32602);
    }

    #[tokio::test]
    async fn bundle_hash_is_keccak_of_the_tx_hashes() {
        let first = Tx::default().signed(&rich());
        let second = Tx {
            nonce: 1,
            ..Default::default()
        }
        .signed(&rich());
        let response = call_bundle(json!({
            "txs": [raw(&first), raw(&second)], "blockNumber": "0x1", "stateBlockNumber": "latest",
        }))
        .await
        .unwrap();
        let mut hashes = first.hash(&NativeCrypto).as_bytes().to_vec();
        hashes.extend_from_slice(second.hash(&NativeCrypto).as_bytes());
        assert_eq!(
            response["bundleHash"],
            format!("{:#x}", H256(NativeCrypto.keccak256(&hashes)))
        );
        assert_eq!(response["results"][0]["txHash"], hash(&first));
        assert_eq!(response["results"][1]["txHash"], hash(&second));
        assert_eq!(response["bundleGasPrice"], GWEI.to_string());
    }

    async fn mixed_bundle_response() -> Value {
        let success = Tx {
            to: TxKind::Call(PAYER),
            value: ETHER,
            gas: 100_000,
            ..Default::default()
        }
        .signed(&rich());
        let reverting = Tx {
            nonce: 1,
            to: TxKind::Call(REVERTER),
            gas: 100_000,
            ..Default::default()
        }
        .signed(&rich());
        let creation = Tx {
            nonce: 2,
            to: TxKind::Create,
            gas: 100_000,
            data: Bytes::from(hex::decode("600060005360016000f3").unwrap()),
            ..Default::default()
        }
        .signed(&rich());
        call_bundle(json!({
            "txs": [raw(&success), raw(&reverting), raw(&creation)],
            "blockNumber": "0x1", "stateBlockNumber": "latest",
        }))
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn response_matches_alloys_wire_format() {
        let response = mixed_bundle_response().await;
        let keys = |value: &Value| {
            let mut keys: Vec<String> = value.as_object().unwrap().keys().cloned().collect();
            keys.sort();
            keys
        };
        assert_eq!(
            keys(&response),
            [
                "bundleGasPrice",
                "bundleHash",
                "coinbaseDiff",
                "ethSentToCoinbase",
                "gasFees",
                "results",
                "stateBlockNumber",
                "totalGasUsed"
            ]
        );
        let tx_keys = |last: &'static str| {
            let mut keys = vec![
                "coinbaseDiff",
                "ethSentToCoinbase",
                "fromAddress",
                "gasFees",
                "gasPrice",
                "gasUsed",
                "toAddress",
                "txHash",
                last,
            ];
            keys.sort();
            keys
        };
        let results = response["results"].as_array().unwrap();
        assert_eq!(keys(&results[0]), tx_keys("value"));
        let mut reverted_keys = tx_keys("revert");
        reverted_keys.push("error");
        reverted_keys.sort();
        assert_eq!(keys(&results[1]), reverted_keys);
        assert_eq!(keys(&results[2]), tx_keys("value"));
        assert!(results[2]["toAddress"].is_null());
        assert_eq!(results[2]["value"], "0x00");

        let is_decimal = |value: &Value| {
            let text = value.as_str().unwrap();
            !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit())
        };
        for field in [
            "bundleGasPrice",
            "coinbaseDiff",
            "ethSentToCoinbase",
            "gasFees",
        ] {
            assert!(is_decimal(&response[field]), "{field}: {}", response[field]);
        }
        assert!(response["stateBlockNumber"].is_u64());
        assert!(response["totalGasUsed"].is_u64());
        assert_eq!(response["bundleHash"].as_str().unwrap().len(), 66);
        for result in results {
            for field in ["coinbaseDiff", "ethSentToCoinbase", "gasFees", "gasPrice"] {
                assert!(is_decimal(&result[field]), "{field}: {}", result[field]);
            }
            assert!(result["gasUsed"].is_u64());
            assert_eq!(result["txHash"].as_str().unwrap().len(), 66);
            assert_eq!(result["fromAddress"].as_str().unwrap().len(), 42);
        }
    }

    fn alloy_numeric<'de, D: Deserializer<'de>>(d: D) -> Result<U256, D::Error> {
        match Value::deserialize(d)? {
            Value::String(text) => match text.parse::<u128>() {
                Ok(value) => Ok(U256::from(value)),
                Err(_) => U256::from_str(text.trim_start_matches("0x")).map_err(D::Error::custom),
            },
            Value::Number(number) => number
                .as_u64()
                .map(U256::from)
                .ok_or_else(|| D::Error::custom("invalid u256")),
            _ => Err(D::Error::custom("invalid u256")),
        }
    }

    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    #[allow(dead_code)]
    struct AlloyResponse {
        bundle_hash: H256,
        #[serde(deserialize_with = "alloy_numeric")]
        bundle_gas_price: U256,
        #[serde(deserialize_with = "alloy_numeric")]
        coinbase_diff: U256,
        #[serde(deserialize_with = "alloy_numeric")]
        eth_sent_to_coinbase: U256,
        #[serde(deserialize_with = "alloy_numeric")]
        gas_fees: U256,
        results: Vec<AlloyTxResult>,
        state_block_number: u64,
        total_gas_used: u64,
    }

    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    #[allow(dead_code)]
    struct AlloyTxResult {
        #[serde(deserialize_with = "alloy_numeric")]
        coinbase_diff: U256,
        #[serde(deserialize_with = "alloy_numeric")]
        eth_sent_to_coinbase: U256,
        from_address: Address,
        #[serde(deserialize_with = "alloy_numeric")]
        gas_fees: U256,
        #[serde(deserialize_with = "alloy_numeric")]
        gas_price: U256,
        gas_used: u64,
        to_address: Option<Address>,
        tx_hash: H256,
        #[serde(default, with = "opt_bytes")]
        value: Option<Bytes>,
        #[serde(default, with = "opt_bytes")]
        revert: Option<Bytes>,
    }

    mod opt_bytes {
        use super::*;
        pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Option<Bytes>, D::Error> {
            Option::<String>::deserialize(d)?
                .map(|text| {
                    hex::decode(text.trim_start_matches("0x"))
                        .map(Bytes::from)
                        .map_err(D::Error::custom)
                })
                .transpose()
        }
        #[allow(dead_code)]
        pub fn serialize<S: Serializer>(_: &Option<Bytes>, _: S) -> Result<S::Ok, S::Error> {
            unreachable!()
        }
    }

    /// A client that takes wei amounts only as strings and gas and block numbers only as
    /// JSON numbers.
    fn numeric_string<'de, D: Deserializer<'de>>(d: D) -> Result<U256, D::Error> {
        let text = String::deserialize(d)?;
        match text.strip_prefix("0x") {
            Some(hex) => U256::from_str_radix(hex, 16).map_err(D::Error::custom),
            None => U256::from_dec_str(&text).map_err(|e| D::Error::custom(format!("{e:?}"))),
        }
    }

    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    #[allow(dead_code)]
    struct StrictResult {
        #[serde(deserialize_with = "numeric_string")]
        coinbase_diff: U256,
        results: Vec<StrictTx>,
        state_block_number: u64,
        total_gas_used: u64,
    }

    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    #[allow(dead_code)]
    struct StrictTx {
        #[serde(deserialize_with = "numeric_string")]
        coinbase_diff: U256,
        #[serde(deserialize_with = "numeric_string")]
        eth_sent_to_coinbase: U256,
        from_address: Address,
        #[serde(deserialize_with = "numeric_string")]
        gas_fees: U256,
        #[serde(deserialize_with = "numeric_string")]
        gas_price: U256,
        gas_used: u64,
        to_address: Option<Address>,
        tx_hash: H256,
        #[serde(default, with = "opt_bytes")]
        revert: Option<Bytes>,
        #[serde(default)]
        error: Option<String>,
    }

    #[tokio::test]
    async fn response_parses_as_alloy_types_and_a_strict_client() {
        let response = mixed_bundle_response().await;

        let alloy: AlloyResponse = serde_json::from_value(response.clone()).unwrap();
        assert_eq!(alloy.results.len(), 3);
        assert_eq!(alloy.state_block_number, 0);
        assert_eq!(alloy.eth_sent_to_coinbase, U256::from(ETHER));
        assert_eq!(alloy.coinbase_diff, alloy.gas_fees + U256::from(ETHER));
        assert_eq!(
            alloy.results[1].revert.as_deref(),
            Some(&[0xde, 0xad, 0xbe, 0xef][..])
        );
        assert!(alloy.results[0].value.is_some() && alloy.results[0].revert.is_none());
        assert!(alloy.results[2].to_address.is_none());
        assert_eq!(
            alloy.total_gas_used,
            alloy
                .results
                .iter()
                .map(|result| result.gas_used)
                .sum::<u64>()
        );

        let strict: StrictResult = serde_json::from_value(response).unwrap();
        assert_eq!(strict.results.len(), 3);
        assert_eq!(strict.coinbase_diff, alloy.coinbase_diff);
        assert!(strict.results[0].revert.is_none());
        assert!(strict.results[1].revert.is_some());
        assert!(strict.results[0].error.is_none());
        assert_eq!(
            strict.results[1].error.as_deref(),
            Some("execution reverted")
        );
        assert_eq!(strict.results[0].eth_sent_to_coinbase, U256::from(ETHER));
    }

    /// Every number a `0x` quantity, `stateBlockNumber` a number, `timeout` set.
    #[tokio::test]
    async fn quantity_request_shape() {
        let store = store().await;
        let genesis = store.get_block_header(0).unwrap().unwrap();
        let tx = Tx::default().signed(&rich());
        let response = call_bundle_on(
            store,
            json!({
                "txs": [raw(&tx)],
                "blockNumber": "0x1",
                "stateBlockNumber": "0x0",
                "timestamp": format!("{:#x}", genesis.timestamp + 12),
                "timeout": "0x3e8",
                "baseFee": format!("{:#x}", NEXT_BASE_FEE),
            }),
        )
        .await
        .unwrap();
        let parsed: StrictResult = serde_json::from_value(response).unwrap();
        assert_eq!(parsed.state_block_number, 0);
        assert_eq!(parsed.total_gas_used, 21_000);
        assert_eq!(parsed.results[0].gas_price, U256::from(GWEI));
    }

    #[tokio::test]
    async fn alloy_request_shape() {
        let tx = Tx::default().signed(&rich());
        let response = call_bundle(json!({
            "txs": [raw(&tx)],
            "blockNumber": "0x1",
            "stateBlockNumber": "latest",
            "transactionIndex": -1,
            "coinbase": format!("{:#x}", Address::repeat_byte(0xcb)),
            "timestamp": 1_718_040_093u64,
            "timeout": 500,
            "gasLimit": 30_000_000,
            "difficulty": "0x0",
            "baseFee": "0x342770c0",
        }))
        .await
        .unwrap();
        assert_eq!(response["results"][0]["gasPrice"], GWEI.to_string());
    }

    async fn call_bundle_with_gas_cap(store: Store, gas_cap: u64, bundle: Value) -> Value {
        let mut context = context_without_p2p(store);
        context.rpc_gas_cap = gas_cap;
        let request: RpcRequest = serde_json::from_value(json!({
            "jsonrpc": "2.0", "id": 1, "method": "eth_callBundle", "params": [bundle],
        }))
        .unwrap();
        map_http_requests(&request, context.clone()).await.unwrap()
    }

    /// A reverted transaction SHALL carry `error: "execution reverted"` beside its revert
    /// data, a halted one the halt's reason beside an empty `revert`, a successful one no
    /// `error`; none of them fails the bundle.
    #[tokio::test]
    async fn failed_transactions_report_why_they_failed() {
        let to = |nonce, to| {
            Tx {
                nonce,
                to: TxKind::Call(to),
                gas: 100_000,
                ..Default::default()
            }
            .signed(&rich())
        };
        let response = call_bundle(json!({
            "txs": [raw(&to(0, REVERTER)), raw(&to(1, INVALID)), raw(&to(2, LOOPER)), raw(&to(3, FRESH))],
            "blockNumber": "0x1", "stateBlockNumber": "latest",
        }))
        .await
        .unwrap();
        let results = response["results"].as_array().unwrap();
        assert_eq!(results.len(), 4);
        assert_eq!(results[0]["error"], "execution reverted");
        assert_eq!(results[0]["revert"], "0xdeadbeef");
        assert_eq!(results[1]["error"], "invalid opcode");
        assert_eq!(results[1]["revert"], "0x");
        assert_eq!(results[2]["error"], "out of gas");
        assert_eq!(results[2]["revert"], "0x");
        assert_eq!(results[1]["gasUsed"], 100_000);
        assert!(results[3].get("error").is_none());
        assert_eq!(results[3]["value"], "0x");
    }

    /// `revertingTxHashes` SHALL be checked to be a list of 32-byte hashes and SHALL NOT
    /// change the response: every transaction runs and is reported, listed or not.
    #[tokio::test]
    async fn reverting_tx_hashes_are_checked_and_change_nothing() {
        let reverting = Tx {
            to: TxKind::Call(REVERTER),
            gas: 100_000,
            ..Default::default()
        }
        .signed(&rich());
        let transfer = Tx {
            nonce: 1,
            ..Default::default()
        }
        .signed(&rich());
        let bundle = |extra: Value| {
            let mut bundle = json!({
                "txs": [raw(&reverting), raw(&transfer)],
                "blockNumber": "0x1", "stateBlockNumber": "latest",
            });
            if !extra.is_null() {
                bundle["revertingTxHashes"] = extra;
            }
            bundle
        };
        let without = call_bundle(bundle(Value::Null)).await.unwrap();
        assert_eq!(without["results"].as_array().unwrap().len(), 2);
        for hashes in [
            json!([hash(&reverting)]),
            json!([hash(&transfer)]),
            json!([]),
        ] {
            assert_eq!(call_bundle(bundle(hashes)).await.unwrap(), without);
        }
        for malformed in [json!(["0x1234"]), json!("0x00"), json!([1])] {
            assert_eq!(call_bundle_err(bundle(malformed)).await.0, -32602);
        }
    }

    /// With no `gasLimit` the bundle block SHALL take the state block's gas limit, capped by
    /// the node's RPC gas cap when it has one.
    #[tokio::test]
    async fn the_default_gas_limit_is_the_state_blocks_under_the_gas_cap() {
        let store = store().await;
        let genesis = store.get_block_header(0).unwrap().unwrap();
        let tx = Tx {
            to: TxKind::Call(ENV),
            gas: 100_000,
            max_fee: 10 * GWEI,
            ..Default::default()
        }
        .signed(&rich());
        let bundle = json!({"txs": [raw(&tx)], "blockNumber": "0x1", "stateBlockNumber": "latest"});
        for (gas_cap, expected) in [
            (0, genesis.gas_limit),
            (genesis.gas_limit + 1, genesis.gas_limit),
            (1_000_000, 1_000_000),
        ] {
            let response = call_bundle_with_gas_cap(store.clone(), gas_cap, bundle.clone()).await;
            let output = response["results"][0]["value"]
                .as_str()
                .unwrap()
                .to_string();
            assert_eq!(word(&output, 4), U256::from(expected), "gas cap {gas_cap}");
        }
        assert_eq!(default_gas_limit(&genesis, 0), genesis.gas_limit);
        assert_eq!(default_gas_limit(&genesis, 7), 7);
    }

    /// The bundle block's pre-execution system calls SHALL run before its first
    /// transaction: the EIP-2935 contract answers the state block's hash, and the EIP-4788
    /// contract the beacon root the block carries, here set through `blockOverrides`.
    #[tokio::test]
    async fn system_calls_run_before_the_bundle() {
        let store = store().await;
        let genesis = store.get_block_header(0).unwrap().unwrap();
        let beacon_root = H256::repeat_byte(0x11);
        let history = Tx {
            to: TxKind::Call(HISTORY),
            gas: 100_000,
            data: Bytes::from(U256::zero().to_big_endian().to_vec()),
            ..Default::default()
        }
        .signed(&rich());
        let beacon = Tx {
            nonce: 1,
            to: TxKind::Call(BEACON_ROOTS),
            gas: 100_000,
            data: Bytes::from(U256::from(genesis.timestamp + 12).to_big_endian().to_vec()),
            ..Default::default()
        }
        .signed(&rich());
        let response = call_bundle_on(
            store,
            json!({
                "txs": [raw(&history), raw(&beacon)],
                "blockNumber": "0x1", "stateBlockNumber": "latest",
                "blockOverrides": {"beaconRoot": format!("{beacon_root:#x}")},
            }),
        )
        .await
        .unwrap();
        let results = &response["results"];
        assert_eq!(results[0]["value"], format!("{:#x}", genesis.hash()));
        assert_eq!(results[1]["value"], format!("{beacon_root:#x}"));
    }

    /// `stateBlockNumber` SHALL take decimal strings and JSON integers as well as tags and
    /// hex strings, and SHALL reject anything else with -32602.
    #[tokio::test]
    async fn state_block_number_takes_decimal_strings_and_integers() {
        let store = store().await;
        add_block_1(&store).await;
        for (state_block, number) in [
            (json!("1"), 1),
            (json!("0"), 0),
            (json!(1), 1),
            (json!(0), 0),
            (json!("0X1"), 1),
            (json!("Earliest"), 0),
        ] {
            let (response, _) =
                env_words(store.clone(), json!({ "stateBlockNumber": state_block })).await;
            assert_eq!(response["stateBlockNumber"], number, "{state_block}");
        }
        let tx = Tx::default().signed(&rich());
        for invalid in [
            json!("0xzz"),
            json!("0x"),
            json!("latestt"),
            json!(""),
            json!(-1),
            json!(1.5),
            json!(true),
            json!(null),
        ] {
            assert_eq!(
                call_bundle_err(json!({
                    "txs": [raw(&tx)], "blockNumber": "0x1", "stateBlockNumber": invalid,
                }))
                .await
                .0,
                -32602,
                "{invalid}"
            );
        }
    }

    /// A State Override Set SHALL apply on top of the state block: a balance override funds
    /// an empty sender, and a code override changes what a call runs.
    #[tokio::test]
    async fn state_overrides_apply_on_top_of_the_state_block() {
        let unfunded = Tx::default().signed(&poor());
        let bundle =
            json!({"txs": [raw(&unfunded)], "blockNumber": "0x1", "stateBlockNumber": "latest"});
        assert_eq!(call_bundle_err(bundle.clone()).await.0, -32003);
        let mut funded = bundle;
        funded["stateOverrides"] = json!({
            format!("{:#x}", address_of(&poor())): {"balance": format!("{:#x}", ETHER)},
        });
        let response = call_bundle(funded).await.unwrap();
        assert!(response["results"][0].get("error").is_none());

        let call = Tx {
            gas: 100_000,
            ..Default::default()
        }
        .signed(&rich());
        let response = call_bundle(json!({
            "txs": [raw(&call)], "blockNumber": "0x1", "stateBlockNumber": "latest",
            "stateOverrides": {format!("{FRESH:#x}"): {"code": format!("0x{REVERTER_CODE}")}},
        }))
        .await
        .unwrap();
        assert_eq!(response["results"][0]["revert"], "0xdeadbeef");
        assert_eq!(
            call_bundle_err(json!({
                "txs": [raw(&call)], "blockNumber": "0x1", "stateBlockNumber": "latest",
                "stateOverrides": {format!("{FRESH:#x}"): {"movePrecompileToAddress": format!("{PAYER:#x}")}},
            }))
            .await
            .0,
            -32000
        );
    }

    /// `blockOverrides` SHALL set the fields the top level leaves unset, SHALL agree with a
    /// field set in both places to the same value, and SHALL be rejected with -32602 when the
    /// two disagree or when they ask for what a bundle cannot honor.
    #[tokio::test]
    async fn block_overrides_merge_with_the_top_level_fields() {
        let coinbase = Address::repeat_byte(0xcd);
        let (_, [number, timestamp, base_fee, coinbase_word, gas_limit]) = env_words(
            store().await,
            json!({
                "blockOverrides": {
                    "number": "0x64",
                    "time": "0x77359400",
                    "baseFeePerGas": "0x7",
                    "feeRecipient": format!("{coinbase:#x}"),
                    "gasLimit": "0x1c9c380",
                },
                "gasLimit": 30_000_000,
            }),
        )
        .await;
        assert_eq!(number, U256::from(100));
        assert_eq!(timestamp, U256::from(2_000_000_000u64));
        assert_eq!(base_fee, U256::from(7));
        assert_eq!(coinbase_word, U256::from_big_endian(coinbase.as_bytes()));
        assert_eq!(gas_limit, U256::from(30_000_000));

        let tx = Tx::default().signed(&rich());
        let bundle = |extra: Value| {
            let mut bundle =
                json!({"txs": [raw(&tx)], "blockNumber": "0x1", "stateBlockNumber": "latest"});
            for (key, value) in extra.as_object().unwrap() {
                bundle[key] = value.clone();
            }
            bundle
        };
        for rejected in [
            json!({"blockOverrides": {"number": "0x2"}}),
            json!({"timestamp": 5, "blockOverrides": {"time": "0x6"}}),
            json!({"baseFee": "0x1", "blockOverrides": {"baseFee": "0x2"}}),
            json!({"coinbase": format!("{coinbase:#x}"), "blockOverrides": {"coinbase": format!("{FRESH:#x}")}}),
            json!({"blockOverrides": {"withdrawals": []}}),
            json!({"blockOverrides": {"blockHash": {}}}),
            json!({"transactionIndex": 0, "blockOverrides": {"beaconRoot": format!("{:#x}", H256::zero())}}),
            json!({"blockOverrides": {"unknown": 1}}),
        ] {
            assert_eq!(
                call_bundle_err(bundle(rejected.clone())).await.0,
                -32602,
                "{rejected}"
            );
        }
        call_bundle(bundle(
            json!({"baseFee": "0x1", "blockOverrides": {"baseFee": "0x1"}}),
        ))
        .await
        .unwrap();
    }

    /// A base fee past 64 bits SHALL be rejected with -32602 rather than cut down.
    #[tokio::test]
    async fn a_base_fee_past_64_bits_is_rejected() {
        let tx = Tx::default().signed(&rich());
        for base_fee in ["0x10000000000000000", "0xffffffffffffffffffffffffffffffff"] {
            assert_eq!(
                call_bundle_err(json!({
                    "txs": [raw(&tx)], "blockNumber": "0x1", "stateBlockNumber": "latest",
                    "baseFee": base_fee,
                }))
                .await
                .0,
                -32602
            );
        }
    }

    /// `transactionIndex` SHALL run that many transactions of the block at `blockNumber`
    /// before the bundle, so the bundle sees the state between them, and SHALL be rejected
    /// with -32602 for a missing block, a block that is not a child of the state block, or
    /// an index past the block's transactions.
    #[tokio::test]
    async fn transaction_index_runs_the_start_of_the_block_first() {
        let store = store().await;
        let block_txs = vec![
            Tx {
                value: ETHER,
                ..Default::default()
            }
            .signed(&rich()),
            Tx {
                nonce: 1,
                ..Default::default()
            }
            .signed(&rich()),
        ];
        add_block_1_with(&store, block_txs).await;
        let at = |index: Value, nonce: u64| {
            let tx = Tx {
                nonce,
                ..Default::default()
            }
            .signed(&rich());
            json!({
                "txs": [raw(&tx)], "blockNumber": "0x1", "stateBlockNumber": "0x0",
                "transactionIndex": index,
            })
        };
        for (index, nonce) in [
            (json!(0), 0),
            (json!(1), 1),
            (json!("0x2"), 2),
            (json!("2"), 2),
            (json!(-1), 0),
        ] {
            let response = call_bundle_on(store.clone(), at(index.clone(), nonce))
                .await
                .unwrap_or_else(|err| panic!("{index}: {err:?}"));
            assert_eq!(response["totalGasUsed"], 21_000, "{index}");
        }
        assert_eq!(
            error(
                call_bundle_on(store.clone(), at(json!(0), 1))
                    .await
                    .unwrap_err()
            ),
            (-32000, "nonce too high".to_string())
        );
        assert_eq!(
            error(
                call_bundle_on(store.clone(), at(json!(2), 1))
                    .await
                    .unwrap_err()
            ),
            (
                -32000,
                "nonce too low: next nonce 2, tx nonce 1".to_string()
            )
        );
        assert_eq!(
            error(
                call_bundle_on(store.clone(), at(json!(3), 2))
                    .await
                    .unwrap_err()
            )
            .0,
            -32602
        );
        let mut missing = at(json!(0), 0);
        missing["blockNumber"] = json!("0x2");
        assert_eq!(
            error(call_bundle_on(store.clone(), missing).await.unwrap_err()).0,
            -32602
        );
        let mut not_a_child = at(json!(0), 2);
        not_a_child["stateBlockNumber"] = json!("0x1");
        assert_eq!(
            error(
                call_bundle_on(store.clone(), not_a_child)
                    .await
                    .unwrap_err()
            )
            .0,
            -32602
        );
        let mut bad = at(json!("x"), 0);
        assert_eq!(
            error(
                call_bundle_on(store.clone(), bad.clone())
                    .await
                    .unwrap_err()
            )
            .0,
            -32602
        );
        bad["transactionIndex"] = json!(1.5);
        assert_eq!(
            error(call_bundle_on(store, bad).await.unwrap_err()).0,
            -32602
        );
    }

    /// Bundles large enough to decode in parallel SHALL keep their transactions in order
    /// and SHALL report the first invalid transaction's error whatever comes after it.
    #[tokio::test]
    async fn parallel_decoding_keeps_order_and_reports_the_first_invalid_transaction() {
        let count = PARALLEL_DECODE_MIN_TXS as u64;
        let txs: Vec<Transaction> = (0..count)
            .map(|nonce| {
                Tx {
                    nonce,
                    ..Default::default()
                }
                .signed(&rich())
            })
            .collect();
        let raws: Vec<String> = txs.iter().map(raw).collect();
        let response = call_bundle(json!({
            "txs": raws, "blockNumber": "0x1", "stateBlockNumber": "latest",
        }))
        .await
        .unwrap();
        let hashes: Vec<String> = response["results"]
            .as_array()
            .unwrap()
            .iter()
            .map(|result| result["txHash"].as_str().unwrap().to_string())
            .collect();
        assert_eq!(hashes, txs.iter().map(hash).collect::<Vec<_>>());

        let unsigned = raw(&Transaction::EIP1559Transaction(EIP1559Transaction {
            chain_id: CHAIN_ID,
            gas_limit: 21_000,
            to: TxKind::Call(FRESH),
            ..Default::default()
        }));
        let undecodable = (-32602, "failed to decode signed transaction".to_string());
        let bad_signature = (-32602, "invalid transaction signature".to_string());
        for (second, fourth, expected) in [
            ("0x1234", unsigned.as_str(), &undecodable),
            (unsigned.as_str(), "0x1234", &bad_signature),
        ] {
            let mut bundle = raws.clone();
            bundle[1] = second.to_string();
            bundle[3] = fourth.to_string();
            assert_eq!(
                &call_bundle_err(json!({
                    "txs": bundle, "blockNumber": "0x1", "stateBlockNumber": "latest",
                }))
                .await,
                expected
            );
        }

        let raw_bytes: Vec<Bytes> = txs
            .iter()
            .map(|tx| tx.encode_canonical_to_vec().into())
            .collect();
        let before = pool_dispatches();
        decode_bundle_txs(&raw_bytes[1..]).unwrap();
        assert_eq!(pool_dispatches(), before, "a smaller bundle stays put");
        let decoded = decode_bundle_txs(&raw_bytes).unwrap();
        assert_eq!(pool_dispatches(), before + 1, "this one is handed over");
        assert_eq!(
            decoded
                .iter()
                .map(|bundle_tx| bundle_tx.tx.nonce())
                .collect::<Vec<_>>(),
            (0..count).collect::<Vec<_>>()
        );
        assert!(
            decoded
                .iter()
                .all(|bundle_tx| bundle_tx.sender == address_of(&rich()))
        );
    }

    /// The sender the node keeps for `tx`, looked up as [`decode_bundle_tx`] does and without
    /// recovering it.
    fn kept_sender(tx: &Transaction) -> Option<Address> {
        let raw = tx.encode_canonical_to_vec();
        match Transaction::decode_canonical_seeded(&raw, &NativeCrypto).unwrap() {
            Transaction::EIP1559Transaction(tx) => tx.sender_cache.get().copied(),
            tx => panic!("{tx:?}"),
        }
    }

    /// Decoding a bundle transaction SHALL keep its recovered sender for the next bundle that
    /// holds it, by the hash of exactly those bytes, and SHALL keep nothing for a transaction
    /// whose signature is invalid, which fails the same way every time.
    #[test]
    fn recovered_senders_are_kept_and_failed_recoveries_are_not() {
        let secret = key(0x33);
        let signed = |nonce| {
            Tx {
                nonce,
                data: Bytes::from_static(b"kept senders"),
                ..Default::default()
            }
            .signed(&secret)
        };
        let decode = |tx: &Transaction| decode_bundle_tx(&tx.encode_canonical_to_vec());
        let tx = signed(1);
        assert_eq!(kept_sender(&tx), None);
        assert_eq!(decode(&tx).unwrap().sender, address_of(&secret));
        assert_eq!(kept_sender(&tx), Some(address_of(&secret)));
        assert_eq!(decode(&tx).unwrap().sender, address_of(&secret));
        assert_eq!(kept_sender(&signed(2)), None);

        // The same signed fields under signatures that recover no one: `s` in the upper half of
        // the curve order, and no signature at all.
        for (r, s) in [(U256::one(), U256::MAX), (U256::zero(), U256::zero())] {
            // Signed anew, as a transaction keeps its encoding once it has one.
            let mut invalid = signed(1);
            let Transaction::EIP1559Transaction(inner) = &mut invalid else {
                unreachable!();
            };
            (inner.signature_r, inner.signature_s) = (r, s);
            for _ in 0..2 {
                assert_eq!(
                    error(decode(&invalid).map(|_| ()).unwrap_err()),
                    (-32602, "invalid transaction signature".to_string())
                );
                assert_eq!(kept_sender(&invalid), None);
            }
        }
    }

    /// Decoding a bundle transaction SHALL accept exactly what `eth_sendRawTransaction` decodes,
    /// privileged transactions aside, with the hash and the sender of the decoded fields: for
    /// every type, and for those bytes truncated, extended, or with any one byte changed.
    #[test]
    fn bundle_transactions_decode_as_raw_ones() {
        use crate::types::transaction::SendRawTransactionRequest;
        use ethrex_common::types::{EIP2930Transaction, EIP7702Transaction};
        let to = Address::repeat_byte(0x0c);
        let access_list = vec![(to, vec![H256::repeat_byte(1)])];
        let data = Bytes::from_static(b"\x01\x80");
        let sign_typed = |mut tx: Transaction| {
            let (payload, _) = tx.signing_payload().unwrap().unwrap();
            let message = secp256k1::Message::from_digest(NativeCrypto.keccak256(&payload));
            let (id, signature) = secp256k1::SECP256K1
                .sign_ecdsa_recoverable(&message, &rich())
                .serialize_compact();
            let r = U256::from_big_endian(&signature[..32]);
            let s = U256::from_big_endian(&signature[32..]);
            let parity = U256::from(i32::from(id) as u8);
            match &mut tx {
                Transaction::EIP2930Transaction(tx) => {
                    (tx.signature_r, tx.signature_s, tx.signature_y_parity) = (r, s, parity)
                }
                Transaction::EIP7702Transaction(tx) => {
                    (tx.signature_r, tx.signature_s, tx.signature_y_parity) = (r, s, parity)
                }
                _ => unreachable!(),
            }
            tx
        };
        let txs = [
            Tx {
                data: data.clone(),
                ..Default::default()
            }
            .signed(&rich()),
            sign(
                Transaction::LegacyTransaction(LegacyTransaction {
                    gas_price: U256::from(GWEI),
                    gas: 21_000,
                    to: TxKind::Create,
                    data,
                    ..Default::default()
                }),
                &rich(),
            ),
            sign_typed(Transaction::EIP2930Transaction(EIP2930Transaction {
                chain_id: CHAIN_ID,
                gas_limit: 30_000,
                to: TxKind::Call(to),
                access_list: access_list.clone(),
                ..Default::default()
            })),
            sign_typed(Transaction::EIP7702Transaction(EIP7702Transaction {
                chain_id: CHAIN_ID,
                gas_limit: 30_000,
                to,
                access_list,
                ..Default::default()
            })),
        ];
        let as_raw = |raw: &[u8]| {
            let tx = SendRawTransactionRequest::decode_canonical(raw)
                .map_err(|_| "failed to decode signed transaction".to_string())?;
            if matches!(tx, SendRawTransactionRequest::PrivilegedL2(_))
                || matches!(&tx, SendRawTransactionRequest::EIP4844(tx) if tx.blobs_bundle.blobs.is_empty())
            {
                return Err("failed to decode signed transaction".to_string());
            }
            let tx = tx.to_transaction();
            let sender = tx.sender(&NativeCrypto);
            let sender = sender.map_err(|_| "invalid transaction signature".to_string())?;
            // Computed from the decoded fields: nothing seeded a hash into this one.
            Ok((tx.hash(&NativeCrypto), sender))
        };
        let in_bundle = |raw: &[u8]| {
            let decoded = decode_bundle_tx(raw).map_err(|err| error(err).1)?;
            Ok((decoded.tx.hash(&NativeCrypto), decoded.sender))
        };
        let mut accepted = 0;
        for tx in &txs {
            let raw = tx.encode_canonical_to_vec();
            assert_eq!(
                in_bundle(&raw),
                Ok((tx.hash(&NativeCrypto), address_of(&rich())))
            );
            let mut variants = vec![raw[..raw.len() - 1].to_vec(), [&raw[..], &[0]].concat()];
            for index in 0..raw.len() {
                for byte in [0x00, 0x01, 0x7e, 0x7f, 0x80, 0x81, 0xb8, 0xc0, 0xf8, 0xff] {
                    let mut variant = raw.clone();
                    variant[index] = byte;
                    variants.push(variant);
                }
            }
            for variant in variants {
                let bundled = in_bundle(&variant);
                assert_eq!(bundled, as_raw(&variant), "{}", hex::encode(&variant));
                accepted += usize::from(bundled.is_ok());
            }
        }
        assert!(accepted > 100, "{accepted} variants decode");
    }

    /// [`write_call_bundle_result_json`] SHALL append the bytes `serde_json` gives for the
    /// [`CallBundleResponse`] of the result: successes, reverts and halts, creations, no
    /// transactions, extreme quantities, and errors that need escaping.
    #[test]
    fn written_results_are_the_ones_serde_serializes() {
        let tx = |amount: U256, success, output: &[u8], error: Option<&str>| CallBundleTxResult {
            tx_hash: H256::repeat_byte(0xab),
            from: Address::from_low_u64_be(0xF0),
            to: Some(FRESH),
            gas_used: amount.low_u64(),
            gas_price: amount,
            gas_fees: amount / 2,
            coinbase_diff: amount / 3,
            eth_sent_to_coinbase: amount / 5,
            success,
            output: Bytes::copy_from_slice(output),
            error: error.map(str::to_owned),
        };
        let every_byte: Vec<u8> = (0..=u8::MAX).collect();
        let created = CallBundleTxResult {
            to: None,
            ..tx(U256::from(7), true, &every_byte, None)
        };
        let results = vec![
            tx(U256::zero(), true, &[], None),
            tx(U256::MAX, false, &[0xde, 0xad], Some("execution reverted")),
            created,
            tx(
                U256::from(10),
                false,
                &[],
                Some("a \"quoted\" \\ error\n\u{1}\u{7f}ñ😀"),
            ),
            tx(U256::one(), false, &[], Some("")),
            // An outcome no execution gives, still written as it is serialized.
            tx(U256::one(), true, &[1], Some("error")),
            tx(U256::one(), false, &[1], None),
        ];
        let bundles = [
            (U256::zero(), 0, vec![]),
            (U256::MAX, u64::MAX, results.clone()),
        ];
        let singles = results
            .into_iter()
            .map(|result| (U256::from(1_000), 1, vec![result]));
        for (amount, number, results) in bundles.into_iter().chain(singles) {
            let result = CallBundleResult {
                bundle_hash: H256::from_low_u64_be(number),
                bundle_gas_price: amount,
                coinbase_diff: amount / 3,
                eth_sent_to_coinbase: amount / 7,
                gas_fees: amount / 9,
                results,
                state_block_number: number,
                total_gas_used: number / 2,
            };
            let mut written = b"before".to_vec();
            write_call_bundle_result_json(&result, &mut written).unwrap();
            assert!(written.len() <= call_bundle_json_capacity(&result));
            let expected = serde_json::to_string(&CallBundleResponse::from(result)).unwrap();
            assert_eq!(
                String::from_utf8(written).unwrap(),
                format!("before{expected}")
            );
        }
    }

    /// The request's time budget SHALL be `timeout` milliseconds, the default when absent or
    /// zero, and never more than the maximum.
    #[test]
    fn the_time_budget_follows_timeout_within_bounds() {
        let budget = |timeout: Value| {
            let mut request =
                json!({"txs": ["0x00"], "blockNumber": "0x1", "stateBlockNumber": "latest"});
            if !timeout.is_null() {
                request["timeout"] = timeout;
            }
            serde_json::from_value::<CallBundleRequest>(request)
                .unwrap()
                .time_budget()
        };
        assert_eq!(budget(Value::Null), DEFAULT_CALL_BUNDLE_TIMEOUT);
        assert_eq!(budget(json!(0)), DEFAULT_CALL_BUNDLE_TIMEOUT);
        assert_eq!(budget(json!(500)), Duration::from_millis(500));
        assert_eq!(budget(json!("0x3e8")), Duration::from_millis(1_000));
        assert_eq!(budget(json!(60_000)), MAX_CALL_BUNDLE_TIMEOUT);
    }

    /// Optional quantities SHALL read JSON integers, hex and decimal strings, `null` and
    /// absence the way they did through a JSON tree, and SHALL reject the rest.
    #[test]
    fn optional_quantities_read_every_accepted_shape() {
        #[derive(Deserialize)]
        struct Quantities {
            #[serde(default, deserialize_with = "deserialize_opt_u256")]
            wide: Option<U256>,
            #[serde(default, deserialize_with = "deserialize_opt_u128")]
            narrow: Option<u128>,
        }
        let read = |value: Value| serde_json::from_value::<Quantities>(value);
        assert!(read(json!({})).unwrap().wide.is_none());
        assert!(read(json!({"wide": null})).unwrap().wide.is_none());
        for (value, expected) in [
            (json!(7), 7u64),
            (json!("0x7"), 7),
            (json!("0X7"), 7),
            (json!("7"), 7),
            (json!(""), 0),
            (json!(u64::MAX), u64::MAX),
        ] {
            assert_eq!(
                read(json!({ "wide": value })).unwrap().wide,
                Some(U256::from(expected))
            );
        }
        assert_eq!(
            read(json!({"wide": format!("0x{}", "f".repeat(64))}))
                .unwrap()
                .wide,
            Some(U256::MAX)
        );
        for invalid in [
            json!("0xzz"),
            json!("0x"),
            json!(-1),
            json!(1.5),
            json!(true),
            json!([1]),
        ] {
            assert!(read(json!({ "wide": invalid })).is_err(), "{invalid}");
        }
        assert_eq!(read(json!({"narrow": "0x10"})).unwrap().narrow, Some(16));
        assert!(read(json!({"narrow": format!("0x1{}", "0".repeat(32))})).is_err());
    }
}
