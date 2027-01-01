use bytes::Bytes;
use ethrex_blockchain::Blockchain;
use ethrex_blockchain::error::ChainError;
use ethrex_blockchain::payload::PayloadBuildResult;
use ethrex_common::constants::AMSTERDAM_MAX_CODE_SIZE;
use ethrex_common::serde_utils::{data, decode_hex_into, encode_hex_prefixed, is_data};
use ethrex_common::types::block_access_list::BlockAccessList;
use ethrex_common::types::block_execution_witness::{
    ExecutionWitness, ExtWitness, RpcExecutionWitness,
};
use ethrex_common::types::payload::PayloadBundle;
use ethrex_common::types::requests::{EncodedRequests, compute_requests_hash};
use ethrex_common::types::{
    Block, BlockBody, BlockHash, BlockHeader, BlockNumber, ChainConfig, Fork,
};
use ethrex_common::validate_bal_code_sizes;
use ethrex_common::{H256, SizedBlock};
use ethrex_crypto::NativeCrypto;
use ethrex_p2p::sync::SyncMode;
use ethrex_p2p::sync_manager::SyncManager;
use ethrex_rlp::{decode::RLPDecode, encode::RLPEncode, error::RLPDecodeError};
use ethrex_storage::{Store, WitnessLookup, error::StoreError};
use ethrex_vm::EvmError;
use rayon::iter::{IndexedParallelIterator, IntoParallelIterator, ParallelIterator};
use serde::Deserialize;
use serde_json::{Value, value::RawValue};
use std::ops::Range;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Weak};
use tokio::sync::oneshot;
use tracing::{debug, error, info, warn};

use crate::engine::in_flight::{self, InFlightPayloads, ReceivingGuard, Role};
use crate::response::RpcOutput;
use crate::rpc::{AuthRpcClassifierGate, RpcApiContext, RpcHandler};
use crate::types::payload::{
    BorrowedExecutionPayload, BorrowedExecutionPayloadV5, ExecutionPayload, ExecutionPayloadBody,
    ExecutionPayloadBodyV2, ExecutionPayloadResponse, ExpectedBlobVersionedHashes,
    MIN_TRANSACTIONS_FOR_PAYLOAD_POOL, ParentBeaconBlockRoot, PayloadStatus,
    PayloadStatusSortedKeys, PayloadValidationStatus, TxDecodeError,
    decode_hex_transactions_and_withdrawals_root,
};
use crate::utils::RpcErr;
use crate::utils::{RpcRequest, RpcRequestId, parse_json_hex};

// The Engine API (Shanghai) only mandates supporting request sizes of at least 32 blocks.
// Cap at MAX_REQUEST_BLOCKS = 1024, the largest request a conforming consensus client makes.
// -> https://github.com/ethereum/consensus-specs/blob/a84880a47a88700d8dfa451c2a7cd4b3f309bd0d/specs/phase0/p2p-interface.md#configuration
const GET_PAYLOAD_BODIES_REQUEST_MAX_SIZE: u64 = 1024;

/// Rejects an `engine_newPayload` payload parameter that is not a JSON object.
///
/// The spec defines the payload as an object (`ExecutionPayloadV1` to `V4`) and requires
/// `-32602: Invalid params` for anything that does not match it (cancun.md,
/// `engine_newPayloadV3` specification 1). Serde would otherwise also read a struct from
/// a positional JSON array, which the zero-copy fast paths and the standard handlers do
/// not read the same way. `text` is the parameter as it came in, already known to be
/// valid JSON, so an object is exactly a text starting with `{`.
fn reject_non_object_payload(text: &str) -> Result<(), RpcErr> {
    if text.trim_start().starts_with('{') {
        Ok(())
    } else {
        Err(RpcErr::WrongParam("payload".to_string()))
    }
}

fn parse_expected_blob_versioned_hashes(text: &str) -> Result<Vec<H256>, RpcErr> {
    serde_json::from_str(text)
        .map(|ExpectedBlobVersionedHashes(hashes)| hashes)
        .map_err(|_| RpcErr::WrongParam("expected_blob_versioned_hashes".to_string()))
}

fn parse_parent_beacon_block_root(text: &str) -> Result<H256, RpcErr> {
    serde_json::from_str(text)
        .map(|ParentBeaconBlockRoot(root)| root)
        .map_err(|_| RpcErr::WrongParam("parent_beacon_block_root".to_string()))
}

// NewPayload V1-V2-V3 implementations
pub struct NewPayloadV1Request {
    pub payload: ExecutionPayload,
}

impl RpcHandler for NewPayloadV1Request {
    fn parse(params: &Option<Vec<Box<RawValue>>>) -> Result<Self, RpcErr> {
        Ok(NewPayloadV1Request {
            payload: parse_execution_payload(params)?,
        })
    }

    async fn handle(&self, context: RpcApiContext) -> Result<Value, RpcErr> {
        self.handle_with_ingress(context, None).await
    }
}

impl NewPayloadV1Request {
    pub(crate) async fn handle_with_ingress(
        &self,
        context: RpcApiContext,
        ingress_at: Option<std::time::Instant>,
    ) -> Result<Value, RpcErr> {
        validate_execution_payload_v1(&self.payload)?;
        // A forkchoice update for this block waits for this request from here on.
        let receiving = context
            .block_worker_channel
            .in_flight()
            .begin_receiving(self.payload.block_hash);
        let (block, claimed_header) = match get_block_and_claimed_header_from_payload(
            &self.payload,
            None,
            None,
            None,
            &context.storage,
        )
        .await
        {
            Ok(block) => block,
            Err(err) => {
                return Ok(serde_json::to_value(PayloadStatus::invalid_with_err(
                    &err.to_string(),
                ))?);
            }
        };
        let payload_status = handle_new_payload_v1_v2(
            self.payload.block_hash,
            PayloadBackup::from_payload(&self.payload),
            block,
            claimed_header,
            Some(receiving),
            context,
            None,
            false,
            ingress_at,
        )
        .await?;
        serde_json::to_value(payload_status).map_err(|error| RpcErr::Internal(error.to_string()))
    }
}

pub struct NewPayloadV2Request {
    pub payload: ExecutionPayload,
}

impl RpcHandler for NewPayloadV2Request {
    fn parse(params: &Option<Vec<Box<RawValue>>>) -> Result<Self, RpcErr> {
        Ok(NewPayloadV2Request {
            payload: parse_execution_payload(params)?,
        })
    }

    async fn handle(&self, context: RpcApiContext) -> Result<Value, RpcErr> {
        self.handle_with_ingress(context, None).await
    }
}

impl NewPayloadV2Request {
    pub(crate) async fn handle_with_ingress(
        &self,
        context: RpcApiContext,
        ingress_at: Option<std::time::Instant>,
    ) -> Result<Value, RpcErr> {
        let chain_config = &context.storage.get_chain_config();
        // execution-apis cancun.md, "Update the methods of previous forks": -38005 for a
        // payload at or after the Cancun timestamp, which engine_newPayloadV3 onwards serve.
        if chain_config.is_cancun_activated(self.payload.timestamp) {
            return Err(RpcErr::UnsupportedFork(format!(
                "{:?}",
                chain_config.get_fork(self.payload.timestamp)
            )));
        }
        if chain_config.is_shanghai_activated(self.payload.timestamp) {
            validate_execution_payload_v2(&self.payload)?;
        } else {
            // Behave as a v1
            validate_execution_payload_v1(&self.payload)?;
        }
        // A forkchoice update for this block waits for this request from here on.
        let receiving = context
            .block_worker_channel
            .in_flight()
            .begin_receiving(self.payload.block_hash);
        let (block, claimed_header) = match get_block_and_claimed_header_from_payload(
            &self.payload,
            None,
            None,
            None,
            &context.storage,
        )
        .await
        {
            Ok(block) => block,
            Err(err) => {
                return Ok(serde_json::to_value(PayloadStatus::invalid_with_err(
                    &err.to_string(),
                ))?);
            }
        };
        let payload_status = handle_new_payload_v1_v2(
            self.payload.block_hash,
            PayloadBackup::from_payload(&self.payload),
            block,
            claimed_header,
            Some(receiving),
            context,
            None,
            false,
            ingress_at,
        )
        .await?;
        serde_json::to_value(payload_status).map_err(|error| RpcErr::Internal(error.to_string()))
    }
}

pub struct NewPayloadV3Request {
    pub payload: ExecutionPayload,
    pub expected_blob_versioned_hashes: Vec<H256>,
    pub parent_beacon_block_root: H256,
}

impl From<NewPayloadV3Request> for RpcRequest {
    fn from(val: NewPayloadV3Request) -> Self {
        RpcRequest::new(
            "engine_newPayloadV3",
            Some(vec![
                serde_json::json!(val.payload),
                serde_json::json!(val.expected_blob_versioned_hashes),
                serde_json::json!(val.parent_beacon_block_root),
            ]),
        )
    }
}

impl RpcHandler for NewPayloadV3Request {
    fn parse(params: &Option<Vec<Box<RawValue>>>) -> Result<Self, RpcErr> {
        let params = params
            .as_ref()
            .ok_or(RpcErr::BadParams("No params provided".to_owned()))?;
        if params.len() != 3 {
            return Err(RpcErr::BadParams("Expected 3 params".to_owned()));
        }
        reject_non_object_payload(params[0].get())?;
        Ok(NewPayloadV3Request {
            payload: serde_json::from_str(params[0].get())
                .map_err(|_| RpcErr::WrongParam("payload".to_string()))?,
            expected_blob_versioned_hashes: parse_expected_blob_versioned_hashes(params[1].get())?,
            parent_beacon_block_root: parse_parent_beacon_block_root(params[2].get())?,
        })
    }

    async fn handle(&self, context: RpcApiContext) -> Result<Value, RpcErr> {
        self.handle_with_ingress(context, None).await
    }
}

impl NewPayloadV3Request {
    pub(crate) async fn handle_with_ingress(
        &self,
        context: RpcApiContext,
        ingress_at: Option<std::time::Instant>,
    ) -> Result<Value, RpcErr> {
        // The payload fields, then the fork, are checked before the transactions are
        // decoded: an INVALID status answers only a payload that passed them (execution-apis
        // cancun.md, engine_newPayloadV3, points 1 and 2, in that order).
        validate_execution_payload_v3(&self.payload)?;
        validate_fork(self.payload.timestamp, Fork::Cancun, &context)?;
        // A forkchoice update for this block waits for this request from here on.
        let receiving = context
            .block_worker_channel
            .in_flight()
            .begin_receiving(self.payload.block_hash);
        let (block, claimed_header) = match get_block_and_claimed_header_from_payload(
            &self.payload,
            Some(self.parent_beacon_block_root),
            None,
            None,
            &context.storage,
        )
        .await
        {
            Ok(block) => block,
            Err(err) => {
                return Ok(serde_json::to_value(PayloadStatus::invalid_with_err(
                    &err.to_string(),
                ))?);
            }
        };
        let payload_status = handle_new_payload_v3(
            self.payload.block_hash,
            PayloadBackup::from_payload(&self.payload),
            context,
            block,
            claimed_header,
            Some(receiving),
            std::borrow::Cow::Borrowed(&self.expected_blob_versioned_hashes),
            None,
            false,
            ingress_at,
        )
        .await?;
        serde_json::to_value(payload_status).map_err(|error| RpcErr::Internal(error.to_string()))
    }
}

pub struct NewPayloadV4Request {
    pub payload: ExecutionPayload,
    pub expected_blob_versioned_hashes: Vec<H256>,
    pub parent_beacon_block_root: H256,
    pub execution_requests: Vec<EncodedRequests>,
}

impl From<NewPayloadV4Request> for RpcRequest {
    fn from(val: NewPayloadV4Request) -> Self {
        RpcRequest::new(
            "engine_newPayloadV4",
            Some(vec![
                serde_json::json!(val.payload),
                serde_json::json!(val.expected_blob_versioned_hashes),
                serde_json::json!(val.parent_beacon_block_root),
                serde_json::json!(val.execution_requests),
            ]),
        )
    }
}

impl RpcHandler for NewPayloadV4Request {
    fn parse(params: &Option<Vec<Box<RawValue>>>) -> Result<Self, RpcErr> {
        let params = params
            .as_ref()
            .ok_or(RpcErr::BadParams("No params provided".to_owned()))?;
        if params.len() != 4 {
            return Err(RpcErr::BadParams("Expected 4 params".to_owned()));
        }
        reject_non_object_payload(params[0].get())?;
        Ok(NewPayloadV4Request {
            payload: serde_json::from_str(params[0].get())
                .map_err(|_| RpcErr::WrongParam("payload".to_string()))?,
            expected_blob_versioned_hashes: parse_expected_blob_versioned_hashes(params[1].get())?,
            parent_beacon_block_root: parse_parent_beacon_block_root(params[2].get())?,
            execution_requests: serde_json::from_str(params[3].get())
                .map_err(|_| RpcErr::WrongParam("execution_requests".to_string()))?,
        })
    }

    async fn handle(&self, context: RpcApiContext) -> Result<Value, RpcErr> {
        self.handle_with_witness(context, false, None).await
    }
}

impl NewPayloadV4Request {
    pub(crate) async fn handle_with_ingress(
        &self,
        context: RpcApiContext,
        ingress_at: Option<std::time::Instant>,
    ) -> Result<Value, RpcErr> {
        self.handle_with_witness(context, false, ingress_at).await
    }

    /// Shared body of `engine_newPayloadV4` and `engine_newPayloadWithWitnessV4`.
    /// The two differ only in whether the execution collects a witness, so every
    /// structural and fork check lives here once; `make_witness` is the only
    /// thing the witness variant changes, exactly as `NewPayloadV5Request` does.
    async fn handle_with_witness(
        &self,
        context: RpcApiContext,
        make_witness: bool,
        ingress_at: Option<std::time::Instant>,
    ) -> Result<Value, RpcErr> {
        // EIP-7928 / Amsterdam: V4 payloads MUST NOT include the BAL field — that
        // field belongs to V5. Per engine-API spec, structurally-invalid payloads
        // return JSON-RPC -32602 (Invalid params), not PayloadStatus.INVALID.
        if self.payload.block_access_list.is_some() {
            return Err(RpcErr::WrongParam(
                "block_access_list not allowed in engine_newPayloadV4".to_string(),
            ));
        }

        // validate the received requests
        validate_execution_requests(&self.execution_requests)?;

        // The payload fields, then the fork, are checked before the transactions are
        // decoded, as in engine_newPayloadV3.
        // We use v3 since the execution payload remains the same.
        validate_execution_payload_v3(&self.payload)?;
        check_new_payload_v4_fork(self.payload.timestamp, &context)?;

        // A pre-Amsterdam header that carries block_access_list_hash produces a
        // block_hash that won't match the one ethrex reconstructs (the field is
        // omitted from the V4 header schema). That mismatch is surfaced as
        // PayloadStatus.INVALID via the normal block-hash check, matching the EELS
        // fixture test_invalid_pre_fork_block_with_bal_hash_field
        // [fork_BPO2ToAmsterdamAtTime15k-blockchain_test_engine] (INVALID_BLOCK_HASH,
        // no engine API error code).

        let requests_hash = compute_requests_hash(&self.execution_requests);
        // A forkchoice update for this block waits for this request from here on.
        let receiving = context
            .block_worker_channel
            .in_flight()
            .begin_receiving(self.payload.block_hash);
        let (block, claimed_header) = match get_block_and_claimed_header_from_payload(
            &self.payload,
            Some(self.parent_beacon_block_root),
            Some(requests_hash),
            None,
            &context.storage,
        )
        .await
        {
            Ok(block) => block,
            Err(err) => {
                return Ok(serde_json::to_value(PayloadStatus::invalid_with_err(
                    &err.to_string(),
                ))?);
            }
        };

        let payload_status = handle_new_payload_v3(
            self.payload.block_hash,
            PayloadBackup::from_payload(&self.payload),
            context,
            block,
            claimed_header,
            Some(receiving),
            std::borrow::Cow::Borrowed(&self.expected_blob_versioned_hashes),
            None,
            make_witness,
            ingress_at,
        )
        .await?;
        serde_json::to_value(payload_status).map_err(|error| RpcErr::Internal(error.to_string()))
    }
}

/// `engine_newPayloadWithWitnessV4`: `engine_newPayloadV4` plus a `witness`
/// field in the response. Same four params, same status semantics, same
/// Prague-through-BPO2 fork window; only `make_witness` differs. Mirrors geth's
/// `NewPayloadWithWitnessV4`, which forwards to its `newPayload` with
/// `witness = true` after the identical V4 checks.
pub struct NewPayloadWithWitnessV4Request(pub NewPayloadV4Request);

impl From<NewPayloadWithWitnessV4Request> for RpcRequest {
    fn from(val: NewPayloadWithWitnessV4Request) -> Self {
        RpcRequest::new(
            "engine_newPayloadWithWitnessV4",
            Some(vec![
                serde_json::json!(val.0.payload),
                serde_json::json!(val.0.expected_blob_versioned_hashes),
                serde_json::json!(val.0.parent_beacon_block_root),
                serde_json::json!(val.0.execution_requests),
            ]),
        )
    }
}

impl RpcHandler for NewPayloadWithWitnessV4Request {
    fn parse(params: &Option<Vec<Box<RawValue>>>) -> Result<Self, RpcErr> {
        NewPayloadV4Request::parse(params).map(Self)
    }

    async fn handle(&self, context: RpcApiContext) -> Result<Value, RpcErr> {
        self.0.handle_with_witness(context, true, None).await
    }
}

impl NewPayloadWithWitnessV4Request {
    pub(crate) async fn handle_with_ingress(
        &self,
        context: RpcApiContext,
        ingress_at: Option<std::time::Instant>,
    ) -> Result<Value, RpcErr> {
        self.0.handle_with_witness(context, true, ingress_at).await
    }
}

/// The `blockAccessList` member of a payload object, borrowed from the raw param text. A
/// member given as `null` reads as absent.
#[derive(Deserialize)]
struct PayloadBlockAccessListField<'a> {
    #[serde(rename = "blockAccessList", borrow, default)]
    block_access_list: Option<&'a RawValue>,
}

/// The payload object `text` with `value`, borrowed from it, replaced by `null` and every
/// other byte kept.
fn payload_text_without(value: &RawValue, text: &str) -> Option<String> {
    let value = value.get();
    // The value is borrowed from `text`, so its address is its place there.
    let start = (value.as_ptr() as usize).checked_sub(text.as_ptr() as usize)?;
    let end = start.checked_add(value.len())?;
    if !std::ptr::eq(text.get(start..end)?, value) {
        return None;
    }
    Some(format!("{}null{}", text.get(..start)?, text.get(end..)?))
}

/// The `blockHash` member of a payload object. Every other member is skipped without
/// being decoded.
#[derive(Deserialize)]
struct PayloadBlockHashField {
    #[serde(rename = "blockHash", deserialize_with = "data::deserialize_fixed")]
    block_hash: H256,
}

/// The block hash the payload in `params` claims, read without decoding its transactions
/// or its block access list. `None` when it can't be read.
fn peek_payload_block_hash(params: &Option<Vec<Box<RawValue>>>) -> Option<H256> {
    let payload = params.as_ref()?.first()?;
    serde_json::from_str::<PayloadBlockHashField>(payload.get())
        .ok()
        .map(|field| field.block_hash)
}

/// Registers a `newPayload` request as receiving the block its payload claims to be,
/// before the request is parsed: parsing an `engine_newPayloadV5` payload decodes the hex of
/// its transactions and its block access list. `None` when the claimed hash can't be read, in
/// which case the parse rejects the request.
pub(crate) fn begin_receiving_claimed_block(
    params: &Option<Vec<Box<RawValue>>>,
    context: &RpcApiContext,
) -> Option<ReceivingGuard> {
    let block_hash = peek_payload_block_hash(params)?;
    Some(
        context
            .block_worker_channel
            .in_flight()
            .begin_receiving(block_hash),
    )
}

pub struct NewPayloadV5Request {
    /// The payload without its block access list, which is `raw_block_access_list`.
    pub payload: ExecutionPayload,
    pub expected_blob_versioned_hashes: Vec<H256>,
    pub parent_beacon_block_root: H256,
    pub execution_requests: Vec<EncodedRequests>,
    /// The bytes of `blockAccessList` as received, `None` when it is missing or `null`. They
    /// are decoded and hashed once the fork is known to be Amsterdam, and the header commits
    /// to exactly these bytes, whatever order they hold the list in.
    pub raw_block_access_list: Option<Bytes>,
}

impl From<NewPayloadV5Request> for RpcRequest {
    fn from(val: NewPayloadV5Request) -> Self {
        let mut payload = serde_json::json!(val.payload);
        if let Some(bytes) = &val.raw_block_access_list {
            payload["blockAccessList"] = encode_hex_prefixed(bytes).into();
        }
        RpcRequest::new(
            "engine_newPayloadV5",
            Some(vec![
                payload,
                serde_json::json!(val.expected_blob_versioned_hashes),
                serde_json::json!(val.parent_beacon_block_root),
                serde_json::json!(val.execution_requests),
            ]),
        )
    }
}

impl RpcHandler for NewPayloadV5Request {
    fn parse(params: &Option<Vec<Box<RawValue>>>) -> Result<Self, RpcErr> {
        let params = params
            .as_ref()
            .ok_or(RpcErr::BadParams("No params provided".to_owned()))?;
        if params.len() != 4 {
            return Err(RpcErr::BadParams("Expected 4 params".to_owned()));
        }

        let payload_text = params[0].get();
        reject_non_object_payload(payload_text)?;
        let malformed_payload = || RpcErr::WrongParam("payload".to_string());

        // The block access list is held to `DATA` here, and taken out of the text the rest of
        // the payload is read from, so that nothing decodes it before the fork is checked.
        let block_access_list = serde_json::from_str::<PayloadBlockAccessListField>(payload_text)
            .map_err(|_| malformed_payload())?
            .block_access_list;
        // The payload is the bulk of the request and this runs for every block, so it is read
        // straight from its text and never built into a `Value`, which would also keep only
        // the last of a member given twice.
        let (payload, raw_block_access_list) = match block_access_list {
            None => (serde_json::from_str(payload_text), None),
            Some(list) => {
                let bytes = data::deserialize(&mut serde_json::Deserializer::from_str(list.get()))
                    .map_err(|_| RpcErr::WrongParam("blockAccessList".to_string()))?;
                let payload_text =
                    payload_text_without(list, payload_text).ok_or_else(malformed_payload)?;
                (serde_json::from_str(&payload_text), Some(bytes))
            }
        };
        Ok(Self {
            payload: payload.map_err(|_| malformed_payload())?,
            expected_blob_versioned_hashes: parse_expected_blob_versioned_hashes(params[1].get())?,
            parent_beacon_block_root: parse_parent_beacon_block_root(params[2].get())?,
            execution_requests: serde_json::from_str(params[3].get())
                .map_err(|_| RpcErr::WrongParam("execution_requests".to_string()))?,
            raw_block_access_list,
        })
    }

    async fn handle(&self, context: RpcApiContext) -> Result<Value, RpcErr> {
        self.handle_with_witness(context, false, None, None).await
    }
}

impl NewPayloadV5Request {
    /// `receiving` is the request's registration as receiving its block when it was made
    /// before the request was parsed (see [`begin_receiving_claimed_block`]); without
    /// one, the request registers itself.
    pub(crate) async fn handle_with_ingress(
        &self,
        context: RpcApiContext,
        ingress_at: Option<std::time::Instant>,
        receiving: Option<ReceivingGuard>,
    ) -> Result<Value, RpcErr> {
        self.handle_with_witness(context, false, ingress_at, receiving)
            .await
    }

    async fn handle_with_witness(
        &self,
        context: RpcApiContext,
        make_witness: bool,
        ingress_at: Option<std::time::Instant>,
        receiving: Option<ReceivingGuard>,
    ) -> Result<Value, RpcErr> {
        // The other payload fields, the requests and the fork are checked before the BAL:
        // a payload for another fork is answered -38005 whether its BAL is missing,
        // undecodable or well-formed (engine spec, amsterdam.md newPayloadV5 spec 1 to 3,
        // in that order).
        validate_execution_payload_v5(&self.payload)?;
        validate_execution_requests(&self.execution_requests)?;
        check_new_payload_v5_fork(self.payload.timestamp, &context.storage.get_chain_config())?;

        let Some(raw_block_access_list) = &self.raw_block_access_list else {
            return Err(RpcErr::WrongParam("block_access_list".to_string()));
        };
        // A list that is `DATA` but not the RLP encoding of a block access list, an empty one
        // included, is an INVALID payload, not a malformed request (execution-apis
        // amsterdam.md, engine_newPayloadV5, point 3).
        let Ok(block_access_list) = BlockAccessList::decode(raw_block_access_list) else {
            // Wording matters: EEST's ethrex exception mapper resolves
            // BlockException.INVALID_BLOCK_ACCESS_LIST by matching the substring
            // "Failed to RLP decode BAL" (the serde-layer message this path
            // predates). Keep it as the prefix so consume-engine attributes the
            // INVALID status to the right exception.
            return Ok(serde_json::to_value(PayloadStatus::invalid_with_err(
                "Failed to RLP decode BAL: blockAccessList is not a valid RLP \
                 encoding of the block access list",
            ))?);
        };
        // Hashed from the bytes as received and not from a re-encoding of the decoded list, so
        // that the block hash check detects a corrupted one.
        let block_access_list_hash = ethrex_common::utils::keccak(raw_block_access_list);

        let requests_hash = compute_requests_hash(&self.execution_requests);

        // A forkchoice update for this block waits for this request from here on, if it
        // did not already from before the request was parsed.
        let receiving = receiving.unwrap_or_else(|| {
            context
                .block_worker_channel
                .in_flight()
                .begin_receiving(self.payload.block_hash)
        });
        let (block, claimed_header) = match get_block_and_claimed_header_from_payload(
            &self.payload,
            Some(self.parent_beacon_block_root),
            Some(requests_hash),
            Some(block_access_list_hash),
            &context.storage,
        )
        .await
        {
            Ok(block) => block,
            Err(err) => {
                return Ok(serde_json::to_value(PayloadStatus::invalid_with_err(
                    &err.to_string(),
                ))?);
            }
        };

        reject_header_without_block_access_list_hash(&block, self.payload.block_hash)?;

        let payload_status = handle_new_payload_v4(
            self.payload.block_hash,
            PayloadBackup::from_payload(&self.payload),
            context,
            block,
            claimed_header,
            Some(receiving),
            std::borrow::Cow::Borrowed(&self.expected_blob_versioned_hashes),
            Some(block_access_list),
            make_witness,
            ingress_at,
        )
        .await?;
        serde_json::to_value(payload_status).map_err(|error| RpcErr::Internal(error.to_string()))
    }
}

/// `engine_newPayloadV5` serves Amsterdam blocks only.
fn check_new_payload_v5_fork(timestamp: u64, chain_config: &ChainConfig) -> Result<(), RpcErr> {
    // Pre-Amsterdam timestamps must use V4, not V5. Per engine-API spec
    // (amsterdam.md): "Client software MUST return -38005: Unsupported fork
    // if the timestamp of the payload does not fall within the time frame of
    // the Amsterdam activation." Symmetric with the V4+Amsterdam case.
    if !chain_config.is_amsterdam_activated(timestamp) {
        return Err(RpcErr::UnsupportedFork(format!(
            "{:?}",
            chain_config.get_fork(timestamp)
        )));
    }
    Ok(())
}

/// `engine_newPayloadV4` serves Prague blocks up to Amsterdam.
fn check_new_payload_v4_fork(timestamp: u64, context: &RpcApiContext) -> Result<(), RpcErr> {
    let chain_config = context.storage.get_chain_config();

    // Amsterdam-active timestamps must use V5, not V4. Per engine-API spec
    // (amsterdam.md): "Client software MUST return -38005: Unsupported fork
    // if the timestamp of payload is greater than or equal to the Amsterdam
    // activation timestamp."
    if chain_config.is_amsterdam_activated(timestamp)
        || !chain_config.is_prague_activated(timestamp)
    {
        return Err(RpcErr::UnsupportedFork(format!(
            "{:?}",
            chain_config.get_fork(timestamp)
        )));
    }
    Ok(())
}

/// EIP-7928 fork-boundary detector: V5 requires block_access_list_hash in
/// the header. If the payload's block_hash matches what a V4-style header
/// (without the field) would produce, the sender used the wrong API
/// version; reject with -32602 (InvalidParams) to match the EELS fixture
/// test_invalid_post_fork_block_without_bal_hash_field
/// [fork_BPO2ToAmsterdamAtTime15k-blockchain_test_engine]. Real
/// value-mismatch tests don't match this alternate and fall through to
/// PayloadStatus.INVALID.
fn reject_header_without_block_access_list_hash(
    block: &Block,
    claimed_block_hash: H256,
) -> Result<(), RpcErr> {
    if block.hash() != claimed_block_hash {
        let mut alt_header = block.header.clone();
        alt_header.block_access_list_hash = None;
        let alt_hash = alt_header.compute_block_hash(&ethrex_crypto::NativeCrypto);
        if alt_hash == claimed_block_hash {
            return Err(RpcErr::WrongParam(
                "engine_newPayloadV5 received header missing block_access_list_hash field"
                    .to_string(),
            ));
        }
    }
    Ok(())
}

/// What [`handle_new_payload_v5_raw_json`] runs on, read from a well-formed request.
struct NewPayloadV5Parts<'a> {
    payload: BorrowedExecutionPayload<'a>,
    block_access_list: BlockAccessList,
    /// Keccak of the block access list bytes exactly as received.
    block_access_list_hash: H256,
    expected_blob_versioned_hashes: Vec<H256>,
    parent_beacon_block_root: H256,
    execution_requests: Vec<EncodedRequests>,
    /// The request's registration as receiving the block, from when its hash was read.
    receiving: ReceivingGuard,
}

/// The parts of the `engine_newPayloadV5` parameters at `ranges` of `body`, when the
/// request is one the fast path answers exactly as [`NewPayloadV5Request`] would: four
/// parameters that all parse, transactions given as `DATA`, a block access list given as
/// non-empty `0x`-prefixed hex text whose bytes decode, the payload fields Amsterdam
/// requires, and well-ordered execution requests. `None` for anything else, all of which
/// the standard handler answers. The block access list text may be written with JSON
/// escapes, which only cost a copy of it.
///
/// `Some(Err(_))` is the [`NewPayloadV5Request`] answer to a payload for a fork V5 does not
/// serve, given before its block access list, which may then be missing, `null` or
/// undecodable, or its transactions are decoded or hashed.
///
/// The request is registered in `in_flight` as receiving the block as soon as its hash is
/// read, before the block access list is decoded and hashed.
fn well_formed_new_payload_v5<'a>(
    body: &'a str,
    ranges: &[Range<usize>],
    in_flight: &Arc<InFlightPayloads>,
    chain_config: &ChainConfig,
) -> Option<Result<NewPayloadV5Parts<'a>, RpcErr>> {
    let [payload, blob_hashes, beacon_root, requests] = ranges else {
        return None;
    };
    let payload_text = body.get(payload.clone())?;
    // A non-object payload is left for the standard handler to reject.
    reject_non_object_payload(payload_text).ok()?;
    let payload: BorrowedExecutionPayloadV5<'a> = serde_json::from_str(payload_text).ok()?;
    // A forkchoice update for this block waits for this request from here on.
    let receiving = in_flight.begin_receiving(payload.block_hash);
    let (payload, block_access_list_text) = payload.split_block_access_list();
    let expected_blob_versioned_hashes =
        parse_expected_blob_versioned_hashes(body.get(blob_hashes.clone())?).ok()?;
    let parent_beacon_block_root =
        parse_parent_beacon_block_root(body.get(beacon_root.clone())?).ok()?;
    let execution_requests: Vec<EncodedRequests> =
        serde_json::from_str(body.get(requests.clone())?).ok()?;
    // What `validate_execution_payload_v5` requires.
    if payload.withdrawals.is_none()
        || payload.blob_gas_used.is_none()
        || payload.excess_blob_gas.is_none()
        || payload.slot_number.is_none()
    {
        return None;
    }
    validate_execution_requests(&execution_requests).ok()?;
    // The standard handler refuses a list that is not `DATA` when it parses the request,
    // before the fork, so such a request is left to it.
    if block_access_list_text
        .as_deref()
        .is_some_and(|text| !is_data(text))
    {
        return None;
    }
    if let Err(unsupported_fork) = check_new_payload_v5_fork(payload.timestamp, chain_config) {
        return Some(Err(unsupported_fork));
    }
    let mut block_access_list_bytes = Vec::new();
    decode_hex_into(&block_access_list_text?, &mut block_access_list_bytes).ok()?;
    let block_access_list = BlockAccessList::decode(&block_access_list_bytes).ok()?;
    let block_access_list_hash = ethrex_common::utils::keccak(&block_access_list_bytes);
    Some(Ok(NewPayloadV5Parts {
        payload,
        block_access_list,
        block_access_list_hash,
        expected_blob_versioned_hashes,
        parent_beacon_block_root,
        execution_requests,
        receiving,
    }))
}

/// Answers an `engine_newPayloadV5` request the fast path leaves alone with
/// [`NewPayloadV5Request`], from the text of the parameters at `ranges` of `body`.
///
/// `receiving` is the fast path's registration of the request, if it made one; otherwise
/// the request is registered here, before it is parsed.
async fn new_payload_v5_from_body(
    body: &str,
    ranges: Option<&[Range<usize>]>,
    context: RpcApiContext,
    ingress_at: Option<std::time::Instant>,
    receiving: Option<ReceivingGuard>,
) -> Result<Value, RpcErr> {
    let params = ranges
        .map(|ranges| {
            ranges
                .iter()
                .map(|range| {
                    let text = body.get(range.clone()).ok_or_else(|| {
                        RpcErr::Internal("parameter slice out of bounds".to_string())
                    })?;
                    RawValue::from_string(text.to_owned())
                        .map_err(|error| RpcErr::Internal(error.to_string()))
                })
                .collect::<Result<Vec<_>, _>>()
        })
        .transpose()?;
    let receiving = receiving.or_else(|| begin_receiving_claimed_block(&params, &context));
    NewPayloadV5Request::parse(&params)?
        .handle_with_ingress(context, ingress_at, receiving)
        .await
}

/// Fast path for single `engine_newPayloadV5` HTTP requests on Auth-RPC.
///
/// Parses the payload once, borrowing transaction strings from the raw HTTP body, and
/// hex-decodes the block access list once: the header's `block_access_list_hash` is the
/// keccak of those exact bytes, and the list decoded from them moves into execution
/// without a copy. Transactions are decoded and their root hashed as in
/// [`handle_new_payload_v3_v4_raw_json`], overlapped with the claimed-header lookup,
/// and `body` stays as the cold-path backup.
///
/// Only well-formed requests take it (see [`well_formed_new_payload_v5`]); any other
/// request, and one whose payload does not make a block, is answered by
/// [`NewPayloadV5Request`] from the same text, so every answer is the standard handler's.
#[cfg(any(test, feature = "test-utils"))]
static V5_RAW_FAST_PATH_HITS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

#[cfg(any(test, feature = "test-utils"))]
pub(crate) fn v5_raw_fast_path_hits() -> u64 {
    V5_RAW_FAST_PATH_HITS.load(std::sync::atomic::Ordering::Relaxed)
}

pub(crate) async fn handle_new_payload_v5_raw_json(
    body: String,
    param_ranges: Option<Vec<Range<usize>>>,
    body_permit: tokio::sync::OwnedSemaphorePermit,
    retained_id_bytes: usize,
    context: RpcApiContext,
    ingress_at: Option<std::time::Instant>,
) -> Result<RpcOutput, RpcErr> {
    let Some(ranges) = param_ranges else {
        return Box::pin(new_payload_v5_from_body(
            &body, None, context, ingress_at, None,
        ))
        .await
        .map(RpcOutput::Value);
    };
    let (block, claimed_header, block_access_list, expected_blob_versioned_hashes, receiving) = {
        let Some(parts) = well_formed_new_payload_v5(
            &body,
            &ranges,
            context.block_worker_channel.in_flight(),
            &context.storage.get_chain_config(),
        ) else {
            return Box::pin(new_payload_v5_from_body(
                &body,
                Some(&ranges),
                context,
                ingress_at,
                None,
            ))
            .await
            .map(RpcOutput::Value);
        };
        let parts = parts?;
        let claimed_hash = parts.payload.block_hash;
        let block_number = parts.payload.block_number;
        let lookup =
            (parts.payload.transactions.len() >= MIN_TRANSACTIONS_FOR_PAYLOAD_POOL).then(|| {
                let storage = context.storage.clone();
                tokio::task::spawn_blocking(move || storage.get_block_header_by_hash(claimed_hash))
            });
        let requests_hash = compute_requests_hash(&parts.execution_requests);
        let decoded = decode_hex_transactions_and_withdrawals_root(
            &parts.payload.transactions,
            parts.payload.withdrawals.as_deref(),
        );
        let block = decoded
            .ok()
            .and_then(|(transactions, transactions_root, withdrawals_root)| {
                parts
                    .payload
                    .into_sized_block_with_transactions(
                        transactions,
                        transactions_root,
                        withdrawals_root,
                        Some(parts.parent_beacon_block_root),
                        Some(requests_hash),
                        Some(parts.block_access_list_hash),
                    )
                    .ok()
            });
        let Some(block) = block else {
            return Box::pin(new_payload_v5_from_body(
                &body,
                Some(&ranges),
                context,
                ingress_at,
                Some(parts.receiving),
            ))
            .await
            .map(RpcOutput::Value);
        };

        debug!(block_hash = %claimed_hash, %block_number, "Received new payload");

        let lookup = match lookup {
            Some(lookup) => Some(lookup.await.unwrap_or_else(|error| {
                Err(StoreError::Custom(format!(
                    "Failed to look up the header of block {claimed_hash:#x}: {error}"
                )))
            })),
            None => None,
        };
        (
            block,
            ClaimedBlockHeader {
                claimed_hash,
                lookup,
            },
            parts.block_access_list,
            parts.expected_blob_versioned_hashes,
            parts.receiving,
        )
    };
    let claimed_hash = claimed_header.claimed_hash;

    reject_header_without_block_access_list_hash(&block, claimed_hash)?;

    #[cfg(any(test, feature = "test-utils"))]
    V5_RAW_FAST_PATH_HITS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);

    let payload_range = ranges[0].clone();
    drop(ranges);

    let payload_status = handle_new_payload_v4(
        claimed_hash,
        PayloadBackup::RawJsonSlice {
            body,
            range: payload_range,
            retained_id_bytes,
            _body_permit: body_permit,
        },
        context,
        block,
        claimed_header,
        Some(receiving),
        std::borrow::Cow::Owned(expected_blob_versioned_hashes),
        Some(block_access_list),
        false,
        ingress_at,
    )
    .await?;
    // Written with the keys in the order a JSON tree writes them, as the standard handler
    // answers, without building the tree.
    RpcOutput::serialize(&PayloadStatusSortedKeys(&payload_status))
}

pub struct NewPayloadWithWitnessV5Request(pub NewPayloadV5Request);

impl From<NewPayloadWithWitnessV5Request> for RpcRequest {
    fn from(val: NewPayloadWithWitnessV5Request) -> Self {
        RpcRequest {
            method: "engine_newPayloadWithWitnessV5".to_string(),
            ..RpcRequest::from(val.0)
        }
    }
}

impl RpcHandler for NewPayloadWithWitnessV5Request {
    fn parse(params: &Option<Vec<Box<RawValue>>>) -> Result<Self, RpcErr> {
        NewPayloadV5Request::parse(params).map(Self)
    }

    async fn handle(&self, context: RpcApiContext) -> Result<Value, RpcErr> {
        self.0.handle_with_witness(context, true, None, None).await
    }
}

impl NewPayloadWithWitnessV5Request {
    /// As [`NewPayloadV5Request::handle_with_ingress`].
    pub(crate) async fn handle_with_ingress(
        &self,
        context: RpcApiContext,
        ingress_at: Option<std::time::Instant>,
        receiving: Option<ReceivingGuard>,
    ) -> Result<Value, RpcErr> {
        self.0
            .handle_with_witness(context, true, ingress_at, receiving)
            .await
    }
}

// GetPayload V1-V2-V3 implementations
pub struct GetPayloadV1Request {
    pub payload_id: u64,
}

impl RpcHandler for GetPayloadV1Request {
    fn parse(params: &Option<Vec<Box<RawValue>>>) -> Result<Self, RpcErr> {
        let payload_id = parse_get_payload_request(params)?;
        Ok(Self { payload_id })
    }

    async fn handle(&self, context: RpcApiContext) -> Result<Value, RpcErr> {
        let payload_bundle = get_payload(self.payload_id, &context).await?;
        // NOTE: This validation is actually not required to run Hive tests. Not sure if it's
        // necessary
        validate_payload_v1_v2(&payload_bundle.block, &context)?;

        // V1 doesn't support BAL (pre-EIP-7928)
        let response = ExecutionPayload::from_block(payload_bundle.block, None);

        serde_json::to_value(response).map_err(|error| RpcErr::Internal(error.to_string()))
    }
}

pub struct GetPayloadV2Request {
    pub payload_id: u64,
}

impl RpcHandler for GetPayloadV2Request {
    fn parse(params: &Option<Vec<Box<RawValue>>>) -> Result<Self, RpcErr> {
        let payload_id = parse_get_payload_request(params)?;
        Ok(Self { payload_id })
    }

    async fn handle(&self, context: RpcApiContext) -> Result<Value, RpcErr> {
        let payload_bundle = get_payload(self.payload_id, &context).await?;
        validate_payload_v1_v2(&payload_bundle.block, &context)?;

        // V2 doesn't support BAL (pre-EIP-7928)
        let response = ExecutionPayloadResponse {
            execution_payload: ExecutionPayload::from_block(payload_bundle.block, None),
            block_value: payload_bundle.block_value,
            blobs_bundle: None,
            should_override_builder: None,
            execution_requests: None,
        };

        serde_json::to_value(response).map_err(|error| RpcErr::Internal(error.to_string()))
    }
}

pub struct GetPayloadV3Request {
    pub payload_id: u64,
}

impl From<GetPayloadV3Request> for RpcRequest {
    fn from(val: GetPayloadV3Request) -> Self {
        RpcRequest::new(
            "engine_getPayloadV3",
            Some(vec![serde_json::json!(payload_id_text(val.payload_id))]),
        )
    }
}

impl RpcHandler for GetPayloadV3Request {
    fn parse(params: &Option<Vec<Box<RawValue>>>) -> Result<Self, RpcErr> {
        let payload_id = parse_get_payload_request(params)?;
        Ok(Self { payload_id })
    }

    async fn handle(&self, context: RpcApiContext) -> Result<Value, RpcErr> {
        let payload_bundle = get_payload(self.payload_id, &context).await?;
        validate_fork(
            payload_bundle.block.header.timestamp,
            Fork::Cancun,
            &context,
        )?;

        // V3 doesn't support BAL (Cancun fork, pre-EIP-7928)
        let response = ExecutionPayloadResponse {
            execution_payload: ExecutionPayload::from_block(payload_bundle.block, None),
            block_value: payload_bundle.block_value,
            blobs_bundle: Some(payload_bundle.blobs_bundle),
            should_override_builder: Some(false),
            execution_requests: None,
        };

        serde_json::to_value(response).map_err(|error| RpcErr::Internal(error.to_string()))
    }
}

pub struct GetPayloadV4Request {
    pub payload_id: u64,
}

impl From<GetPayloadV4Request> for RpcRequest {
    fn from(val: GetPayloadV4Request) -> Self {
        RpcRequest::new(
            "engine_getPayloadV4",
            Some(vec![serde_json::json!(payload_id_text(val.payload_id))]),
        )
    }
}

impl RpcHandler for GetPayloadV4Request {
    fn parse(params: &Option<Vec<Box<RawValue>>>) -> Result<Self, RpcErr> {
        let payload_id = parse_get_payload_request(params)?;
        Ok(Self { payload_id })
    }

    async fn handle(&self, context: RpcApiContext) -> Result<Value, RpcErr> {
        let payload_bundle = get_payload(self.payload_id, &context).await?;
        let chain_config = &context.storage.get_chain_config();

        if !chain_config.is_prague_activated(payload_bundle.block.header.timestamp) {
            return Err(RpcErr::UnsupportedFork(format!(
                "{:?}",
                chain_config.get_fork(payload_bundle.block.header.timestamp)
            )));
        }
        if chain_config.is_osaka_activated(payload_bundle.block.header.timestamp) {
            return Err(RpcErr::UnsupportedFork(format!("{:?}", Fork::Osaka)));
        }

        // V4 doesn't support BAL (Prague fork, pre-EIP-7928)
        let response = ExecutionPayloadResponse {
            execution_payload: ExecutionPayload::from_block(payload_bundle.block, None),
            block_value: payload_bundle.block_value,
            blobs_bundle: Some(payload_bundle.blobs_bundle),
            should_override_builder: Some(false),
            execution_requests: Some(
                payload_bundle
                    .requests
                    .into_iter()
                    .filter(|r| !r.is_empty())
                    .collect(),
            ),
        };

        serde_json::to_value(response).map_err(|error| RpcErr::Internal(error.to_string()))
    }
}

pub struct GetPayloadV5Request {
    pub payload_id: u64,
}

impl From<GetPayloadV5Request> for RpcRequest {
    fn from(val: GetPayloadV5Request) -> Self {
        RpcRequest::new(
            "engine_getPayloadV5",
            Some(vec![serde_json::json!(payload_id_text(val.payload_id))]),
        )
    }
}

impl RpcHandler for GetPayloadV5Request {
    fn parse(params: &Option<Vec<Box<RawValue>>>) -> Result<Self, RpcErr> {
        let payload_id = parse_get_payload_request(params)?;
        Ok(Self { payload_id })
    }

    async fn handle(&self, context: RpcApiContext) -> Result<Value, RpcErr> {
        let payload_bundle = get_payload(self.payload_id, &context).await?;
        let chain_config = &context.storage.get_chain_config();

        if !chain_config.is_osaka_activated(payload_bundle.block.header.timestamp)
            || chain_config.is_amsterdam_activated(payload_bundle.block.header.timestamp)
        {
            return Err(RpcErr::UnsupportedFork(format!(
                "{:?}",
                chain_config.get_fork(payload_bundle.block.header.timestamp)
            )));
        }

        // V5 supports BAL before Amsterdam (EIP-7928)
        let response = ExecutionPayloadResponse {
            execution_payload: ExecutionPayload::from_block(
                payload_bundle.block,
                payload_bundle.block_access_list,
            ),
            block_value: payload_bundle.block_value,
            blobs_bundle: Some(payload_bundle.blobs_bundle),
            should_override_builder: Some(false),
            execution_requests: Some(
                payload_bundle
                    .requests
                    .into_iter()
                    .filter(|r| !r.is_empty())
                    .collect(),
            ),
        };

        serde_json::to_value(response).map_err(|error| RpcErr::Internal(error.to_string()))
    }
}

pub struct GetPayloadV6Request {
    pub payload_id: u64,
}

impl From<GetPayloadV6Request> for RpcRequest {
    fn from(val: GetPayloadV6Request) -> Self {
        RpcRequest::new(
            "engine_getPayloadV6",
            Some(vec![serde_json::json!(payload_id_text(val.payload_id))]),
        )
    }
}

impl RpcHandler for GetPayloadV6Request {
    fn parse(params: &Option<Vec<Box<RawValue>>>) -> Result<Self, RpcErr> {
        let payload_id = parse_get_payload_request(params)?;
        Ok(Self { payload_id })
    }

    async fn handle(&self, context: RpcApiContext) -> Result<Value, RpcErr> {
        let payload_bundle = get_payload(self.payload_id, &context).await?;
        let chain_config = &context.storage.get_chain_config();

        if !chain_config.is_amsterdam_activated(payload_bundle.block.header.timestamp) {
            return Err(RpcErr::UnsupportedFork(format!(
                "{:?}",
                chain_config.get_fork(payload_bundle.block.header.timestamp)
            )));
        }

        // V6 supports BAL (Amsterdam EL fork / Glamsterdam, EIP-7928)
        let response = ExecutionPayloadResponse {
            execution_payload: ExecutionPayload::from_block(
                payload_bundle.block,
                payload_bundle.block_access_list,
            ),
            block_value: payload_bundle.block_value,
            blobs_bundle: Some(payload_bundle.blobs_bundle),
            should_override_builder: Some(false),
            execution_requests: Some(
                payload_bundle
                    .requests
                    .into_iter()
                    .filter(|r| !r.is_empty())
                    .collect(),
            ),
        };

        serde_json::to_value(response).map_err(|error| RpcErr::Internal(error.to_string()))
    }
}

pub struct GetPayloadBodiesByHashV1Request {
    pub hashes: Vec<BlockHash>,
}

impl RpcHandler for GetPayloadBodiesByHashV1Request {
    fn parse(params: &Option<Vec<Box<RawValue>>>) -> Result<Self, RpcErr> {
        let params = params
            .as_ref()
            .ok_or(RpcErr::BadParams("No params provided".to_owned()))?;
        if params.len() != 1 {
            return Err(RpcErr::BadParams("Expected 1 param".to_owned()));
        };

        Ok(GetPayloadBodiesByHashV1Request {
            hashes: serde_json::from_str(params[0].get())?,
        })
    }

    async fn handle(&self, context: RpcApiContext) -> Result<Value, RpcErr> {
        if self.hashes.len() as u64 > GET_PAYLOAD_BODIES_REQUEST_MAX_SIZE {
            return Err(RpcErr::TooLargeRequest);
        }
        let mut bodies = Vec::new();
        for hash in self.hashes.iter() {
            bodies.push(context.storage.get_block_body_by_hash(*hash).await?)
        }
        build_payload_body_response(bodies)
    }
}

pub struct GetPayloadBodiesByRangeV1Request {
    start: BlockNumber,
    count: u64,
}

impl RpcHandler for GetPayloadBodiesByRangeV1Request {
    fn parse(params: &Option<Vec<Box<RawValue>>>) -> Result<Self, RpcErr> {
        let params = params
            .as_ref()
            .ok_or(RpcErr::BadParams("No params provided".to_owned()))?;
        if params.len() != 2 {
            return Err(RpcErr::BadParams("Expected 1 param".to_owned()));
        };
        let start = parse_json_hex(&params[0]).map_err(|_| RpcErr::BadHexFormat(0))?;
        let count = parse_json_hex(&params[1]).map_err(|_| RpcErr::BadHexFormat(1))?;
        if start < 1 {
            return Err(RpcErr::WrongParam("start".to_owned()));
        }
        if count < 1 {
            return Err(RpcErr::WrongParam("count".to_owned()));
        }
        Ok(GetPayloadBodiesByRangeV1Request { start, count })
    }

    async fn handle(&self, context: RpcApiContext) -> Result<Value, RpcErr> {
        if self.count > GET_PAYLOAD_BODIES_REQUEST_MAX_SIZE {
            return Err(RpcErr::TooLargeRequest);
        }
        let latest_block_number = context.storage.get_latest_block_number()?;
        // NOTE: we truncate the range because the spec says we "MUST NOT return trailing
        // null values if the request extends past the current latest known block".
        // `count >= 1` is checked at parse; a range ending past `u64::MAX` saturates, and a
        // `start` above the latest block leaves an empty range.
        let last = latest_block_number.min(self.start.saturating_add(self.count - 1));
        let bodies = context.storage.get_block_bodies(self.start, last).await?;
        build_payload_body_response(bodies)
    }
}

fn build_payload_body_response(bodies: Vec<Option<BlockBody>>) -> Result<Value, RpcErr> {
    let response: Vec<Option<ExecutionPayloadBody>> = bodies
        .into_iter()
        .map(|body| body.map(Into::into))
        .collect();
    serde_json::to_value(response).map_err(|error| RpcErr::Internal(error.to_string()))
}

/// Returns the block's BAL for V2 payload-body responses.
///
/// Reads the persisted BAL first; only when it is absent (pre-Amsterdam blocks,
/// or Amsterdam blocks processed before BAL persistence was added) does it fall
/// back to regenerating via re-execution, which requires the parent state trie
/// and fails on snap-synced nodes that don't hold that historical state.
fn bal_for_block(
    context: &RpcApiContext,
    block: &Block,
) -> Result<Option<BlockAccessList>, RpcErr> {
    let block_hash = block.hash();
    let commitment = block.header.block_access_list_hash;
    if let Some(bal) = context.storage.get_block_access_list(block_hash)? {
        // EIP-8159: never serve a BAL that doesn't match the header commitment.
        // A stale/empty entry (e.g. from a prior regeneration against state that
        // was later pruned) must degrade to "unavailable" rather than a wrong BAL.
        if bal.matches_commitment(commitment, &NativeCrypto) {
            return Ok(Some(bal));
        }
        warn!("Stored BAL for {block_hash} does not match header commitment; ignoring it");
    }
    let generated = context
        .blockchain
        .generate_bal_for_block(block)
        .map_err(|e| RpcErr::Internal(e.to_string()))?;
    // Only persist/serve a regenerated BAL if it matches the header commitment.
    // Regeneration re-executes against the parent state; if that state is gone
    // or stale the result can be empty/wrong, so guard before writing it back.
    let regenerated = generated.is_some();
    let Some(bal) = generated.filter(|bal| bal.matches_commitment(commitment, &NativeCrypto))
    else {
        // A successful regeneration whose hash doesn't match the commitment means
        // the block was re-executed against wrong/incomplete state; don't serve or
        // persist it. (Absent regeneration just means the state is unavailable.)
        if regenerated {
            warn!("Regenerated BAL for {block_hash} does not match header commitment; discarding");
        }
        return Ok(None);
    };
    // Write back so subsequent requests for this block are served from the
    // store instead of re-executing every time.
    if let Err(err) = context.storage.store_block_access_list(block_hash, &bal) {
        warn!("Failed to persist regenerated block access list for {block_hash}: {err}");
    }
    Ok(Some(bal))
}

// ==================== V2 Body Methods (EIP-7928) ====================

pub struct GetPayloadBodiesByHashV2Request {
    pub hashes: Vec<BlockHash>,
}

impl RpcHandler for GetPayloadBodiesByHashV2Request {
    fn parse(params: &Option<Vec<Box<RawValue>>>) -> Result<Self, RpcErr> {
        let params = params
            .as_ref()
            .ok_or(RpcErr::BadParams("No params provided".to_owned()))?;
        if params.len() != 1 {
            return Err(RpcErr::BadParams("Expected 1 param".to_owned()));
        };

        Ok(GetPayloadBodiesByHashV2Request {
            hashes: serde_json::from_str(params[0].get())?,
        })
    }

    async fn handle(&self, context: RpcApiContext) -> Result<Value, RpcErr> {
        if self.hashes.len() as u64 > GET_PAYLOAD_BODIES_REQUEST_MAX_SIZE {
            return Err(RpcErr::TooLargeRequest);
        }

        let mut bodies: Vec<Option<ExecutionPayloadBodyV2>> = Vec::new();
        for hash in &self.hashes {
            let block = context.storage.get_block_by_hash(*hash).await?;
            let result = match block {
                Some(block) => {
                    let bal = bal_for_block(&context, &block)?;
                    Some(ExecutionPayloadBodyV2::from_body_with_bal(block.body, bal))
                }
                None => None,
            };
            bodies.push(result);
        }

        serde_json::to_value(bodies).map_err(|e| RpcErr::Internal(e.to_string()))
    }
}

pub struct GetPayloadBodiesByRangeV2Request {
    start: BlockNumber,
    count: u64,
}

impl RpcHandler for GetPayloadBodiesByRangeV2Request {
    fn parse(params: &Option<Vec<Box<RawValue>>>) -> Result<Self, RpcErr> {
        let params = params
            .as_ref()
            .ok_or(RpcErr::BadParams("No params provided".to_owned()))?;
        if params.len() != 2 {
            return Err(RpcErr::BadParams("Expected 2 params".to_owned()));
        };
        let start = parse_json_hex(&params[0]).map_err(|_| RpcErr::BadHexFormat(0))?;
        let count = parse_json_hex(&params[1]).map_err(|_| RpcErr::BadHexFormat(1))?;
        if start < 1 {
            return Err(RpcErr::WrongParam("start".to_owned()));
        }
        if count < 1 {
            return Err(RpcErr::WrongParam("count".to_owned()));
        }
        Ok(GetPayloadBodiesByRangeV2Request { start, count })
    }

    async fn handle(&self, context: RpcApiContext) -> Result<Value, RpcErr> {
        if self.count > GET_PAYLOAD_BODIES_REQUEST_MAX_SIZE {
            return Err(RpcErr::TooLargeRequest);
        }
        let latest_block_number = context.storage.get_latest_block_number()?;
        // NOTE: we truncate the range because the spec says we "MUST NOT return trailing
        // null values if the request extends past the current latest known block".
        // `count >= 1` is checked at parse; a range ending past `u64::MAX` saturates, and a
        // `start` above the latest block leaves an empty range.
        let last = latest_block_number.min(self.start.saturating_add(self.count - 1));

        // Bulk fetch bodies (like V1)
        let block_bodies = context.storage.get_block_bodies(self.start, last).await?;

        let mut bodies: Vec<Option<ExecutionPayloadBodyV2>> = Vec::new();
        for (i, body_opt) in block_bodies.into_iter().enumerate() {
            let block_number = self.start + i as u64;
            let result = match body_opt {
                Some(body) => {
                    // Get header for this block
                    let header =
                        context
                            .storage
                            .get_block_header(block_number)?
                            .ok_or_else(|| {
                                RpcErr::Internal(format!(
                                    "Header not found for block {block_number}"
                                ))
                            })?;
                    let block = Block { header, body };

                    let bal = bal_for_block(&context, &block)?;
                    Some(ExecutionPayloadBodyV2::from_body_with_bal(block.body, bal))
                }
                None => None,
            };
            bodies.push(result);
        }

        serde_json::to_value(bodies).map_err(|e| RpcErr::Internal(e.to_string()))
    }
}

fn parse_execution_payload(
    params: &Option<Vec<Box<RawValue>>>,
) -> Result<ExecutionPayload, RpcErr> {
    let params = params
        .as_ref()
        .ok_or(RpcErr::BadParams("No params provided".to_owned()))?;
    if params.len() != 1 {
        return Err(RpcErr::BadParams("Expected 1 param".to_owned()));
    }
    reject_non_object_payload(params[0].get())?;
    serde_json::from_str(params[0].get()).map_err(|_| RpcErr::WrongParam("payload".to_string()))
}

/// The Amsterdam payload fields (EIP-7928 block access list, EIP-7843 slot number) must be
/// absent from every pre-Amsterdam payload version.
fn reject_amsterdam_payload_fields(payload: &ExecutionPayload) -> Result<(), RpcErr> {
    if payload.block_access_list.is_some() {
        return Err(RpcErr::WrongParam("block_access_list".to_string()));
    }
    if payload.slot_number.is_some() {
        return Err(RpcErr::WrongParam("slot_number".to_string()));
    }

    Ok(())
}

fn validate_execution_payload_v1(payload: &ExecutionPayload) -> Result<(), RpcErr> {
    // Validate that only the required arguments are present
    if payload.withdrawals.is_some() {
        return Err(RpcErr::WrongParam("withdrawals".to_string()));
    }
    if payload.blob_gas_used.is_some() {
        return Err(RpcErr::WrongParam("blob_gas_used".to_string()));
    }
    if payload.excess_blob_gas.is_some() {
        return Err(RpcErr::WrongParam("excess_blob_gas".to_string()));
    }

    reject_amsterdam_payload_fields(payload)
}

fn validate_execution_payload_v2(payload: &ExecutionPayload) -> Result<(), RpcErr> {
    // Validate that only the required arguments are present
    if payload.withdrawals.is_none() {
        return Err(RpcErr::WrongParam("withdrawals".to_string()));
    }
    if payload.blob_gas_used.is_some() {
        return Err(RpcErr::WrongParam("blob_gas_used".to_string()));
    }
    if payload.excess_blob_gas.is_some() {
        return Err(RpcErr::WrongParam("excess_blob_gas".to_string()));
    }

    reject_amsterdam_payload_fields(payload)
}

/// Fields shared by every payload version from Cancun onwards.
fn validate_execution_payload_cancun_fields(payload: &ExecutionPayload) -> Result<(), RpcErr> {
    if payload.withdrawals.is_none() {
        return Err(RpcErr::WrongParam("withdrawals".to_string()));
    }
    if payload.blob_gas_used.is_none() {
        return Err(RpcErr::WrongParam("blob_gas_used".to_string()));
    }
    if payload.excess_blob_gas.is_none() {
        return Err(RpcErr::WrongParam("excess_blob_gas".to_string()));
    }

    Ok(())
}

/// Shared by `engine_newPayloadV3` and `engine_newPayloadV4`, both of which predate Amsterdam.
fn validate_execution_payload_v3(payload: &ExecutionPayload) -> Result<(), RpcErr> {
    // Validate that only the required arguments are present
    validate_execution_payload_cancun_fields(payload)?;

    reject_amsterdam_payload_fields(payload)
}

/// What `engine_newPayloadV5` requires of the payload besides its block access list, whose
/// presence is checked after the fork (execution-apis amsterdam.md, engine_newPayloadV5,
/// points 1 and 2).
fn validate_execution_payload_v5(payload: &ExecutionPayload) -> Result<(), RpcErr> {
    validate_execution_payload_cancun_fields(payload)?;

    if payload.slot_number.is_none() {
        return Err(RpcErr::WrongParam("slot_number".to_string()));
    }

    Ok(())
}

fn validate_payload_v1_v2(block: &Block, context: &RpcApiContext) -> Result<(), RpcErr> {
    let chain_config = &context.storage.get_chain_config();
    if chain_config.is_cancun_activated(block.header.timestamp) {
        return Err(RpcErr::UnsupportedFork(
            "Cancun payload received".to_string(),
        ));
    }
    Ok(())
}

/// Answers `INVALID` for a block known to be invalid or whose parent is. In the second
/// case it records the block as invalid too.
///
/// That record is written on a task of its own that holds `receiving`, the request's
/// registration as receiving the block, until the write is done, even if the request is
/// cancelled first: a forkchoice update waiting for the request then reads the record.
async fn validate_ancestors(
    block: &Block,
    context: &RpcApiContext,
    receiving: &mut Option<ReceivingGuard>,
) -> Result<Option<PayloadStatus>, RpcErr> {
    let block_hash = block.hash();
    let (child_invalid, parent_invalid) = context
        .storage
        .get_latest_valid_ancestors_pair(block_hash, block.header.parent_hash)
        .await?;

    // Check if the block has already been invalidated
    if let Some(latest_valid_hash) = child_invalid {
        return Ok(Some(
            super::fork_choice::invalid_payload_status_with_normalized_ancestor(
                &context.storage,
                latest_valid_hash,
                "Header has been previously invalidated.".into(),
            )?,
        ));
    }

    // Check if the parent block has already been invalidated
    if let Some(latest_valid_hash) = parent_invalid {
        // Invalidate child too, gated by the Auth-RPC shutdown tracker so a detached invalid
        // ancestor write cannot race `store.shutdown()` during graceful teardown.
        if let Some(write_token) = context.block_worker_channel.try_reserve_executor_job() {
            let receiving = receiving.take();
            let storage = context.storage.clone();
            tokio::spawn(async move {
                let _write_token = write_token;
                let _receiving = receiving;
                storage
                    .set_latest_valid_ancestor(block_hash, latest_valid_hash)
                    .await
            })
            .await
            .map_err(|e| RpcErr::Internal(format!("invalid ancestor record task failed: {e}")))??;
        }
        return Ok(Some(
            super::fork_choice::invalid_payload_status_with_normalized_ancestor(
                &context.storage,
                latest_valid_hash,
                "Parent header has been previously invalidated.".into(),
            )?,
        ));
    }

    Ok(None)
}

/// Heap bytes owned by `id` that stay alive while a plain duplicate follower awaits an
/// in-flight leader's outcome, and therefore must remain charged against
/// `--authrpc.max-inflight-body-size` after the raw HTTP body is dropped.
pub(crate) fn retained_id_bytes(id: &RpcRequestId) -> usize {
    match id {
        RpcRequestId::Number(_) => 0,
        RpcRequestId::String(s) => s.capacity(),
    }
}

/// Raw or pre-decoded copy of an execution payload kept only for rare cold paths
/// (recording an invalid block for `debug_getBadBlocks`, or rebuilding a witness if a
/// follower joined a non-witness execution). On the 99.99% valid path it is simply
/// dropped untouched.
enum PayloadBackup {
    Decoded(Box<ExecutionPayload>),
    RawJsonSlice {
        body: String,
        range: Range<usize>,
        /// Caller-sized request state (e.g. `RpcRequestId::String`) that survives until
        /// the HTTP response is written after a plain duplicate follower drops `body`.
        retained_id_bytes: usize,
        /// Keeps the HTTP body charged against `--authrpc.max-inflight-body-size` while
        /// the detached `PayloadExecution` task holds `body` (even if the client disconnects).
        _body_permit: tokio::sync::OwnedSemaphorePermit,
    },
    /// Full Auth-RPC JSON-RPC request body retained by the single-pass streaming
    /// `engine_newPayloadV3/V4` path. `params[0]` is only re-extracted on the rare
    /// cold path (invalid block recording or witness follower rebuild).
    RawRpcBody {
        body: String,
        /// Caller-sized request state (e.g. `RpcRequestId::String`) that survives until
        /// the HTTP response is written after a plain duplicate follower drops `body`.
        retained_id_bytes: usize,
        /// Keeps the HTTP body charged against `--authrpc.max-inflight-body-size` while
        /// the detached `PayloadExecution` task holds `body` (even if the client disconnects).
        _body_permit: tokio::sync::OwnedSemaphorePermit,
    },
}

impl PayloadBackup {
    fn from_payload(payload: &ExecutionPayload) -> Self {
        Self::Decoded(Box::new(payload.clone_without_block_access_list()))
    }

    /// Drops the raw HTTP body for a plain duplicate follower while keeping a permit
    /// covering any surviving variable-sized request state (`retained_id_bytes`).
    fn release_for_plain_follower(self) -> Option<tokio::sync::OwnedSemaphorePermit> {
        let (retained_id_bytes, mut permit) = match self {
            Self::Decoded(_) => return None,
            Self::RawJsonSlice {
                retained_id_bytes,
                _body_permit,
                ..
            }
            | Self::RawRpcBody {
                retained_id_bytes,
                _body_permit,
                ..
            } => (retained_id_bytes, _body_permit),
        };
        if retained_id_bytes == 0 {
            return None;
        }
        // Split off `retained_id_bytes` to stay charged until the follower finishes its
        // response; drop the remaining body permits immediately. If the held permit is
        // smaller than `retained_id_bytes` (e.g. String capacity slack or a small test
        // semaphore), retain the whole permit rather than undercharging.
        match permit.split(retained_id_bytes) {
            Some(retained) => Some(retained),
            None => Some(permit),
        }
    }

    fn rebuild_block(
        &self,
        parent_beacon_block_root: Option<H256>,
        requests_hash: Option<H256>,
        block_access_list_hash: Option<H256>,
    ) -> Result<Block, RpcErr> {
        match self {
            Self::Decoded(payload) => get_block_from_payload(
                payload,
                parent_beacon_block_root,
                requests_hash,
                block_access_list_hash,
            )
            .map_err(|e| {
                RpcErr::Internal(format!("failed to rebuild the block from its payload: {e}"))
            }),
            Self::RawJsonSlice { body, range, .. } => {
                let raw = body.get(range.clone()).ok_or_else(|| {
                    RpcErr::Internal("raw payload slice out of bounds".to_string())
                })?;
                let payload: ExecutionPayload = serde_json::from_str(raw).map_err(|e| {
                    RpcErr::Internal(format!("failed to reparse payload from raw JSON: {e}"))
                })?;
                payload
                    .into_block(
                        parent_beacon_block_root,
                        requests_hash,
                        block_access_list_hash,
                    )
                    .map_err(|e| {
                        RpcErr::Internal(format!(
                            "failed to rebuild the block from its payload: {e}"
                        ))
                    })
            }
            Self::RawRpcBody { body, .. } => {
                #[derive(Deserialize)]
                struct ParamsOnly<'a> {
                    #[serde(borrow)]
                    params: Option<Vec<&'a RawValue>>,
                }
                let parsed: ParamsOnly<'_> = serde_json::from_str(body).map_err(|e| {
                    RpcErr::Internal(format!("failed to extract payload from raw RPC body: {e}"))
                })?;
                let raw = parsed
                    .params
                    .as_ref()
                    .and_then(|params| params.first())
                    .ok_or_else(|| {
                        RpcErr::Internal("raw RPC body missing payload param".to_string())
                    })?;
                let payload: ExecutionPayload = serde_json::from_str(raw.get()).map_err(|e| {
                    RpcErr::Internal(format!("failed to reparse payload from raw JSON: {e}"))
                })?;
                payload
                    .into_block(
                        parent_beacon_block_root,
                        requests_hash,
                        block_access_list_hash,
                    )
                    .map_err(|e| {
                        RpcErr::Internal(format!(
                            "failed to rebuild the block from its payload: {e}"
                        ))
                    })
            }
        }
    }
}

fn serialize_payload_status_raw_json(
    id: &RpcRequestId,
    status: &PayloadStatus,
) -> Result<Vec<u8>, RpcErr> {
    let mut out = Vec::with_capacity(256);
    out.extend_from_slice(br#"{"id":"#);
    serde_json::to_writer(&mut out, id).map_err(|e| RpcErr::Internal(e.to_string()))?;
    out.extend_from_slice(br#","jsonrpc":"2.0","result":"#);
    serde_json::to_writer(&mut out, status).map_err(|e| RpcErr::Internal(e.to_string()))?;
    out.push(b'}');
    Ok(out)
}

fn validate_borrowed_payload_v3(payload: &BorrowedExecutionPayload<'_>) -> Result<(), RpcErr> {
    if payload.withdrawals.is_none() {
        return Err(RpcErr::WrongParam("withdrawals".to_string()));
    }
    if payload.blob_gas_used.is_none() {
        return Err(RpcErr::WrongParam("blob_gas_used".to_string()));
    }
    if payload.excess_blob_gas.is_none() {
        return Err(RpcErr::WrongParam("excess_blob_gas".to_string()));
    }
    if payload.block_access_list.is_some() {
        return Err(RpcErr::WrongParam("block_access_list".to_string()));
    }
    if payload.slot_number.is_some() {
        return Err(RpcErr::WrongParam("slot_number".to_string()));
    }
    Ok(())
}

/// Single-pass streaming parse output for `engine_newPayloadV3` and
/// `engine_newPayloadV4` parameters, borrowing transaction hex strings directly from the
/// incoming HTTP request body.
#[derive(Debug)]
pub(crate) struct PreparsedNewPayload<'a> {
    pub(crate) is_v4: bool,
    pub(crate) payload: BorrowedExecutionPayload<'a>,
    pub(crate) expected_blob_versioned_hashes: Vec<H256>,
    pub(crate) parent_beacon_block_root: H256,
    pub(crate) execution_requests: Option<Vec<EncodedRequests>>,
}

/// Owned payload state produced by [`decode_preparsed_new_payload_v3_v4`] once the borrow
/// on the raw HTTP request body has ended.
pub(crate) struct DecodedNewPayloadReady {
    block: SizedBlock,
    claimed_hash: H256,
    header_lookup: Option<tokio::task::JoinHandle<Result<Option<BlockHeader>, StoreError>>>,
    expected_blob_versioned_hashes: Vec<H256>,
    receiving: ReceivingGuard,
}

/// Owned output of decoding a [`PreparsedNewPayload`], after the borrow on the raw HTTP
/// request body has ended.
pub(crate) enum DecodedNewPayloadV3V4 {
    Ready(Box<DecodedNewPayloadReady>),
    /// The payload does not make a block: a transaction does not decode as RLP, or the base
    /// fee does not fit a header. Reply with `PayloadStatus::INVALID`.
    Invalid(PayloadStatus),
}

/// Synchronously validates auxiliary V4 parameters, spawns the overlapped claimed-header
/// lookup when decoding on `payload_pool`, decodes transactions + tx-root + overlapped
/// withdrawals-root, and builds the owned [`Block`], ending all borrows into the raw HTTP
/// body.
pub(crate) fn decode_preparsed_new_payload_v3_v4(
    preparsed: PreparsedNewPayload<'_>,
    context: &RpcApiContext,
) -> Result<DecodedNewPayloadV3V4, RpcErr> {
    let PreparsedNewPayload {
        is_v4,
        payload: borrowed,
        expected_blob_versioned_hashes,
        parent_beacon_block_root,
        execution_requests,
    } = preparsed;

    let requests_hash = if let Some(execution_requests) = &execution_requests {
        if borrowed.block_access_list.is_some() {
            return Err(RpcErr::WrongParam(
                "block_access_list not allowed in engine_newPayloadV4".to_string(),
            ));
        }
        validate_execution_requests(execution_requests)?;
        Some(compute_requests_hash(execution_requests))
    } else {
        None
    };

    // The payload fields, then the fork, are checked before the transactions are decoded,
    // as the standard handlers do.
    validate_borrowed_payload_v3(&borrowed)?;
    if is_v4 {
        check_new_payload_v4_fork(borrowed.timestamp, context)?;
    } else {
        validate_fork(borrowed.timestamp, Fork::Cancun, context)?;
    }

    let claimed_hash = borrowed.block_hash;
    // A forkchoice update for this block waits for this request from here on.
    let receiving = context
        .block_worker_channel
        .in_flight()
        .begin_receiving(claimed_hash);
    let block_number = borrowed.block_number;
    let tx_count = borrowed.transactions.len();
    let header_lookup = (tx_count >= MIN_TRANSACTIONS_FOR_PAYLOAD_POOL).then(|| {
        let storage = context.storage.clone();
        tokio::task::spawn_blocking(move || storage.get_block_header_by_hash(claimed_hash))
    });

    let (transactions, transactions_root, withdrawals_root) =
        match decode_hex_transactions_and_withdrawals_root(
            &borrowed.transactions,
            borrowed.withdrawals.as_deref(),
        ) {
            Ok(decoded) => decoded,
            Err(TxDecodeError::BadHex) => {
                return Err(RpcErr::WrongParam("payload".to_string()));
            }
            Err(TxDecodeError::BadRlp(err)) => {
                return Ok(DecodedNewPayloadV3V4::Invalid(
                    PayloadStatus::invalid_with_err(&err.to_string()),
                ));
            }
        };

    debug!(block_hash = %claimed_hash, %block_number, "Received new payload");

    let block = match borrowed.into_sized_block_with_transactions(
        transactions,
        transactions_root,
        withdrawals_root,
        Some(parent_beacon_block_root),
        requests_hash,
        None,
    ) {
        Ok(block) => block,
        Err(err) => {
            return Ok(DecodedNewPayloadV3V4::Invalid(
                PayloadStatus::invalid_with_err(&err.to_string()),
            ));
        }
    };

    Ok(DecodedNewPayloadV3V4::Ready(Box::new(
        DecodedNewPayloadReady {
            block,
            claimed_hash,
            header_lookup,
            expected_blob_versioned_hashes,
            receiving,
        },
    )))
}

async fn finish_decoded_new_payload_v3_v4_raw_json(
    id: &RpcRequestId,
    decoded: Result<DecodedNewPayloadV3V4, RpcErr>,
    backup: PayloadBackup,
    context: RpcApiContext,
    ingress_at: Option<std::time::Instant>,
) -> Result<Vec<u8>, RpcErr> {
    let DecodedNewPayloadReady {
        block,
        claimed_hash,
        header_lookup,
        expected_blob_versioned_hashes,
        receiving,
    } = match decoded? {
        DecodedNewPayloadV3V4::Ready(ready) => *ready,
        DecodedNewPayloadV3V4::Invalid(status) => {
            return serialize_payload_status_raw_json(id, &status);
        }
    };

    let lookup = match header_lookup {
        Some(lookup) => Some(lookup.await.unwrap_or_else(|error| {
            Err(StoreError::Custom(format!(
                "Failed to look up the header of block {claimed_hash:#x}: {error}"
            )))
        })),
        None => None,
    };
    let claimed_header = ClaimedBlockHeader {
        claimed_hash,
        lookup,
    };

    let status = handle_new_payload_v3(
        claimed_hash,
        backup,
        context,
        block,
        claimed_header,
        Some(receiving),
        std::borrow::Cow::Owned(expected_blob_versioned_hashes),
        None,
        false,
        ingress_at,
    )
    .await?;

    serialize_payload_status_raw_json(id, &status)
}

/// Completes a single-pass streamed `engine_newPayloadV3`/`V4` request whose parameters
/// were already decoded by [`decode_preparsed_new_payload_v3_v4`].
pub(crate) async fn handle_preparsed_new_payload_v3_v4_raw_json(
    id: &RpcRequestId,
    body: String,
    body_permit: tokio::sync::OwnedSemaphorePermit,
    decoded: Result<DecodedNewPayloadV3V4, RpcErr>,
    context: RpcApiContext,
    ingress_at: Option<std::time::Instant>,
) -> Result<Vec<u8>, RpcErr> {
    finish_decoded_new_payload_v3_v4_raw_json(
        id,
        decoded,
        PayloadBackup::RawRpcBody {
            body,
            retained_id_bytes: retained_id_bytes(id),
            _body_permit: body_permit,
        },
        context,
        ingress_at,
    )
    .await
}

/// Zero-copy fast path for single `engine_newPayloadV3` and `engine_newPayloadV4` HTTP
/// requests on Auth-RPC when `"params"` arrived before `"method"`, when the body exceeds
/// the streaming size cap, or when called from tests directly with raw parameter ranges.
///
/// Borrows transaction hex strings directly from the raw HTTP body, runs SIMD hex decode,
/// RLP decode, tx-hash seeding, signer-cache probing, transactions-root leaf hashing, and
/// overlapped withdrawals-root hashing in a single parallel pass on `payload_pool`
/// overlapped with the claimed-header lookup, keeps `body` as the cold-path backup
/// without copying or re-allocating 300 `Bytes` transactions, and writes `PayloadStatus`
/// directly into the JSON-RPC response buffer.
pub(crate) async fn handle_new_payload_v3_v4_raw_json(
    id: &RpcRequestId,
    is_v4: bool,
    body: String,
    param_ranges: Option<Vec<Range<usize>>>,
    body_permit: tokio::sync::OwnedSemaphorePermit,
    context: RpcApiContext,
    ingress_at: Option<std::time::Instant>,
) -> Result<Vec<u8>, RpcErr> {
    let ranges = param_ranges.ok_or_else(|| RpcErr::BadParams("No params provided".to_owned()))?;
    let expected_params = if is_v4 { 4 } else { 3 };
    if ranges.len() != expected_params {
        return Err(RpcErr::BadParams(format!(
            "Expected {expected_params} params"
        )));
    }

    let payload_range = ranges[0].clone();
    let decoded = {
        let payload_str = body
            .get(payload_range.clone())
            .ok_or_else(|| RpcErr::WrongParam("payload".to_string()))?;
        let blob_hashes_str = body
            .get(ranges[1].clone())
            .ok_or_else(|| RpcErr::WrongParam("expected_blob_versioned_hashes".to_string()))?;
        let beacon_root_str = body
            .get(ranges[2].clone())
            .ok_or_else(|| RpcErr::WrongParam("parent_beacon_block_root".to_string()))?;

        reject_non_object_payload(payload_str)?;
        let borrowed: BorrowedExecutionPayload<'_> = serde_json::from_str(payload_str)
            .map_err(|_| RpcErr::WrongParam("payload".to_string()))?;

        // Parse and validate cheap auxiliary parameters before spawning the header lookup or
        // running parallel transaction decoding/hashing so malformed requests cannot occupy
        // `payload_pool`.
        let expected_blob_versioned_hashes = parse_expected_blob_versioned_hashes(blob_hashes_str)?;
        let parent_beacon_block_root = parse_parent_beacon_block_root(beacon_root_str)?;
        let execution_requests: Option<Vec<EncodedRequests>> = if is_v4 {
            let execution_requests = body
                .get(ranges[3].clone())
                .and_then(|text| serde_json::from_str(text).ok())
                .ok_or_else(|| RpcErr::WrongParam("execution_requests".to_string()))?;
            Some(execution_requests)
        } else {
            None
        };

        decode_preparsed_new_payload_v3_v4(
            PreparsedNewPayload {
                is_v4,
                payload: borrowed,
                expected_blob_versioned_hashes,
                parent_beacon_block_root,
                execution_requests,
            },
            &context,
        )
    };
    drop(ranges);

    finish_decoded_new_payload_v3_v4_raw_json(
        id,
        decoded,
        PayloadBackup::RawJsonSlice {
            body,
            range: payload_range,
            retained_id_bytes: retained_id_bytes(id),
            _body_permit: body_permit,
        },
        context,
        ingress_at,
    )
    .await
}

/// Number of leading transactions prioritized in batch 1 of early parallel ECDSA sender
/// recovery so TX `0..32` hit `Transaction::sender_cache` immediately when `block_executor`
/// begins sequential execution.
const EARLY_ECDSA_HEAD_WINDOW: usize = 32;

/// Maximum number of speculative early ECDSA recovery jobs admitted to `payload_pool` at once.
/// Bounding admission ensures a burst of requests or duplicate followers can never queue
/// unbounded speculative jobs ahead of payload decoding.
const MAX_EARLY_RECOVERY_IN_FLIGHT: usize = 2;

static EARLY_RECOVERY_IN_FLIGHT: AtomicUsize = AtomicUsize::new(0);

struct EarlyRecoverySlotGuard {
    counter: &'static AtomicUsize,
}

impl EarlyRecoverySlotGuard {
    fn try_acquire(counter: &'static AtomicUsize) -> Option<Self> {
        let mut current = counter.load(Ordering::Acquire);
        while current < MAX_EARLY_RECOVERY_IN_FLIGHT {
            match counter.compare_exchange_weak(
                current,
                current + 1,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return Some(Self { counter }),
                Err(actual) => current = actual,
            }
        }
        None
    }
}

impl Drop for EarlyRecoverySlotGuard {
    fn drop(&mut self) {
        self.counter.fetch_sub(1, Ordering::AcqRel);
    }
}

/// RAII cancellation guard for early non-blocking parallel ECDSA sender recovery on
/// `payload_pool`. Guarantees `cancel.store(true, Ordering::Release)` on EVERY exit path
/// (`SYNCING`, `ACCEPTED`, duplicate follower, validation/enqueue error, shutdown, and block
/// execution completion) without ever blocking on the background pool.
pub(crate) struct EarlySenderRecoveryGuard {
    cancel: Arc<AtomicBool>,
}

impl EarlySenderRecoveryGuard {
    fn new(cancel: Arc<AtomicBool>) -> Self {
        Self { cancel }
    }

    #[cfg(test)]
    pub(crate) fn cancel_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.cancel)
    }
}

impl Drop for EarlySenderRecoveryGuard {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Release);
    }
}

/// Spawns a bounded, non-blocking, cancellable parallel ECDSA sender recovery job on `pool` for
/// transactions in `block` whose `cached_sender()` is `None`, strictly recovering `0..32`
/// first and then `32..N` so `Transaction::sender_cache` and `GLOBAL_SIGNER_CACHE` are warm
/// before `block_executor` reaches those transactions.
///
/// Holds only a [`Weak<Block>`] in the queued Rayon closure so dropping the request's/follower's
/// `Arc<Block>` releases queued block memory immediately before the pool dequeues the job (once
/// upgraded, the active worker checks `cancel` per transaction and drops its strong reference as
/// soon as it exits), bounds concurrent speculative jobs to [`MAX_EARLY_RECOVERY_IN_FLIGHT`], and
/// contains any unwind at the detached job boundary so Rayon never aborts the process.
///
/// Never alters consensus errors: `Transaction::sender` leaves `sender_cache` unpopulated on
/// invalid signatures so canonical execution observes the exact same error.
fn spawn_early_sender_recovery_on_pool(
    pool: &'static rayon::ThreadPool,
    block: &Arc<Block>,
) -> Option<EarlySenderRecoveryGuard> {
    spawn_early_sender_recovery_on_pool_with_counter(pool, block, &EARLY_RECOVERY_IN_FLIGHT)
}

fn spawn_early_sender_recovery_on_pool_with_counter(
    pool: &rayon::ThreadPool,
    block: &Arc<Block>,
    in_flight: &'static AtomicUsize,
) -> Option<EarlySenderRecoveryGuard> {
    let txs = &block.body.transactions;
    if txs.is_empty() || !txs.iter().any(|tx| tx.cached_sender().is_none()) {
        return None;
    }
    let slot = EarlyRecoverySlotGuard::try_acquire(in_flight)?;

    let cancel = Arc::new(AtomicBool::new(false));
    let cancel_worker = Arc::clone(&cancel);
    let weak_block: Weak<Block> = Arc::downgrade(block);
    pool.spawn(move || {
        let _slot = slot;
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            if cancel_worker.load(Ordering::Acquire) {
                return;
            }
            let Some(block) = weak_block.upgrade() else {
                return;
            };
            recover_sender_batches(&block, &cancel_worker);
        }));
    });
    Some(EarlySenderRecoveryGuard::new(cancel))
}

fn recover_sender_slice(txs: &[ethrex_common::types::Transaction], cancel: &AtomicBool) {
    if txs.is_empty() || cancel.load(Ordering::Acquire) {
        return;
    }
    // Pull indices via an ascending `AtomicUsize` cursor so workers always prioritize the
    // canonical prefix (`32, 33, ...`) ahead of Core 0 rather than bisecting toward the tail.
    let cursor = AtomicUsize::new(0);
    let n_workers = rayon::current_num_threads().min(txs.len()).max(1);
    (0..n_workers)
        .into_par_iter()
        .with_min_len(1)
        .for_each(|_| {
            let mut yield_guard = ethrex_common::utils::WorkerCore0YieldGuard::enter_warmer();
            loop {
                if cancel.load(Ordering::Acquire) {
                    break;
                }
                let idx = cursor.fetch_add(1, Ordering::Relaxed);
                let Some(tx) = txs.get(idx) else {
                    break;
                };
                yield_guard.sync(true);
                if tx.cached_sender().is_none() {
                    let _ = tx.sender(&NativeCrypto);
                }
            }
        });
}

fn recover_sender_batches(block: &Block, cancel: &AtomicBool) {
    let txs = &block.body.transactions;
    let split = txs.len().min(EARLY_ECDSA_HEAD_WINDOW);
    // Priority batch 1: `0..32` first so head transactions hit `sender_cache` immediately.
    recover_sender_slice(&txs[..split], cancel);
    // Priority batch 2: `32..N` afterwards if not cancelled.
    recover_sender_slice(&txs[split..], cancel);
}

fn spawn_early_sender_recovery(block: &Arc<Block>) -> Option<EarlySenderRecoveryGuard> {
    let pool = crate::types::payload::payload_pool()?;
    spawn_early_sender_recovery_on_pool(pool, block)
}

#[allow(clippy::too_many_arguments)]
async fn handle_new_payload_v1_v2(
    claimed_block_hash: H256,
    payload_backup: PayloadBackup,
    block: SizedBlock,
    claimed_header: ClaimedBlockHeader,
    mut receiving: Option<ReceivingGuard>,
    context: RpcApiContext,
    bal: Option<BlockAccessList>,
    make_witness: bool,
    ingress_at: Option<std::time::Instant>,
) -> Result<PayloadStatus, RpcErr> {
    let Some(syncer) = &context.syncer else {
        return Err(RpcErr::Internal(
            "New payload requested but syncer is not initialized".to_string(),
        ));
    };
    // Validate block hash
    if let Err(RpcErr::Internal(error_msg)) = validate_block_hash(claimed_block_hash, &block) {
        return Ok(PayloadStatus::invalid_with_err(&error_msg));
    }

    // Yield background P2P C-KZG verification while an active `engine_newPayload` runs so
    // blob bursts cannot contend with early sender recovery, execution, or merkleization.
    let is_snap_initial = matches!(syncer.sync_mode(), SyncMode::Snap | SyncMode::Witness);
    let _kzg_fence = (!is_snap_initial).then(ethrex_blockchain::enter_new_payload_kzg_fence);

    // JWT-authenticated and block-hash verified: kick off bounded, non-blocking, cancellable
    // parallel ECDSA sender recovery (`0..32` then `32..N`) on `payload_pool` to overlap
    // ancestor checks, state checks, and executor handoff.
    let cancel_recovery = (!is_snap_initial)
        .then(|| spawn_early_sender_recovery(block.block()))
        .flatten();

    // Check for invalid ancestors
    if let Some(status) = validate_ancestors(&block, &context, &mut receiving).await? {
        return Ok(status);
    }

    // We have validated ancestors, the parent is correct
    let latest_valid_hash = block.header.parent_hash;

    if matches!(syncer.sync_mode(), SyncMode::Snap | SyncMode::Witness) {
        debug!("Snap/witness background sync in progress, skipping local DB newPayload validation");
        return Ok(PayloadStatus::syncing());
    }

    // All checks passed, execute payload
    let payload_status = try_execute_payload(
        payload_backup,
        block,
        claimed_header,
        receiving,
        cancel_recovery,
        &context,
        latest_valid_hash,
        bal,
        make_witness,
        ingress_at,
    )
    .await?;
    Ok(payload_status)
}

#[allow(clippy::too_many_arguments)]
async fn handle_new_payload_v3(
    claimed_block_hash: H256,
    payload_backup: PayloadBackup,
    context: RpcApiContext,
    block: SizedBlock,
    claimed_header: ClaimedBlockHeader,
    receiving: Option<ReceivingGuard>,
    expected_blob_versioned_hashes: std::borrow::Cow<'_, [H256]>,
    bal: Option<BlockAccessList>,
    make_witness: bool,
    ingress_at: Option<std::time::Instant>,
) -> Result<PayloadStatus, RpcErr> {
    // V3 specific: validate blob hashes without allocating a temporary `Vec<H256>`.
    let actual_hashes = block
        .body
        .transactions
        .iter()
        .flat_map(|tx| tx.blob_versioned_hashes());
    if !expected_blob_versioned_hashes
        .iter()
        .copied()
        .eq(actual_hashes)
    {
        return Ok(PayloadStatus::invalid_with_err(
            "Invalid blob_versioned_hashes",
        ));
    }
    // Release any caller-owned `Vec<H256>` immediately after validation so a plain
    // duplicate follower cannot retain uncharged blob-hash memory across `in_flight::wait`.
    drop(expected_blob_versioned_hashes);

    handle_new_payload_v1_v2(
        claimed_block_hash,
        payload_backup,
        block,
        claimed_header,
        receiving,
        context,
        bal,
        make_witness,
        ingress_at,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn handle_new_payload_v4(
    claimed_block_hash: H256,
    payload_backup: PayloadBackup,
    context: RpcApiContext,
    block: SizedBlock,
    claimed_header: ClaimedBlockHeader,
    receiving: Option<ReceivingGuard>,
    expected_blob_versioned_hashes: std::borrow::Cow<'_, [H256]>,
    bal: Option<BlockAccessList>,
    make_witness: bool,
    ingress_at: Option<std::time::Instant>,
) -> Result<PayloadStatus, RpcErr> {
    if let Some(bal) = &bal {
        if let Err(err) = bal.validate_ordering() {
            return Ok(PayloadStatus::invalid_with_err(&err));
        }
        if let Err(err) = validate_bal_code_sizes(bal, AMSTERDAM_MAX_CODE_SIZE) {
            return Ok(PayloadStatus::invalid_with_err(&err.to_string()));
        }
    }
    handle_new_payload_v3(
        claimed_block_hash,
        payload_backup,
        context,
        block,
        claimed_header,
        receiving,
        expected_blob_versioned_hashes,
        bal,
        make_witness,
        ingress_at,
    )
    .await
}

// Elements of the list MUST be ordered by request_type in ascending order.
// Elements with empty request_data MUST be excluded from the list.
fn validate_execution_requests(execution_requests: &[EncodedRequests]) -> Result<(), RpcErr> {
    let mut last_type: i32 = -1;
    for requests in execution_requests {
        if requests.0.len() < 2 {
            return Err(RpcErr::WrongParam("Empty requests data.".to_string()));
        }
        let request_type = requests.0[0] as i32;
        if last_type >= request_type {
            return Err(RpcErr::WrongParam("Invalid requests order.".to_string()));
        }
        last_type = request_type;
    }
    Ok(())
}

fn get_sized_block_from_payload(
    payload: &ExecutionPayload,
    parent_beacon_block_root: Option<H256>,
    requests_hash: Option<H256>,
    block_access_list_hash: Option<H256>,
) -> Result<SizedBlock, RLPDecodeError> {
    let block_hash = payload.block_hash;
    let block_number = payload.block_number;
    debug!(%block_hash, %block_number, "Received new payload");

    payload.to_sized_block(
        parent_beacon_block_root,
        requests_hash,
        block_access_list_hash,
    )
}

fn get_block_from_payload(
    payload: &ExecutionPayload,
    parent_beacon_block_root: Option<H256>,
    requests_hash: Option<H256>,
    block_access_list_hash: Option<H256>,
) -> Result<Block, RLPDecodeError> {
    get_sized_block_from_payload(
        payload,
        parent_beacon_block_root,
        requests_hash,
        block_access_list_hash,
    )
    .map(|sized| Arc::try_unwrap(sized.into_block()).unwrap_or_else(|arc| (*arc).clone()))
}

/// The stored header of the block a payload claims to be, looked up by the payload's
/// claimed hash before that hash has been checked.
struct ClaimedBlockHeader {
    claimed_hash: H256,
    /// `None` when the lookup was left for when the header is needed.
    lookup: Option<Result<Option<BlockHeader>, StoreError>>,
}

impl ClaimedBlockHeader {
    /// The stored header of the block with hash `block_hash`: the earlier lookup when it
    /// was made with that hash, a new one otherwise.
    fn into_header(
        self,
        block_hash: H256,
        storage: &Store,
    ) -> Result<Option<BlockHeader>, StoreError> {
        match self.lookup {
            Some(lookup) if self.claimed_hash == block_hash => lookup,
            _ => storage.get_block_header_by_hash(block_hash),
        }
    }
}

/// [`get_sized_block_from_payload`], looking up meanwhile the stored header of the block the
/// payload claims to be.
///
/// Whether the block is already stored is only asked once its hash has been checked,
/// but the lookup is keyed by the claimed hash, so it can run on a blocking thread
/// while the block is decoded and its transactions root hashed, and a lookup that
/// misses can take as long as both. Nothing reads its result before the block's hash
/// has been checked against the claimed one, so a payload claiming another block's
/// hash is answered exactly as without the lookup.
///
/// Handing the lookup to another thread costs a wake-up, which only a payload large
/// enough to be decoded on the payload pool takes long enough to build to hide. A
/// smaller one leaves the lookup for when the header is needed.
async fn get_block_and_claimed_header_from_payload(
    payload: &ExecutionPayload,
    parent_beacon_block_root: Option<H256>,
    requests_hash: Option<H256>,
    block_access_list_hash: Option<H256>,
    storage: &Store,
) -> Result<(SizedBlock, ClaimedBlockHeader), RLPDecodeError> {
    let claimed_hash = payload.block_hash;
    let lookup = (payload.transactions.len() >= MIN_TRANSACTIONS_FOR_PAYLOAD_POOL).then(|| {
        let storage = storage.clone();
        tokio::task::spawn_blocking(move || storage.get_block_header_by_hash(claimed_hash))
    });
    let block = get_sized_block_from_payload(
        payload,
        parent_beacon_block_root,
        requests_hash,
        block_access_list_hash,
    )?;
    let lookup = match lookup {
        Some(lookup) => Some(lookup.await.unwrap_or_else(|error| {
            Err(StoreError::Custom(format!(
                "Failed to look up the header of block {claimed_hash:#x}: {error}"
            )))
        })),
        None => None,
    };
    Ok((
        block,
        ClaimedBlockHeader {
            claimed_hash,
            lookup,
        },
    ))
}

fn validate_block_hash(block_hash: H256, block: &Block) -> Result<(), RpcErr> {
    let actual_block_hash = block.hash();
    if block_hash != actual_block_hash {
        return Err(RpcErr::Internal(format!(
            "Invalid block hash. Expected {actual_block_hash:#x}, got {block_hash:#x}"
        )));
    }
    Ok(())
}

type ExecutionResultReceiver = oneshot::Receiver<Result<Option<ExecutionWitness>, ChainError>>;

/// Queues `block` for the block executor thread, returning the result channel and the
/// exact enqueue timestamp captured immediately before the channel send (when telemetry
/// is active).
#[allow(clippy::too_many_arguments)]
fn enqueue_block(
    ctx: &RpcApiContext,
    block: SizedBlock,
    bal: Option<BlockAccessList>,
    make_witness: bool,
    parent_header: Option<BlockHeader>,
    cancel_recovery: Option<EarlySenderRecoveryGuard>,
    ingress_at: Option<std::time::Instant>,
    pre_enqueue_trie_wait: std::time::Duration,
) -> Result<(ExecutionResultReceiver, Option<std::time::Instant>), ChainError> {
    let (notify_send, notify_recv) = oneshot::channel();
    let enqueued_at = ctx
        .blockchain
        .telemetry_active()
        .then(std::time::Instant::now);
    ctx.block_worker_channel
        .send((
            notify_send,
            block,
            bal,
            make_witness,
            parent_header,
            cancel_recovery,
            enqueued_at,
            ingress_at,
            pre_enqueue_trie_wait,
        ))
        .map_err(|e| {
            ChainError::Custom(format!(
                "failed to send block execution request to worker: {e}"
            ))
        })?;
    Ok((notify_recv, enqueued_at))
}

struct LeaderClassifierState {
    classifier_token: tokio_util::task::task_tracker::TaskTrackerToken,
    force_cancel: tokio_util::sync::CancellationToken,
    execution_result: ExecutionResultReceiver,
    completion: in_flight::Completion,
    execution: PayloadExecution,
}

/// Ensures that if a Leader HTTP `engine_newPayload` request is dropped/cancelled before
/// `block_executor` finishes — even if the future is later dropped outside the Tokio runtime
/// thread — a detached tracked classifier task seamlessly takes over `classifier_token`,
/// `completion`, and `execution` on the captured owning `runtime` handle so followers,
/// bad-block/sync side effects, and Auth-RPC shutdown drain complete identically.
struct LeaderClassifierGuard {
    runtime: tokio::runtime::Handle,
    state: Option<LeaderClassifierState>,
}

impl Drop for LeaderClassifierGuard {
    fn drop(&mut self) {
        if let Some(state) = self.state.take() {
            self.runtime.spawn(run_detached_classifier(state));
        }
    }
}

async fn run_detached_classifier(state: LeaderClassifierState) {
    let LeaderClassifierState {
        classifier_token,
        force_cancel,
        execution_result,
        completion,
        execution,
    } = state;
    let _classifier_token = classifier_token;
    let result = tokio::select! {
        biased;
        () = force_cancel.cancelled() => return,
        res = execution_result => match res {
            Ok(result) => result,
            Err(e) => Err(ChainError::Custom(format!(
                "failed to receive block execution result: {e}"
            ))),
        },
    };
    if force_cancel.is_cancelled() {
        return;
    }
    completion.publish(classify_execution(execution, result).await);
}

#[allow(clippy::too_many_arguments)]
async fn try_execute_payload(
    payload_backup: PayloadBackup,
    block: SizedBlock,
    claimed_header: ClaimedBlockHeader,
    receiving: Option<ReceivingGuard>,
    cancel_recovery: Option<EarlySenderRecoveryGuard>,
    context: &RpcApiContext,
    latest_valid_hash: H256,
    bal: Option<BlockAccessList>,
    make_witness: bool,
    ingress_at: Option<std::time::Instant>,
) -> Result<PayloadStatus, RpcErr> {
    let Some(syncer) = &context.syncer else {
        return Err(RpcErr::Internal(
            "New payload requested but syncer is not initialized".to_string(),
        ));
    };
    let block_hash = block.hash();
    let block_number = block.header.number;
    let storage = &context.storage;
    // A deep-reorg apply pass swaps the layer cache and replays the side chain
    // through `add_block` directly. Executing a payload concurrently can enqueue
    // a `PersistMessage::Block` whose phase1 RCU-reads the pre-swap cache and
    // writes back after the swap, clobbering the freshly installed overlay —
    // replay reads would then fall through to old-chain disk state. Defer to
    // SYNCING (the CL retries) for the duration of the pass.
    if context.blockchain.is_reorg_in_progress() {
        return Ok(PayloadStatus::syncing());
    }
    // Set when the block is re-executed only to rebuild evicted state for a block we had
    // already accepted: one on our canonical chain, at or below our head.
    let mut reexecuting_canonical_block = false;
    // Accumulate thread-local `PendingTrieRoots` wait strictly across each synchronous
    // state-reachability check (never across `.await` points where the task could migrate
    // threads or share a worker with unrelated tasks). Only read when perf logs are enabled.
    let perf_logs_enabled = context.blockchain.options.perf_logs_enabled;
    let mut pre_enqueue_trie_wait_us: u64 = 0;
    let mut measure_trie_wait =
        |f: &mut dyn FnMut() -> Result<bool, RpcErr>| -> Result<bool, RpcErr> {
            let before = perf_logs_enabled.then(ethrex_storage::thread_trie_root_wait_us);
            let res = f();
            if let Some(before) = before {
                pre_enqueue_trie_wait_us = pre_enqueue_trie_wait_us.saturating_add(
                    ethrex_storage::thread_trie_root_wait_us().saturating_sub(before),
                );
            }
            res
        };
    // Fast path: if we already have this block's header AND its state is reachable,
    // we know it has been fully validated previously and can reply VALID (with a
    // witness if requested) without re-execution.
    //
    // The historical version of this check only inspected the header (issue
    // https://github.com/lambdaclass/ethrex/issues/1766) so that snap-sync
    // pre-pivot blocks ; whose bodies aren't downloaded locally ; could still be
    // marked VALID without trying to execute them. That fast path is preserved
    // below: when the state isn't materialized AND the parent state isn't
    // reachable either (the snap-sync condition), we still return VALID. The
    // only behavior change is that we fall through to re-execution when the
    // header is known but our local state was evicted (e.g. a deep-reorg
    // overlay install wiped the layer cache), as long as the parent state IS
    // reachable so the re-execution can succeed. This rebuilds the layer and
    // prevents subsequent FCUs from looping back into `reorg_apply_deep`.
    if let Some(known_header) = claimed_header.into_header(block_hash, storage)? {
        let is_canonical = storage.get_canonical_block_hash_sync(block_number)? == Some(block_hash);
        let state_materialized = measure_trie_wait(&mut || {
            storage
                .has_state_root(known_header.state_root)
                .map_err(Into::into)
        })?;
        // State availability alone does not prove *this* block hash was executed and validated:
        // a stashed ACCEPTED payload can declare `EMPTY_TRIE_HASH` or a state root already
        // materialized by another block. Require `is_block_validated` (not stashed-only, and
        // either canonical or recorded in `TrieLayerCache::validated_blocks` for `block_hash`)
        // before taking the VALID fast path.
        let block_validated = storage
            .is_block_validated_async(block_number, block_hash, known_header.state_root)
            .await?;
        if state_materialized && block_validated {
            // The block is stored: a waiting forkchoice update need not wait for a witness.
            drop(receiving);
            return payload_status_for_existing_block(
                &block,
                &context.storage,
                &context.blockchain,
                make_witness,
            )
            .await;
        }
        // On EthrexDB inline-Merkle v2, a previously validated non-canonical side-branch block
        // can be re-materialized on demand by `reconcile_v2_state_to_block` during FCU even while
        // the live v2 head sits on a sibling branch; never re-stash it as unexecuted ACCEPTED.
        if block_validated && storage.is_inline_merkle_v2() {
            drop(receiving);
            return payload_status_for_existing_block(
                &block,
                &context.storage,
                &context.blockchain,
                make_witness,
            )
            .await;
        }
        // Header known but this block's state was evicted or never validated. Only
        // re-execute when we can: the parent must itself be validated AND extendable
        // (reaching the current disk root or active deep-reorg overlay) for execution
        // to produce a valid, extendable child layer. Otherwise preserve the legacy
        // snap-sync fast-path ONLY for canonical blocks (reply VALID without re-execution);
        // for a non-canonical block whose parent state is still unavailable, ensure its
        // body is stashed (e.g. a resumed snap-sync header that lacked a body) and return
        // ACCEPTED rather than claiming VALID without ever executing.
        let parent_reachable = match storage.get_block_header_by_hash(block.header.parent_hash)? {
            Some(parent) => {
                measure_trie_wait(&mut || {
                    storage
                        .can_extend_state_root(parent.state_root)
                        .map_err(Into::into)
                })? && storage
                    .is_block_validated_async(
                        parent.number,
                        block.header.parent_hash,
                        parent.state_root,
                    )
                    .await?
            }
            None => false,
        };
        if !parent_reachable {
            if is_canonical {
                drop(receiving);
                return payload_status_for_existing_block(
                    &block,
                    &context.storage,
                    &context.blockchain,
                    make_witness,
                )
                .await;
            }
            let parent_hash = block.header.parent_hash;
            if storage.get_block_body_by_hash(block_hash).await?.is_none()
                || !storage.is_block_stashed_accepted_async(block_hash).await?
            {
                drop(cancel_recovery);
                let owned_block =
                    Arc::try_unwrap(block.into_block()).unwrap_or_else(|arc| (*arc).clone());
                stash_accepted_block(
                    context.block_worker_channel.classifier_gate(),
                    storage,
                    owned_block,
                    receiving,
                )
                .await?;
            }
            return not_executed_payload_status(storage, parent_hash).await;
        }
        reexecuting_canonical_block =
            is_canonical && block_number <= storage.get_latest_block_number()?;
        // Fall through ; execution below will rebuild the layer.
    }

    // A payload whose parent block is known but whose parent *state* is not
    // reachable (neither on disk nor via the layer cache / overlay) must NOT be
    // executed here: execution would fail with `EvmError::MissingState` ("state root
    // missing"), which was once mapped to INVALID, wrongly poisoning the CL's view of
    // a valid block. It is handled by the ACCEPTED-stash below, which stores the
    // block without executing and lets a later forkchoiceUpdated drive the
    // deep-reorg apply. (Previously a SYNCING guard here short-circuited this
    // exact case and returned SYNCING *without storing the block*, which
    // shadowed the stash entirely and left the deep-reorg replay with no blocks
    // to reorg to. `has_state_root` already cascades through the layer cache, so
    // that guard fired on precisely the stash's condition.) A parent block that
    // is entirely absent still falls through to execution below and is
    // reported as `SYNCING` via `ParentNotFound`.

    // Defer eager execution when the parent block is known but its state is
    // not currently materialized (parent state neither in the layer cache nor
    // on disk). Stash the block in HEADERS+BODIES and return ACCEPTED; a later
    // forkchoiceUpdated pointing at this block (or a descendant) will drive
    // the deep-reorg apply path. Matches geth's `eth/catalyst/api.go` behavior
    // with the `HasBlockAndState` predicate.
    //
    // If the parent is itself unknown, fall through to execution, which
    // returns `ChainError::ParentNotFound` and stashes the block; handled
    // below as `SYNCING`, preserving existing behavior.
    let parent_header = storage.get_block_header_by_hash(block.header.parent_hash)?;
    let parent_can_extend = match &parent_header {
        Some(parent_header) => measure_trie_wait(&mut || {
            if storage.is_inline_merkle_v2() {
                let direct = storage.inline_merkle_v2_can_extend_block(
                    parent_header.number,
                    block.header.parent_hash,
                    parent_header.state_root,
                );
                if direct {
                    Ok(true)
                } else {
                    storage
                        .can_reconcile_inline_merkle_v2_block(parent_header)
                        .map_err(Into::into)
                }
            } else {
                storage
                    .can_extend_state_root(parent_header.state_root)
                    .map_err(Into::into)
            }
        })?,
        None => true,
    };
    let pre_enqueue_trie_wait = std::time::Duration::from_micros(pre_enqueue_trie_wait_us);
    let parent_missing_state = if let Some(parent_header) = &parent_header {
        !parent_can_extend
            || !storage
                .is_block_validated_async(
                    parent_header.number,
                    block.header.parent_hash,
                    parent_header.state_root,
                )
                .await?
    } else {
        false
    };
    if parent_missing_state {
        debug!(
            %block_hash,
            %block_number,
            parent_hash = %block.header.parent_hash,
            "Parent state not materialized; stashing payload as ACCEPTED"
        );
        drop(cancel_recovery);
        let block_parent_hash = block.header.parent_hash;
        let owned_block = Arc::try_unwrap(block.into_block()).unwrap_or_else(|arc| (*arc).clone());
        stash_accepted_block(
            context.block_worker_channel.classifier_gate(),
            storage,
            owned_block,
            receiving,
        )
        .await?;
        return not_executed_payload_status(storage, block_parent_hash).await;
    }

    // Execute and store the block, unless a request for it is already doing so: a
    // consensus client re-sends a slow payload, and the copy must wait for the running
    // execution instead of queueing the block behind it again.
    let (parent_beacon_block_root, requests_hash, block_access_list_hash) = (
        block.header.parent_beacon_block_root,
        block.header.requests_hash,
        block.header.block_access_list_hash,
    );
    let in_flight_payloads = context.block_worker_channel.in_flight();
    let mut payload_backup = Some(payload_backup);
    let mut witness_backup: Option<Arc<PayloadBackup>> = None;
    let mut _follower_retained_permit: Option<tokio::sync::OwnedSemaphorePermit> = None;
    let joined = in_flight_payloads.join_or_start_with_receiving(block_hash, receiving, || {
        // Reserve a classifier slot *before* sending the block to `block_executor` so once
        // Auth-RPC closes its classifier gate on shutdown, no late connection task can
        // enqueue a new block whose classifier would be dropped during runtime teardown.
        let (classifier_token, force_cancel) = context
            .block_worker_channel
            .try_reserve_classifier()
            .ok_or_else(|| {
                ChainError::Custom(
                    "Auth-RPC server is shutting down; refusing new payload execution".to_string(),
                )
            })?;
        let (execution_result, enqueued_at) = enqueue_block(
            context,
            block,
            bal,
            make_witness,
            parent_header,
            cancel_recovery,
            ingress_at,
            pre_enqueue_trie_wait,
        )?;
        Ok::<_, ChainError>((
            classifier_token,
            force_cancel,
            execution_result,
            enqueued_at,
        ))
    });
    let outcome = match joined {
        Ok(Role::Follower { outcome }) => {
            if make_witness {
                witness_backup = payload_backup.take().map(Arc::new);
            } else if let Some(backup) = payload_backup.take() {
                // Plain duplicate followers only need the shared execution outcome; release
                // their raw body backup immediately while retaining any permit covering
                // surviving variable-sized request state (e.g. a string request ID).
                _follower_retained_permit = backup.release_for_plain_follower();
            }
            outcome
        }
        Ok(Role::Leader {
            outcome,
            completion,
            enqueued: (classifier_token, force_cancel, execution_result, enqueued_at),
        }) => {
            // Publish pre-enqueue latency only after the payload is admitted to the executor,
            // and outside `in_flight_payloads`'s mutex.
            if ethrex_blockchain::BLOCK_METRICS_ENABLED
                && let (Some(ingress_at), Some(enqueued_at)) = (ingress_at, enqueued_at)
            {
                ethrex_metrics::blocks::METRICS_BLOCKS.observe_newpayload_pre_enqueue_ms(
                    enqueued_at
                        .saturating_duration_since(ingress_at)
                        .as_secs_f64()
                        * 1000.0,
                );
            }
            debug!(%block_hash, %block_number, "Executing payload");
            let Some(backup) = payload_backup.take() else {
                return Err(RpcErr::Internal(
                    "missing payload backup for leader execution".to_string(),
                ));
            };
            let leader_backup = Arc::new(backup);
            if make_witness {
                witness_backup = Some(Arc::clone(&leader_backup));
            }
            let execution = PayloadExecution {
                storage: context.storage.clone(),
                syncer: syncer.clone(),
                payload: leader_backup,
                block_hash,
                block_number,
                latest_valid_hash,
                reexecuting_canonical_block,
                make_witness,
                parent_beacon_block_root,
                requests_hash,
                block_access_list_hash,
            };
            // Await `execution_result` directly in the leader task while guarded by
            // `LeaderClassifierGuard`: if this HTTP request disconnects mid-execution, `Drop`
            // hands the exact tracked classifier task off to Tokio so followers, bad-block/sync
            // side effects, and Auth-RPC shutdown drain complete identically. On the common
            // `!make_witness && Ok(None)` fast path, this publishes `VALID` directly without an
            // extra `tokio::spawn` scheduler hop.
            let mut guard = LeaderClassifierGuard {
                runtime: tokio::runtime::Handle::current(),
                state: Some(LeaderClassifierState {
                    classifier_token,
                    force_cancel,
                    execution_result,
                    completion,
                    execution,
                }),
            };
            let awaited_result = {
                let state = guard.state.as_mut().expect("guard just initialized");
                tokio::select! {
                    biased;
                    () = state.force_cancel.cancelled() => None,
                    res = &mut state.execution_result => Some(match res {
                        Ok(result) => result,
                        Err(e) => Err(ChainError::Custom(format!(
                            "failed to receive block execution result: {e}"
                        ))),
                    }),
                }
            };
            let state = guard.state.take().expect("guard still armed");
            let Some(result) = awaited_result else {
                drop(state);
                return in_flight::wait(outcome).await;
            };
            if state.force_cancel.is_cancelled() {
                drop(state);
                return in_flight::wait(outcome).await;
            }
            if !make_witness && matches!(&result, Ok(None)) {
                debug!("Block with hash {block_hash} executed and added to storage successfully");
                let status = PayloadStatus::valid_with_hash(block_hash);
                state.completion.publish(Ok(status.clone()));
                drop(state.execution);
                drop(state.classifier_token);
                return Ok(status);
            }
            // Non-`Ok(None)` results or witness encoding may perform async DB writes or heavy
            // encoding that must finish even if this HTTP request disconnects; run them in a
            // tracked task holding `classifier_token`.
            let LeaderClassifierState {
                classifier_token,
                completion,
                execution,
                ..
            } = state;
            tokio::spawn(async move {
                let _classifier_token = classifier_token;
                completion.publish(classify_execution(execution, result).await);
            });
            outcome
        }
        Err(e) => {
            error!("{e} for block {block_hash}");
            return Err(RpcErr::Internal(e.to_string()));
        }
    };

    let mut status = in_flight::wait(outcome).await?;
    if !make_witness {
        status.witness = None;
    } else if status.status == PayloadValidationStatus::Valid && status.witness.is_none() {
        // Either a follower joined a non-witness execution, or a witness leader hit a canonical
        // re-execution whose parent state disappeared mid-flight. Both leader and follower retain
        // `Arc<PayloadBackup>`, so even a header-only canonical block can be rebuilt directly from
        // the incoming request.
        let Some(witness_backup) = witness_backup.as_ref() else {
            return Err(RpcErr::Internal(
                "missing payload backup for witness rebuild".to_string(),
            ));
        };
        let block = witness_backup.rebuild_block(
            parent_beacon_block_root,
            requests_hash,
            block_access_list_hash,
        )?;
        match witness_for_existing_block_or_syncing(
            &block,
            &context.storage,
            &context.blockchain,
            IN_FLIGHT_WITNESS_WAIT,
        )
        .await?
        {
            Some(witness) => status.witness = Some(witness),
            None => return Ok(PayloadStatus::syncing()),
        }
    }
    Ok(status)
}

/// The status of a payload stored without being executed because its parent's state is
/// not reachable (paris.md, `engine_newPayloadV1` specification 6):
///
/// - SYNCING when it builds on our canonical head: it extends the canonical chain, and
///   the data needed to validate it is missing. ACCEPTED is only for a payload that
///   "doesn't extend the canonical chain".
/// - ACCEPTED otherwise: its parent is a known block off the head.
///
/// The head is read from the database ([`Store::durable_canonical_head_hash`]) under the
/// FCU commit seqlock and determinacy guard so an in-flight or indeterminate commit is never
/// observed prematurely.
///
/// Only the stash paths call this, never a payload that executes, so the read is off the
/// normal `newPayload` path.
async fn not_executed_payload_status(
    storage: &Store,
    parent_hash: H256,
) -> Result<PayloadStatus, RpcErr> {
    Ok(
        if storage.durable_canonical_head_hash().await? == Some(parent_hash) {
            PayloadStatus::syncing()
        } else {
            PayloadStatus::accepted()
        },
    )
}

/// Stores `block` without executing it, for the ACCEPTED path.
///
/// The write runs in its own task holding a classifier gate token and ignores
/// cancellation, so it completes even if the request is cancelled on shutdown, and
/// Auth-RPC shutdown waits for it before the node's final `store.shutdown()` flush.
///
/// `receiving`, the request's registration as receiving the block, is released only once
/// the write is done, even if the request is cancelled first, so a forkchoice update
/// waiting for the request reads the stashed block.
pub(crate) async fn stash_accepted_block(
    gate: &AuthRpcClassifierGate,
    storage: &Store,
    block: Block,
    receiving: Option<ReceivingGuard>,
) -> Result<(), RpcErr> {
    let (write_token, _force_cancel) = gate.try_reserve().ok_or_else(|| {
        RpcErr::Internal("Auth-RPC server is shutting down; refusing payload stash".to_string())
    })?;
    let stash_storage = storage.clone();
    tokio::spawn(async move {
        let _write_token = write_token;
        let _receiving = receiving;
        // Persist header/body AND durable ACCEPTED marker atomically, after updating the
        // in-memory set so no concurrent reader can observe the header without seeing its
        // unexecuted status (and restarts retain the marker until execution flushes it).
        stash_storage.stash_accepted_block(block).await
    })
    .await
    .map_err(|e| RpcErr::Internal(format!("payload stash task failed: {e}")))??;
    Ok(())
}

/// What classifying a block's execution needs, owned so it can outlive the requests for
/// the block. Not an `RpcApiContext`: a clone of one holds the block executor's channel
/// open, which would keep the executor alive while a cancelled request's block runs.
struct PayloadExecution {
    storage: Store,
    syncer: Arc<SyncManager>,
    /// Without its block access list (or kept as a zero-copy raw JSON slice), for
    /// rebuilding the block only on rare error paths.
    payload: Arc<PayloadBackup>,
    block_hash: H256,
    block_number: BlockNumber,
    latest_valid_hash: H256,
    reexecuting_canonical_block: bool,
    make_witness: bool,
    parent_beacon_block_root: Option<H256>,
    requests_hash: Option<H256>,
    block_access_list_hash: Option<H256>,
}

/// Turns the block executor's result into the status every request for the block gets.
/// Runs once per execution.
async fn classify_execution(
    execution: PayloadExecution,
    result: Result<Option<ExecutionWitness>, ChainError>,
) -> Result<PayloadStatus, RpcErr> {
    let PayloadExecution {
        storage,
        syncer,
        payload,
        block_hash,
        block_number,
        latest_valid_hash,
        reexecuting_canonical_block,
        make_witness,
        parent_beacon_block_root,
        requests_hash,
        block_access_list_hash,
    } = execution;
    // A block that turns out invalid is recorded for debug_getBadBlocks. Rebuilding
    // it from the payload on that path is far cheaper than cloning every block on
    // the way in, since almost all of them are valid.
    let rebuild_bad_block = || {
        payload.rebuild_block(
            parent_beacon_block_root,
            requests_hash,
            block_access_list_hash,
        )
    };

    match result {
        Err(ChainError::ParentNotFound) => {
            // Start sync
            syncer.sync_to_head(block_hash);
            Ok(PayloadStatus::syncing())
        }
        // Parent block is present but its state isn't available yet (e.g. evicted between the
        // pre-execution reachability check and the worker's snapshot pin, or state regeneration
        // after a restart hasn't reached the CL head). Never mark the block INVALID:
        // - If re-executing an already-canonical block, answer VALID as on the fast path.
        // - If the parent header IS present, stash the block in HEADERS+BODIES and return
        //   ACCEPTED (matching the pre-execution stash path so a subsequent FCU can replay it
        //   locally via deep-reorg without losing the block body).
        // - Otherwise trigger sync and report SYNCING.
        Err(ChainError::ParentStateNotFound | ChainError::EvmError(EvmError::MissingState(_))) => {
            if reexecuting_canonical_block {
                // Return VALID without touching witness storage inside the shared classifier so
                // neither a witness cache miss nor a witness read/decode failure can fail plain
                // `newPayload` followers; witness callers resolve their witness in their own
                // `try_execute_payload` handler above.
                return Ok(PayloadStatus::valid_with_hash(block_hash));
            }
            if storage
                .get_block_header_by_hash(latest_valid_hash)?
                .is_some()
            {
                debug!(
                    %block_hash,
                    %block_number,
                    parent_hash = %latest_valid_hash,
                    "Parent state unavailable at execution pin; stashing payload as ACCEPTED"
                );
                storage.stash_accepted_block(rebuild_bad_block()?).await?;
                return not_executed_payload_status(&storage, latest_valid_hash).await;
            }
            debug!(%block_hash, "Parent state not found, returning SYNCING and triggering sync");
            syncer.sync_to_head(block_hash);
            Ok(PayloadStatus::syncing())
        }
        // Local VM database failures are infrastructure errors, never deterministic consensus
        // invalidity: never persist an invalid-ancestor / bad-block record or answer INVALID.
        Err(ChainError::EvmError(ethrex_vm::EvmError::DB(error))) => {
            warn!(%block_hash, %block_number, "Database error executing block: {error}");
            Err(RpcErr::Internal(error))
        }
        // A block already on our canonical chain was validated when it joined it, so a
        // failed re-execution means the parent state we rebuilt for it is wrong, not that
        // the block is. Recording it as bad would make us reject our own canonical chain
        // and everything built on it. Return VALID without reading witness storage inside the
        // shared classifier so plain `newPayload` followers are never affected by witness cache
        // errors or missing parent state; witness callers resolve their witness per-request above.
        // A failure of this node (a database read) is not that: the state was not rebuilt, so
        // it is answered with the internal error below, never as the block's status.
        Err(error @ (ChainError::InvalidBlock(_) | ChainError::EvmError(_)))
            if reexecuting_canonical_block && error.is_invalid_block() =>
        {
            error!(%block_hash, %block_number, "Re-executing a canonical block failed, keeping it: {error}");
            Ok(PayloadStatus::valid_with_hash(block_hash))
        }
        // Only an error that proves the block breaks a protocol rule may get it recorded
        // as bad and answered INVALID. Those records outlive the request: a block marked
        // bad stays INVALID on every retry, so a failure of this node (a database read,
        // a broken internal invariant) must never reach them.
        Err(error) if error.is_invalid_block() => {
            warn!(%block_hash, %block_number, "Error executing block: {error}");
            storage
                .set_latest_valid_ancestor(block_hash, latest_valid_hash)
                .await?;
            storage.add_bad_block(rebuild_bad_block()?).await?;
            let validation_error = match error {
                ChainError::InvalidBlock(error) => error.to_string(),
                ChainError::EvmError(error) => error.to_string(),
                other => other.to_string(),
            };
            super::fork_choice::invalid_payload_status_with_normalized_ancestor(
                &storage,
                latest_valid_hash,
                validation_error,
            )
        }
        // The execution-apis spec: "If any of the above fails due to errors unrelated to
        // the normal processing flow of the method, client software MUST respond with an
        // error object." Nothing is recorded, so a retry executes the block again.
        Err(ChainError::StoreError(error)) => {
            warn!(%block_hash, %block_number, "Error storing block: {error}");
            Err(RpcErr::Internal(error.to_string()))
        }
        Err(e) => {
            error!("{e} for block {block_hash}");
            Err(RpcErr::Internal(e.to_string()))
        }
        Ok(witness) => {
            debug!("Block with hash {block_hash} executed and added to storage successfully");
            let mut status = PayloadStatus::valid_with_hash(block_hash);
            if make_witness {
                let witness = witness.ok_or_else(|| {
                    RpcErr::Internal("Payload executed without producing a witness".to_string())
                })?;
                status.witness = Some(encode_witness_for_engine_rpc(witness)?);
            }
            Ok(status)
        }
    }
}

async fn payload_status_for_existing_block(
    block: &Block,
    storage: &Store,
    blockchain: &Blockchain,
    make_witness: bool,
) -> Result<PayloadStatus, RpcErr> {
    let block_hash = block.hash();
    let mut status = PayloadStatus::valid_with_hash(block_hash);

    if make_witness {
        match witness_for_existing_block_or_syncing(
            block,
            storage,
            blockchain,
            IN_FLIGHT_WITNESS_WAIT,
        )
        .await?
        {
            Some(witness) => status.witness = Some(witness),
            None => return Ok(PayloadStatus::syncing()),
        }
    }

    Ok(status)
}

/// Returns `Ok(Some(encoded_witness))` for an already-known block (serving a cached witness or
/// generating one), or `Ok(None)` when a cache miss cannot be regenerated now: the parent's
/// state root is unavailable/pruned, or a deep reorg is being applied (callers translate
/// `Ok(None)` to `PayloadStatus::syncing()`).
/// Storage/decode failures always propagate as `Err(RpcErr::Internal(..))`.
/// A witness being built elsewhere is waited for, up to `in_flight_wait`, before one is
/// generated here.
async fn witness_for_existing_block_or_syncing(
    block: &Block,
    storage: &Store,
    blockchain: &Blockchain,
    in_flight_wait: std::time::Duration,
) -> Result<Option<Bytes>, RpcErr> {
    let block_hash = block.hash();
    if let Some(json_bytes) = storage.get_witness_json_bytes(block.header.number, block_hash)? {
        return encode_witness_json_for_engine_rpc(&json_bytes).map(Some);
    }
    // A witness being built, on the witness thread for the block's import or by another
    // request, is waited for rather than built again: that build pinned the parent state it
    // reads, which a checkpoint may since have taken out of the database. One lookup finds it
    // kept or in flight, so a build that publishes after the read above is found kept.
    match storage.witness_cache().lookup(&block_hash) {
        WitnessLookup::Ready(json_bytes) => {
            return encode_witness_json_for_engine_rpc(&json_bytes).map(Some);
        }
        WitnessLookup::Pending(waiter) => {
            if let Ok(Some(json_bytes)) = tokio::time::timeout(in_flight_wait, waiter.wait()).await
            {
                return encode_witness_json_for_engine_rpc(&json_bytes).map(Some);
            }
            // The build ended without a witness, or is still running past the wait: the
            // witness is built here.
        }
        WitnessLookup::Miss => {}
    }

    let parent_state_available = || -> Result<bool, RpcErr> {
        Ok(
            match storage.get_block_header_by_hash(block.header.parent_hash)? {
                Some(parent) => storage.has_state_root(parent.state_root)?,
                None => false,
            },
        )
    };
    if !parent_state_available()? {
        return Ok(None);
    }

    // Regenerating the witness executes the block and writes its state, which must not
    // cross a deep reorg's layer-cache swap, the journal edge it reads, or a direct branch
    // replay: hold deep reorgs off for as long as it runs, and answer SYNCING (the
    // consensus client retries) while a reorg pass is in flight.
    let Some(_deep_reorgs_held_off) = blockchain.try_hold_off_deep_reorgs() else {
        return Ok(None);
    };
    match blockchain
        .generate_witness_for_blocks(std::slice::from_ref(block))
        .await
    {
        Ok(witness) => encode_witness_for_engine_rpc(witness).map(Some),
        Err(
            error @ (ChainError::ParentStateNotFound
            | ChainError::TrieError(_)
            | ChainError::EvmError(_)),
        ) => {
            if !parent_state_available()? {
                return Ok(None);
            }
            Err(RpcErr::Internal(format!(
                "Failed to build execution witness: {error}"
            )))
        }
        Err(error) => Err(RpcErr::Internal(format!(
            "Failed to build execution witness: {error}"
        ))),
    }
}

/// How long `engine_newPayloadWithWitness*` waits for a witness being built elsewhere before
/// building one itself.
const IN_FLIGHT_WITNESS_WAIT: std::time::Duration = std::time::Duration::from_secs(30);

/// Encodes a witness kept or built as `debug_executionWitness` JSON in the standard opaque
/// `engine_newPayloadWithWitness*` witness format.
fn encode_witness_json_for_engine_rpc(json: &[u8]) -> Result<Bytes, RpcErr> {
    let rpc_witness = serde_json::from_slice(json)
        .map_err(|error| RpcErr::Internal(format!("Failed to parse cached witness: {error}")))?;
    encode_rpc_witness_for_engine_rpc(rpc_witness)
}

fn encode_witness_for_engine_rpc(witness: ExecutionWitness) -> Result<Bytes, RpcErr> {
    let rpc_witness = RpcExecutionWitness::try_from(witness).map_err(|error| {
        RpcErr::Internal(format!("Failed to encode execution witness: {error}"))
    })?;
    encode_rpc_witness_for_engine_rpc(rpc_witness)
}

/// Encodes the witness in the standard opaque `engine_newPayloadWithWitness*` shape.
///
/// Format: geth returns `rlp.EncodeToBytes(proofs)` from `newPayload`, and
/// `stateless.Witness::EncodeRLP` delegates to [`ExtWitness`] — see its docs
/// for the shape and geth references.
/// Additional references:
/// https://github.com/ethereum/go-ethereum/blob/4daaaadfc4706b0a49d4dfde3559de7be968c28a/core/stateless/encoding.go#L92-L98
/// https://github.com/ethereum/go-ethereum/blob/4daaaadfc4706b0a49d4dfde3559de7be968c28a/eth/catalyst/api.go#L915-L920
fn encode_rpc_witness_for_engine_rpc(rpc_witness: RpcExecutionWitness) -> Result<Bytes, RpcErr> {
    let mut headers = rpc_witness
        .headers
        .iter()
        .map(|header| BlockHeader::decode(header.as_ref()))
        .collect::<Result<Vec<_>, _>>()
        .map_err(|error| RpcErr::Internal(format!("Failed to decode witness header: {error}")))?;
    headers.sort_by_key(|header| header.number);
    let mut codes = rpc_witness.codes;
    codes.sort_by(|a, b| a.as_ref().cmp(b.as_ref()));
    let mut state = rpc_witness.state;
    state.sort_by(|a, b| a.as_ref().cmp(b.as_ref()));
    let mut keys = rpc_witness.keys;
    keys.sort_by(|a, b| a.as_ref().cmp(b.as_ref()));
    let ext_witness = ExtWitness {
        headers,
        codes,
        state,
        keys,
    };
    Ok(Bytes::from(ext_witness.encode_to_vec()))
}

fn parse_get_payload_request(params: &Option<Vec<Box<RawValue>>>) -> Result<u64, RpcErr> {
    let params = params
        .as_ref()
        .ok_or(RpcErr::BadParams("No params provided".to_owned()))?;
    if params.len() != 1 {
        return Err(RpcErr::BadParams("Expected 1 param".to_owned()));
    };
    let Ok(hex_str) = serde_json::from_str::<String>(params[0].get()) else {
        return Err(RpcErr::BadParams(
            "Expected param to be a string".to_owned(),
        ));
    };
    // Check that the hex string is 0x prefixed
    let Some(hex_str) = hex_str.strip_prefix("0x") else {
        return Err(RpcErr::BadHexFormat(0));
    };
    // A payload id is 8 bytes of DATA, so all 16 of its hex digits are written
    // (execution-apis common.md, Encoding).
    if hex_str.len() != 16 || !hex_str.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(RpcErr::WrongParam("payloadId".to_string()));
    }
    let Ok(payload_id) = u64::from_str_radix(hex_str, 16) else {
        return Err(RpcErr::BadHexFormat(0));
    };
    Ok(payload_id)
}

/// `payload_id` as the `getPayload` methods take it: 8 bytes of DATA, `0x` and 16 hex
/// digits, leading zeros included.
fn payload_id_text(payload_id: u64) -> String {
    format!("{payload_id:#018x}")
}

fn validate_fork(timestamp: u64, fork: Fork, context: &RpcApiContext) -> Result<(), RpcErr> {
    // Check timestamp matches valid fork
    let chain_config = &context.storage.get_chain_config();
    let current_fork = chain_config.get_fork(timestamp);

    if current_fork != fork {
        return Err(RpcErr::UnsupportedFork(format!("{current_fork:?}")));
    }
    Ok(())
}

async fn get_payload(payload_id: u64, context: &RpcApiContext) -> Result<PayloadBundle, RpcErr> {
    info!(
        id = %format!("{:#018x}", payload_id),
        "Requested payload with"
    );
    let (blobs_bundle, requests, block_value, block, block_access_list) = {
        let PayloadBuildResult {
            blobs_bundle,
            block_value,
            requests,
            payload,
            block_access_list,
            ..
        } = context
            .blockchain
            .get_payload(payload_id)
            .await
            .map_err(|err| match err {
                ChainError::UnknownPayload => {
                    RpcErr::UnknownPayload(format!("Payload with id {payload_id:#018x} not found",))
                }
                err => RpcErr::Internal(err.to_string()),
            })?;
        (
            blobs_bundle,
            requests,
            block_value,
            payload,
            block_access_list,
        )
    };

    let new_payload = PayloadBundle {
        block,
        block_value,
        blobs_bundle,
        requests,
        block_access_list,
    };

    Ok(new_payload)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_utils::{TestContext, default_context_with_storage, raw_params};
    use crate::types::payload::EncodedTransaction;
    use ethrex_common::U256;
    use ethrex_rlp::encode::RLPEncode;
    use ethrex_storage::{EngineType, Store};

    fn header(number: u64) -> BlockHeader {
        BlockHeader {
            number,
            ..Default::default()
        }
    }

    fn v5_payload() -> ExecutionPayload {
        ExecutionPayload {
            parent_hash: H256::zero(),
            fee_recipient: Default::default(),
            state_root: H256::zero(),
            receipts_root: H256::zero(),
            logs_bloom: Default::default(),
            prev_randao: H256::zero(),
            block_number: 0,
            gas_limit: 30_000_000,
            gas_used: 0,
            timestamp: 0,
            extra_data: Bytes::new(),
            base_fee_per_gas: ethrex_common::U256::one(),
            block_hash: H256::zero(),
            transactions: vec![],
            withdrawals: Some(vec![]),
            blob_gas_used: Some(0),
            excess_blob_gas: Some(0),
            slot_number: Some(0),
            block_access_list: Some(BlockAccessList::default()),
            burned_fees: None,
        }
    }

    /// The V4 shape: V5 minus the two Amsterdam-only fields.
    fn v4_payload() -> ExecutionPayload {
        ExecutionPayload {
            slot_number: None,
            block_access_list: None,
            ..v5_payload()
        }
    }

    #[test]
    fn new_payload_with_witness_v4_parses_like_v4() {
        let params = Some(vec![
            serde_json::json!(v4_payload()),
            serde_json::json!(Vec::<H256>::new()),
            serde_json::json!(H256::zero()),
            serde_json::json!(Vec::<EncodedRequests>::new()),
        ]);

        let request = NewPayloadWithWitnessV4Request::parse(&raw_params(&params)).unwrap();

        assert_eq!(request.0.payload.block_access_list, None);
        assert_eq!(request.0.execution_requests.len(), 0);
    }

    /// A Prague-era block built on the `execution-api.json` genesis (Prague at
    /// t=0, no Amsterdam), returned together with the store it was built on.
    /// The block is built but not stored, so a newPayload call executes it.
    async fn prague_block_and_store() -> (Block, Store) {
        use ethrex_blockchain::Blockchain;
        use ethrex_blockchain::payload::{BuildPayloadArgs, create_payload};
        use ethrex_common::types::{DEFAULT_BUILDER_GAS_CEIL, ELASTICITY_MULTIPLIER};

        let store = genesis_store().await;
        let blockchain = Blockchain::for_test_harness(store.clone());
        let genesis_header = store.get_block_header(0).unwrap().unwrap();
        let args = BuildPayloadArgs {
            parent: genesis_header.hash(),
            timestamp: genesis_header.timestamp + 12,
            fee_recipient: Default::default(),
            random: H256::zero(),
            withdrawals: Some(Vec::new()),
            beacon_root: Some(H256::zero()),
            slot_number: None,
            version: 1,
            elasticity_multiplier: ELASTICITY_MULTIPLIER,
            gas_ceil: DEFAULT_BUILDER_GAS_CEIL,
        };
        let template = create_payload(&args, &store, Bytes::new()).expect("template");
        let built = blockchain.build_payload(template).expect("build payload");
        (built.payload, store)
    }

    /// A store holding only the `execution-api.json` genesis.
    async fn genesis_store() -> Store {
        use ethrex_common::types::Genesis;

        let genesis_path = std::path::Path::new(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../../fixtures/genesis/execution-api.json"
        ));
        let genesis = Genesis::try_from(genesis_path).expect("load genesis");
        let mut store = Store::new("v4-witness", EngineType::InMemory).expect("store");
        store.add_initial_state(genesis).await.expect("genesis");
        store
    }

    fn v4_params_for(block: &Block) -> Option<Vec<Value>> {
        Some(vec![
            serde_json::json!(ExecutionPayload::from_block(block.clone(), None)),
            serde_json::json!(Vec::<H256>::new()),
            serde_json::json!(H256::zero()),
            serde_json::json!(Vec::<EncodedRequests>::new()),
        ])
    }

    /// Upstream ships no V4 payload with an `executionWitness` (the pre-fork
    /// blocks in the zkevm fixtures carry none), so the fixture runner cannot
    /// grade this endpoint. The oracle is the witness ethrex itself derives for
    /// the same block through `generate_witness_for_blocks`, which is what
    /// `debug_executionWitness` serves: the engine variant must return exactly
    /// those bytes, and the plain V4 call must return the same status without
    /// a `witness` field.
    #[tokio::test]
    async fn new_payload_with_witness_v4_returns_the_witness_debug_rpc_would() {
        use ethrex_common::types::block_execution_witness::ExtWitness;
        use ethrex_rlp::decode::RLPDecode;

        let (block, store) = prague_block_and_store().await;
        let params = v4_params_for(&block);
        let ctx = default_context_with_storage(store).await;

        let response = NewPayloadWithWitnessV4Request::parse(&raw_params(&params))
            .expect("parse")
            .handle(ctx.clone())
            .await
            .expect("handle");
        assert_eq!(response["status"], "VALID", "{response:?}");
        assert_eq!(
            response["latestValidHash"],
            serde_json::json!(block.hash()),
            "{response:?}"
        );

        let witness_hex = response["witness"]
            .as_str()
            .expect("with-witness response carries a witness");
        let witness_bytes = hex::decode(witness_hex.strip_prefix("0x").unwrap()).unwrap();
        ExtWitness::decode(&witness_bytes).expect("witness is geth's ExtWitness RLP");

        let oracle = ctx
            .blockchain
            .generate_witness_for_blocks(std::slice::from_ref(&block))
            .await
            .expect("debug witness for the same block");
        let oracle_bytes = encode_witness_for_engine_rpc(oracle).expect("encode oracle");
        assert_eq!(witness_bytes, oracle_bytes.as_ref());

        // Same block through plain V4: identical status, and no witness field at
        // all rather than an empty one (the field is skipped when absent).
        let plain = NewPayloadV4Request::parse(&raw_params(&params))
            .expect("parse")
            .handle(ctx.clone())
            .await
            .expect("handle");
        assert_eq!(plain["status"], "VALID", "{plain:?}");
        assert!(plain.get("witness").is_none(), "{plain:?}");
    }

    /// A block imported by plain `newPayload` whose witness is still being built, as the
    /// witness thread builds it, SHALL have `engine_newPayloadWithWitnessV4` for that block
    /// wait for the build and return its witness rather than build one of its own.
    #[tokio::test]
    async fn new_payload_with_witness_v4_waits_for_the_witness_being_built() {
        let (block, store) = prague_block_and_store().await;
        let params = v4_params_for(&block);
        let ctx = default_context_with_storage(store.clone()).await;
        let plain = NewPayloadV4Request::parse(&raw_params(&params))
            .expect("parse")
            .handle(ctx.clone())
            .await
            .expect("handle");
        assert_eq!(plain["status"], "VALID", "{plain:?}");

        let publisher = store
            .witness_cache()
            .begin(block.hash())
            .expect("nothing kept or in flight");
        let request = NewPayloadWithWitnessV4Request::parse(&raw_params(&params)).expect("parse");
        let response = tokio::spawn({
            let ctx = ctx.clone();
            async move { request.handle(ctx).await }
        });
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        assert!(
            !response.is_finished(),
            "the request waits for the build in flight"
        );

        // The build in flight publishes a witness no build of the block gives: the one
        // returned can only be it.
        let built = ctx
            .blockchain
            .generate_witness_for_blocks(std::slice::from_ref(&block))
            .await
            .expect("witness");
        let mut published = RpcExecutionWitness::try_from(built).expect("rpc witness");
        published.codes = vec![Bytes::from_static(&[0xfe])];
        let expected = encode_rpc_witness_for_engine_rpc(published.clone()).expect("encode");
        publisher.publish(Bytes::from(published.to_json_bytes()));

        let response = response.await.expect("task").expect("handle");
        assert_eq!(response["status"], "VALID", "{response:?}");
        let witness_hex = response["witness"].as_str().expect("a witness");
        let witness = hex::decode(witness_hex.strip_prefix("0x").expect("0x")).expect("hex");
        assert_eq!(witness, expected.as_ref());
    }

    /// A witness build still running past the wait SHALL not hold the request: the witness is
    /// built for it instead, and the build in flight stays registered.
    #[tokio::test]
    async fn a_witness_build_running_past_the_wait_is_not_waited_for() {
        let (block, store) = prague_block_and_store().await;
        let params = v4_params_for(&block);
        let ctx = default_context_with_storage(store.clone()).await;
        let plain = NewPayloadV4Request::parse(&raw_params(&params))
            .expect("parse")
            .handle(ctx.clone())
            .await
            .expect("handle");
        assert_eq!(plain["status"], "VALID", "{plain:?}");

        let _publisher = store
            .witness_cache()
            .begin(block.hash())
            .expect("nothing kept or in flight");
        let witness = tokio::time::timeout(
            std::time::Duration::from_secs(60),
            witness_for_existing_block_or_syncing(
                &block,
                &store,
                &ctx.blockchain,
                std::time::Duration::from_millis(50),
            ),
        )
        .await
        .expect("the wait for the build in flight ends")
        .expect("witness")
        .expect("the parent state is available");
        let built = ctx
            .blockchain
            .generate_witness_for_blocks(std::slice::from_ref(&block))
            .await
            .expect("witness");
        assert_eq!(
            witness,
            encode_witness_for_engine_rpc(built).expect("encode")
        );
        assert!(
            store.witness_cache().is_in_flight(&block.hash()),
            "the build in flight stays registered"
        );
    }

    /// The witness variant shares V4's fork window. An Amsterdam-active
    /// timestamp must be refused with -38005 before anything is executed,
    /// exactly as `engine_newPayloadV4` does, so asking for a witness cannot
    /// be used to slip a V5-era payload through the V4 entry point.
    #[tokio::test]
    async fn new_payload_with_witness_v4_rejects_amsterdam_timestamps() {
        use ethrex_common::types::Genesis;

        let (block, _) = prague_block_and_store().await;
        let params = v4_params_for(&block);

        let genesis_path = std::path::Path::new(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../../fixtures/genesis/execution-api.json"
        ));
        let mut genesis = Genesis::try_from(genesis_path).expect("load genesis");
        genesis.config.osaka_time = Some(0);
        genesis.config.bpo1_time = Some(0);
        genesis.config.bpo2_time = Some(0);
        genesis.config.amsterdam_time = Some(0);
        let mut store = Store::new("v4-witness-amsterdam", EngineType::InMemory).expect("store");
        store.add_initial_state(genesis).await.expect("genesis");
        let ctx = default_context_with_storage(store).await;

        let err = NewPayloadWithWitnessV4Request::parse(&raw_params(&params))
            .expect("parse")
            .handle(ctx.clone())
            .await
            .expect_err("Amsterdam timestamps are not a V4 concern");
        assert!(matches!(err, RpcErr::UnsupportedFork(_)), "{err:?}");
    }

    #[test]
    fn new_payload_with_witness_v5_parses_like_v5() {
        let params = Some(vec![
            serde_json::json!(v5_payload()),
            serde_json::json!(Vec::<H256>::new()),
            serde_json::json!(H256::zero()),
            serde_json::json!(Vec::<EncodedRequests>::new()),
        ]);

        let request = NewPayloadWithWitnessV5Request::parse(&raw_params(&params)).unwrap();

        assert_eq!(request.0.payload.slot_number, Some(0));
        assert!(request.0.raw_block_access_list.is_some());

        // The request sent for it carries the same parameters.
        let sent = RpcRequest::from(request);
        assert_eq!(sent.method, "engine_newPayloadWithWitnessV5");
        let sent: Vec<Value> = sent
            .params
            .unwrap()
            .iter()
            .map(|param| serde_json::from_str(param.get()).unwrap())
            .collect();
        assert_eq!(Some(sent), params);
    }

    /// Parsing a V5 payload keeps the bytes of its block access list and does not decode
    /// them, which waits for the fork check: bytes that decode, bytes that do not, and none
    /// at all (`"0x"`, which is a list present and undecodable, not a missing one) are kept
    /// alike. Only a missing list and `null` read as none.
    #[test]
    fn new_payload_v5_parse_keeps_the_block_access_list_bytes_undecoded() {
        let parse = |list: Option<Value>| {
            let mut payload = serde_json::json!(v5_payload());
            payload.as_object_mut().unwrap().remove("blockAccessList");
            if let Some(list) = list {
                payload["blockAccessList"] = list;
            }
            let params = Version::V5.params(payload, &[]);
            NewPayloadV5Request::parse(&raw_params(&Some(params))).expect("the payload parses")
        };
        for (text, bytes) in [("0xc0", &[0xc0][..]), ("0x01", &[0x01]), ("0x", &[])] {
            let request = parse(Some(text.into()));
            assert_eq!(request.raw_block_access_list.as_deref(), Some(bytes));
            assert!(request.payload.block_access_list.is_none(), "{text}");
        }
        for missing in [None, Some(Value::Null)] {
            assert!(parse(missing).raw_block_access_list.is_none());
        }
    }

    #[test]
    fn new_payload_v5_rejects_missing_slot_number() {
        let mut payload = v5_payload();
        payload.slot_number = None;

        let err = validate_execution_payload_v5(&payload).unwrap_err();

        assert!(matches!(err, RpcErr::WrongParam(param) if param == "slot_number"));
    }

    #[test]
    fn engine_witness_encoding_matches_geth_ext_witness_shape() {
        let header_1 = header(1);
        let header_2 = header(2);
        let witness = RpcExecutionWitness {
            headers: vec![
                header_2.encode_to_vec().into(),
                header_1.encode_to_vec().into(),
            ],
            codes: vec![
                Bytes::from_static(&[0x02]),
                Bytes::from_static(&[0x01, 0xff]),
                Bytes::from_static(&[0x01]),
            ],
            state: vec![
                Bytes::from_static(&[0xff]),
                Bytes::from_static(&[0x00]),
                Bytes::from_static(&[0x7f]),
            ],
            keys: vec![Bytes::from_static(&[0x03]), Bytes::from_static(&[0x02])],
        };

        let encoded = encode_rpc_witness_for_engine_rpc(witness).unwrap();

        let expected_headers = vec![header_1, header_2];
        let expected_codes = vec![
            Bytes::from_static(&[0x01]),
            Bytes::from_static(&[0x01, 0xff]),
            Bytes::from_static(&[0x02]),
        ];
        let expected_state = vec![
            Bytes::from_static(&[0x00]),
            Bytes::from_static(&[0x7f]),
            Bytes::from_static(&[0xff]),
        ];
        let expected_keys = vec![Bytes::from_static(&[0x02]), Bytes::from_static(&[0x03])];
        let expected = (
            expected_headers,
            expected_codes,
            expected_state,
            expected_keys,
        )
            .encode_to_vec();

        assert_eq!(encoded.as_ref(), expected.as_slice());
    }

    #[test]
    fn engine_witness_encoding_from_execution_witness_matches_expected_bytes() {
        let header_1 = header(1);
        let header_2 = header(2);
        let witness = ExecutionWitness {
            codes: vec![vec![0x02], vec![0x01]],
            block_headers_bytes: vec![header_2.encode_to_vec(), header_1.encode_to_vec()],
            first_block_number: 1,
            chain_config: ChainConfig::default(),
            state_trie_root: None,
            storage_trie_roots: Default::default(),
        };

        let encoded = encode_witness_for_engine_rpc(witness).unwrap();

        let expected = (
            vec![header_1, header_2],
            vec![Bytes::from_static(&[0x01]), Bytes::from_static(&[0x02])],
            Vec::<Bytes>::new(),
            Vec::<Bytes>::new(),
        )
            .encode_to_vec();
        assert_eq!(encoded.as_ref(), expected.as_slice());
    }

    async fn test_context() -> TestContext {
        let storage = Store::new("test-payload-bodies", EngineType::InMemory)
            .expect("Failed to create test store");
        default_context_with_storage(storage).await
    }

    #[tokio::test]
    async fn get_payload_bodies_by_hash_v1_accepts_exactly_max_size() {
        // Spec: clients MUST support request sizes of at least the max constant, so
        // exactly MAX must be served, not rejected.
        let request = GetPayloadBodiesByHashV1Request {
            hashes: vec![BlockHash::default(); GET_PAYLOAD_BODIES_REQUEST_MAX_SIZE as usize],
        };
        let result = request.handle(test_context().await.clone()).await;
        assert!(!matches!(result, Err(RpcErr::TooLargeRequest)));
    }

    #[tokio::test]
    async fn get_payload_bodies_by_hash_v1_rejects_above_max_size() {
        let request = GetPayloadBodiesByHashV1Request {
            hashes: vec![BlockHash::default(); GET_PAYLOAD_BODIES_REQUEST_MAX_SIZE as usize + 1],
        };
        let result = request.handle(test_context().await.clone()).await;
        assert!(matches!(result, Err(RpcErr::TooLargeRequest)));
    }

    #[tokio::test]
    async fn get_payload_bodies_by_range_v1_accepts_exactly_max_size() {
        let request = GetPayloadBodiesByRangeV1Request {
            start: 1,
            count: GET_PAYLOAD_BODIES_REQUEST_MAX_SIZE,
        };
        let result = request.handle(test_context().await.clone()).await;
        assert!(!matches!(result, Err(RpcErr::TooLargeRequest)));
    }

    #[tokio::test]
    async fn get_payload_bodies_by_range_v1_rejects_above_max_size() {
        let request = GetPayloadBodiesByRangeV1Request {
            start: 1,
            count: GET_PAYLOAD_BODIES_REQUEST_MAX_SIZE + 1,
        };
        let result = request.handle(test_context().await.clone()).await;
        assert!(matches!(result, Err(RpcErr::TooLargeRequest)));
    }

    #[tokio::test]
    async fn get_payload_bodies_by_hash_v2_accepts_exactly_max_size() {
        let request = GetPayloadBodiesByHashV2Request {
            hashes: vec![BlockHash::default(); (GET_PAYLOAD_BODIES_REQUEST_MAX_SIZE) as usize],
        };
        let result = request.handle(test_context().await.clone()).await;
        assert!(!matches!(result, Err(RpcErr::TooLargeRequest)));
    }

    #[tokio::test]
    async fn get_payload_bodies_by_hash_v2_rejects_above_max_size() {
        let request = GetPayloadBodiesByHashV2Request {
            hashes: vec![BlockHash::default(); (GET_PAYLOAD_BODIES_REQUEST_MAX_SIZE + 1) as usize],
        };
        let result = request.handle(test_context().await.clone()).await;
        assert!(matches!(result, Err(RpcErr::TooLargeRequest)));
    }

    #[tokio::test]
    async fn get_payload_bodies_by_range_v2_accepts_exactly_max_size() {
        let request = GetPayloadBodiesByRangeV2Request {
            start: 1,
            count: GET_PAYLOAD_BODIES_REQUEST_MAX_SIZE,
        };
        let result = request.handle(test_context().await.clone()).await;
        assert!(!matches!(result, Err(RpcErr::TooLargeRequest)));
    }

    #[tokio::test]
    async fn get_payload_bodies_by_range_v2_rejects_above_max_size() {
        let request = GetPayloadBodiesByRangeV2Request {
            start: 1,
            count: GET_PAYLOAD_BODIES_REQUEST_MAX_SIZE + 1,
        };
        let result = request.handle(test_context().await.clone()).await;
        assert!(matches!(result, Err(RpcErr::TooLargeRequest)));
    }

    /// Sends `payload` through `engine_newPayloadV4` on the chain of
    /// `prague_block_and_store`.
    async fn new_payload_v4(context: &RpcApiContext, payload: &ExecutionPayload) -> Value {
        let params = Some(vec![
            serde_json::json!(payload),
            serde_json::json!(Vec::<H256>::new()),
            serde_json::json!(H256::zero()),
            serde_json::json!(Vec::<EncodedRequests>::new()),
        ]);
        NewPayloadV4Request::parse(&raw_params(&params))
            .expect("parse")
            .handle(context.clone())
            .await
            .expect("handle")
    }

    /// `block`'s payload with different contents but the same claimed hash.
    /// `count` decodable transactions, never executed.
    fn encoded_transactions(count: usize) -> Vec<EncodedTransaction> {
        use ethrex_common::types::{LegacyTransaction, Transaction};
        (0..count)
            .map(|nonce| {
                let tx = Transaction::LegacyTransaction(LegacyTransaction {
                    nonce: nonce as u64,
                    ..Default::default()
                });
                EncodedTransaction(Bytes::from(tx.encode_canonical_to_vec()))
            })
            .collect()
    }

    /// `block`'s payload with different contents but the same claimed hash, with enough
    /// transactions that the stored header is looked up while the block is built.
    fn forged_payload(block: &Block) -> (ExecutionPayload, H256) {
        let mut forged = ExecutionPayload::from_block(block.clone(), None);
        forged.transactions = encoded_transactions(MIN_TRANSACTIONS_FOR_PAYLOAD_POOL);
        let forged_hash = get_block_from_payload(
            &forged,
            Some(H256::zero()),
            Some(compute_requests_hash(&[])),
            None,
        )
        .expect("forged payload decodes")
        .hash();
        assert_ne!(forged_hash, block.hash());
        (forged, forged_hash)
    }

    fn assert_block_hash_mismatch(response: &Value, actual: H256, claimed: H256) {
        assert_eq!(response["status"], "INVALID", "{response:?}");
        assert_eq!(response["latestValidHash"], Value::Null, "{response:?}");
        assert_eq!(
            response["validationError"],
            format!("Invalid block hash. Expected {actual:#x}, got {claimed:#x}"),
            "{response:?}"
        );
    }

    /// Nothing about the block with hash `hash` was recorded.
    async fn assert_nothing_recorded_for(storage: &Store, hash: H256) {
        assert_eq!(storage.get_block_header_by_hash(hash).unwrap(), None);
        assert_eq!(storage.get_block_body_by_hash(hash).await.unwrap(), None);
        assert_eq!(storage.get_pending_block(hash).await.unwrap(), None);
        assert_eq!(storage.get_latest_valid_ancestor(hash).await.unwrap(), None);
    }

    /// A payload whose claimed hash is not its block's gets the block-hash error before
    /// anything is recorded, whatever the claimed hash names:
    /// - a block whose execution is in flight: the payload must not join that execution
    ///   and wait for it;
    /// - a hash nothing has: nothing is stored under either hash, and the real block then
    ///   executes as if it had never been seen;
    /// - a stored block: the stored header is looked up with the claimed hash while the
    ///   block is still being decoded, and the payload must still get the block-hash
    ///   error, not the VALID of the block it impersonates, with the real block's records
    ///   left as they were.
    ///
    /// The three cases share one context, in the order in which each one's preconditions
    /// hold.
    #[tokio::test]
    async fn payloads_claiming_another_block_hash_are_invalid_and_change_nothing() {
        let (block, store) = prague_block_and_store().await;
        let ctx = default_context_with_storage(store).await;
        let real_hash = block.hash();
        let real = ExecutionPayload::from_block(block.clone(), None);
        let (forged, forged_hash) = forged_payload(&block);

        // The claimed block is being executed.
        let Ok(Role::Leader { completion, .. }) = ctx
            .block_worker_channel
            .in_flight()
            .join_or_start(real_hash, || Ok::<(), RpcErr>(()))
        else {
            panic!("nothing else is executing the block");
        };
        let response = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            new_payload_v4(&ctx, &forged),
        )
        .await
        .expect("the forged payload waited on the in-flight execution");
        assert_block_hash_mismatch(&response, forged_hash, real_hash);
        assert_nothing_recorded_for(&ctx.storage, real_hash).await;
        drop(completion);

        // The claimed hash is no block's.
        let claimed_hash = H256::repeat_byte(0xab);
        let mut wrong = real.clone();
        wrong.block_hash = claimed_hash;
        let response = new_payload_v4(&ctx, &wrong).await;
        assert_block_hash_mismatch(&response, real_hash, claimed_hash);
        assert_nothing_recorded_for(&ctx.storage, real_hash).await;
        assert_nothing_recorded_for(&ctx.storage, claimed_hash).await;
        assert!(ctx.storage.get_bad_blocks().await.unwrap().is_empty());
        let response = new_payload_v4(&ctx, &real).await;
        assert_eq!(response["status"], "VALID", "{response:?}");
        assert_eq!(response["latestValidHash"], serde_json::json!(real_hash));

        // The claimed block is stored.
        let canonical_before = ctx
            .storage
            .get_canonical_block_hash_sync(block.header.number)
            .unwrap();
        let response = new_payload_v4(&ctx, &forged).await;
        assert_block_hash_mismatch(&response, forged_hash, real_hash);
        assert_eq!(
            ctx.storage.get_block_header_by_hash(real_hash).unwrap(),
            Some(block.header.clone())
        );
        assert_eq!(
            ctx.storage
                .get_latest_valid_ancestor(real_hash)
                .await
                .unwrap(),
            None
        );
        assert_eq!(
            ctx.storage
                .get_canonical_block_hash_sync(block.header.number)
                .unwrap(),
            canonical_before
        );
        assert!(ctx.storage.get_bad_blocks().await.unwrap().is_empty());
        assert_nothing_recorded_for(&ctx.storage, forged_hash).await;
        let response = new_payload_v4(&ctx, &real).await;
        assert_eq!(response["status"], "VALID", "{response:?}");
        assert_eq!(response["latestValidHash"], serde_json::json!(real_hash));
    }

    /// The header looked up with the claimed hash only stands for the block with that
    /// hash, and its error only surfaces when it is used.
    #[tokio::test]
    async fn claimed_header_lookup_is_used_only_for_the_claimed_hash() {
        let store = genesis_store().await;
        let block = Block::default();
        let genesis = store.get_block_header(0).unwrap().unwrap();
        let claimed = |lookup| ClaimedBlockHeader {
            claimed_hash: block.hash(),
            lookup,
        };
        let failed = || Some(Err(StoreError::Custom("lookup failed".to_string())));
        assert!(claimed(failed()).into_header(block.hash(), &store).is_err());
        assert_eq!(
            claimed(failed())
                .into_header(genesis.hash(), &store)
                .unwrap(),
            Some(genesis.clone())
        );
        assert_eq!(
            claimed(None).into_header(genesis.hash(), &store).unwrap(),
            Some(genesis)
        );
    }

    /// The header is looked up ahead, by the claimed hash, only for a payload large
    /// enough to be decoded on the payload pool.
    #[tokio::test]
    async fn claimed_header_is_looked_up_ahead_only_for_payloads_decoded_on_the_pool() {
        let store = genesis_store().await;
        let block = Block::default();
        let genesis = store.get_block_header(0).unwrap().unwrap();
        let mut payload = ExecutionPayload::from_block(block, None);
        payload.block_hash = genesis.hash();
        let build = |payload: ExecutionPayload| {
            let store = store.clone();
            async move {
                get_block_and_claimed_header_from_payload(
                    &payload,
                    Some(H256::zero()),
                    Some(compute_requests_hash(&[])),
                    None,
                    &store,
                )
                .await
                .expect("payload decodes")
                .1
            }
        };

        payload.transactions = encoded_transactions(MIN_TRANSACTIONS_FOR_PAYLOAD_POOL - 1);
        let claimed = build(payload.clone()).await;
        assert!(claimed.lookup.is_none());

        payload.transactions = encoded_transactions(MIN_TRANSACTIONS_FOR_PAYLOAD_POOL);
        let claimed = build(payload).await;
        assert_eq!(claimed.claimed_hash, genesis.hash());
        assert_eq!(claimed.lookup.unwrap().unwrap(), Some(genesis));
    }

    /// The key of the account [`amsterdam_store`] funds.
    fn funded_key() -> secp256k1::SecretKey {
        secp256k1::SecretKey::from_byte_array(&[0x11; 32]).unwrap()
    }

    /// A store on the Amsterdam `l1-bal.json` genesis with [`funded_key`]'s account funded,
    /// or, with `amsterdam` false, on the same genesis with Amsterdam never activated.
    async fn amsterdam_store(amsterdam: bool) -> Store {
        funded_store(|config| {
            if !amsterdam {
                config.amsterdam_time = None;
            }
        })
        .await
    }

    /// A store on the `l1-bal.json` genesis with [`funded_key`]'s account funded and its
    /// chain config changed by `configure`.
    async fn funded_store(configure: impl FnOnce(&mut ChainConfig)) -> Store {
        use ethrex_common::types::{Genesis, GenesisAccount};

        let public = secp256k1::PublicKey::from_secret_key(secp256k1::SECP256K1, &funded_key())
            .serialize_uncompressed();
        let funded = ethrex_common::Address::from_slice(
            &ethrex_common::utils::keccak(&public[1..]).as_bytes()[12..],
        );
        let mut genesis: Genesis =
            serde_json::from_str(include_str!("../../../../fixtures/genesis/l1-bal.json")).unwrap();
        genesis.alloc.insert(
            funded,
            GenesisAccount {
                code: Bytes::new(),
                storage: Default::default(),
                balance: U256::from(10u128.pow(24)),
                nonce: 0,
            },
        );
        configure(&mut genesis.config);
        let mut store = Store::new("new-payload-v5", EngineType::InMemory).unwrap();
        store.add_initial_state(genesis).await.unwrap();
        store
    }

    /// `count` signed value transfers from [`funded_key`]'s account, nonces from zero.
    fn signed_transfers(count: u64, chain_id: u64) -> Vec<ethrex_common::types::Transaction> {
        use ethrex_common::types::{EIP1559Transaction, TxKind};

        (0..count)
            .map(|nonce| {
                signed_by_funded_key(EIP1559Transaction {
                    chain_id,
                    nonce,
                    max_priority_fee_per_gas: U256::from(1_000_000_000u64),
                    max_fee_per_gas: U256::from(100_000_000_000u64),
                    gas_limit: 100_000,
                    to: TxKind::Call(ethrex_common::Address::repeat_byte(0x42)),
                    // No value, so the recipient is never created.
                    value: U256::zero(),
                    ..Default::default()
                })
            })
            .collect()
    }

    /// `tx` signed with [`funded_key`].
    fn signed_by_funded_key(
        tx: ethrex_common::types::EIP1559Transaction,
    ) -> ethrex_common::types::Transaction {
        use ethrex_common::types::Transaction;

        let mut tx = Transaction::EIP1559Transaction(tx);
        let (payload, _) = tx.signing_payload().unwrap().unwrap();
        let message = secp256k1::Message::from_digest(ethrex_common::utils::keccak(&payload).0);
        let (recovery_id, signature) = secp256k1::SECP256K1
            .sign_ecdsa_recoverable(&message, &funded_key())
            .serialize_compact();
        if let Transaction::EIP1559Transaction(inner) = &mut tx {
            inner.signature_r = U256::from_big_endian(&signature[..32]);
            inner.signature_s = U256::from_big_endian(&signature[32..]);
            inner.signature_y_parity = U256::from(u8::from(i32::from(recovery_id) != 0));
        }
        tx
    }

    /// An Amsterdam block holding `tx_count` transfers, built (not stored) on
    /// [`amsterdam_store`], with its `engine_newPayloadV5` parameters other than the payload.
    async fn amsterdam_block(tx_count: u64) -> (Block, BlockAccessList, Vec<EncodedRequests>) {
        let (block, bal, requests) = version_block(Version::V5, tx_count).await;
        (
            block,
            bal.expect("an Amsterdam build records its access list"),
            requests,
        )
    }

    /// A block for `version` holding `tx_count` transfers, built (not stored) on a
    /// [`GenesisFork::store`] for its genesis, with its access list and the execution requests the engine API
    /// carries.
    async fn version_block(
        version: Version,
        tx_count: u64,
    ) -> (Block, Option<BlockAccessList>, Vec<EncodedRequests>) {
        fork_block(version.genesis(), tx_count, H256::zero()).await
    }

    /// A block holding `tx_count` transfers and committing to `beacon_root`, built (not
    /// stored) on a [`GenesisFork::store`] for `fork`, with its access list and the
    /// execution requests the engine API carries.
    async fn fork_block(
        fork: GenesisFork,
        tx_count: u64,
        beacon_root: H256,
    ) -> (Block, Option<BlockAccessList>, Vec<EncodedRequests>) {
        block_with(
            fork,
            |chain_id| signed_transfers(tx_count, chain_id),
            beacon_root,
        )
        .await
    }

    /// [`fork_block`] holding the transactions `transactions` returns for the chain id.
    async fn block_with(
        fork: GenesisFork,
        transactions: impl FnOnce(u64) -> Vec<ethrex_common::types::Transaction>,
        beacon_root: H256,
    ) -> (Block, Option<BlockAccessList>, Vec<EncodedRequests>) {
        use ethrex_blockchain::payload::{BuildPayloadArgs, create_payload};
        use ethrex_common::types::{DEFAULT_BUILDER_GAS_CEIL, ELASTICITY_MULTIPLIER};

        let store = fork.store().await;
        let blockchain = Blockchain::for_test_harness(store.clone());
        let chain_id = store.get_chain_config().chain_id;
        let transactions = transactions(chain_id);
        let tx_count = transactions.len();
        for tx in transactions {
            blockchain.add_transaction_to_pool(tx).await.unwrap();
        }
        let genesis_header = store.get_block_header(0).unwrap().unwrap();
        let args = BuildPayloadArgs {
            parent: genesis_header.hash(),
            timestamp: genesis_header.timestamp + 12,
            fee_recipient: Default::default(),
            random: H256::zero(),
            withdrawals: Some(Vec::new()),
            beacon_root: Some(beacon_root),
            slot_number: matches!(fork, GenesisFork::Amsterdam).then_some(1),
            version: 5,
            elasticity_multiplier: ELASTICITY_MULTIPLIER,
            gas_ceil: DEFAULT_BUILDER_GAS_CEIL,
        };
        let template = create_payload(&args, &store, Bytes::new()).unwrap();
        let built = blockchain.build_payload(template).unwrap();
        assert_eq!(built.payload.body.transactions.len(), tx_count);
        // The engine API leaves out requests with no data, as `engine_getPayload` does.
        let requests = built
            .requests
            .into_iter()
            .filter(|requests| !requests.is_empty())
            .collect();
        (built.payload, built.block_access_list, requests)
    }

    /// An empty block on `fork`'s genesis, then a block of `tx_count` transfers on top of
    /// it, built on a store that executed the first; with the second's requests.
    async fn fork_block_on_a_child(
        fork: GenesisFork,
        tx_count: u64,
    ) -> (Block, Block, Vec<EncodedRequests>) {
        use ethrex_blockchain::payload::{BuildPayloadArgs, create_payload};
        use ethrex_common::types::{DEFAULT_BUILDER_GAS_CEIL, ELASTICITY_MULTIPLIER};

        let store = fork.store().await;
        let blockchain = Blockchain::for_test_harness(store.clone());
        let args = |parent: &BlockHeader, slot: u64| BuildPayloadArgs {
            parent: parent.hash(),
            timestamp: parent.timestamp + 12,
            fee_recipient: Default::default(),
            random: H256::zero(),
            withdrawals: Some(Vec::new()),
            beacon_root: Some(H256::zero()),
            slot_number: matches!(fork, GenesisFork::Amsterdam).then_some(slot),
            version: 5,
            elasticity_multiplier: ELASTICITY_MULTIPLIER,
            gas_ceil: DEFAULT_BUILDER_GAS_CEIL,
        };
        let genesis_header = store.get_block_header(0).unwrap().unwrap();
        let template = create_payload(&args(&genesis_header, 1), &store, Bytes::new()).unwrap();
        let first = blockchain.build_payload(template).unwrap().payload;
        blockchain.add_block(first.clone()).unwrap();

        let chain_id = store.get_chain_config().chain_id;
        for tx in signed_transfers(tx_count, chain_id) {
            blockchain.add_transaction_to_pool(tx).await.unwrap();
        }
        let template = create_payload(&args(&first.header, 2), &store, Bytes::new()).unwrap();
        let built = blockchain.build_payload(template).unwrap();
        assert_eq!(built.payload.body.transactions.len() as u64, tx_count);
        let requests = built
            .requests
            .into_iter()
            .filter(|requests| !requests.is_empty())
            .collect();
        (first, built.payload, requests)
    }

    /// An `engine_newPayloadV5` request body with `payload` and the other parameters of
    /// `block`, written compactly, and the byte range of each parameter in it.
    fn new_payload_v5_body(
        payload: &Value,
        requests: &[EncodedRequests],
    ) -> (String, Vec<Range<usize>>) {
        new_payload_v5_body_from_text(&serde_json::to_string(payload).unwrap(), requests)
    }

    /// [`new_payload_v5_body`] with the payload given as JSON text and written as is, so a
    /// member the text has twice is sent twice, which a `Value` can't hold.
    fn new_payload_v5_body_from_text(
        payload: &str,
        requests: &[EncodedRequests],
    ) -> (String, Vec<Range<usize>>) {
        let params = [
            payload.to_string(),
            serde_json::to_string(&Vec::<H256>::new()).unwrap(),
            serde_json::to_string(&H256::zero()).unwrap(),
            serde_json::to_string(requests).unwrap(),
        ];
        let mut body =
            String::from(r#"{"jsonrpc":"2.0","id":7,"method":"engine_newPayloadV5","params":["#);
        let mut ranges = Vec::new();
        for (index, param) in params.iter().enumerate() {
            if index > 0 {
                body.push(',');
            }
            let start = body.len();
            body.push_str(param);
            ranges.push(start..body.len());
        }
        body.push_str("]}");
        (body, ranges)
    }

    /// The Auth-RPC response to `body` on a fresh store, through the fast path when
    /// `fast` (the request body's budget permit is there to keep) or the standard handler,
    /// and the hashes of the bad blocks it recorded, rebuilt from the payload it kept.
    async fn auth_response(body: &str, amsterdam: bool, fast: bool) -> (Vec<u8>, Vec<H256>) {
        let ctx = default_context_with_storage(amsterdam_store(amsterdam).await).await;
        let permit = fast.then(|| {
            let budget = Arc::new(tokio::sync::Semaphore::new(1));
            crate::rpc::BodyBudgetPermit::holding(budget.try_acquire_owned().unwrap())
        });
        let response = crate::rpc::handle_authrpc_request(
            axum::extract::State(RpcApiContext::clone(&ctx)),
            body.to_string(),
            permit,
            Some(std::time::Instant::now()),
        )
        .await
        .unwrap();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap()
            .to_vec();
        let bad_blocks = ctx.storage.get_bad_blocks().await.unwrap();
        (bytes, bad_blocks.iter().map(Block::hash).collect())
    }

    /// The response to `payload` from the standard handler, after checking the fast path
    /// answers with exactly the same bytes, records the same bad blocks, and takes the
    /// request when `well_formed`.
    async fn v5_parity(
        payload: &Value,
        requests: &[EncodedRequests],
        amsterdam: bool,
        well_formed: bool,
    ) -> Value {
        let (body, ranges) = new_payload_v5_body(payload, requests);
        let chain_config = amsterdam_store(amsterdam).await.get_chain_config();
        assert_eq!(
            well_formed_new_payload_v5(&body, &ranges, &Arc::default(), &chain_config).is_some(),
            well_formed,
            "{payload}"
        );
        let (standard, standard_bad_blocks) = auth_response(&body, amsterdam, false).await;
        let (fast, fast_bad_blocks) = auth_response(&body, amsterdam, true).await;
        assert_eq!(
            String::from_utf8_lossy(&standard),
            String::from_utf8_lossy(&fast)
        );
        assert_eq!(standard_bad_blocks, fast_bad_blocks);
        serde_json::from_slice(&standard).unwrap()
    }

    /// A block whose transaction offers 2^64 wei per gas is executed by every
    /// `engine_newPayload` version, from the fast path and from the standard handler.
    #[tokio::test]
    async fn new_payload_executes_a_transaction_with_fees_above_u64() {
        use ethrex_common::types::{EIP1559Transaction, TxKind};

        let two_pow_64 = U256::from(u64::MAX) + 1;
        for version in [Version::V3, Version::V4, Version::V5] {
            let wide_fee_tx = |chain_id| {
                vec![signed_by_funded_key(EIP1559Transaction {
                    chain_id,
                    max_priority_fee_per_gas: two_pow_64,
                    max_fee_per_gas: two_pow_64,
                    gas_limit: 50_000,
                    to: TxKind::Call(ethrex_common::Address::repeat_byte(0x42)),
                    ..Default::default()
                })]
            };
            let (block, bal, requests) =
                block_with(version.genesis(), wide_fee_tx, H256::zero()).await;
            let payload = serde_json::json!(ExecutionPayload::from_block(block.clone(), bal));
            let params = version.params(payload, &requests);
            let response = fast_slow_parity(version, "fees of 2^64", params).await;
            assert_valid(&response, &block);
        }
    }

    /// The `engine_newPayloadV5` fast path answers every request with the standard
    /// handler's exact bytes: a valid block it executes, a block access list missing,
    /// null, not hex, empty or not RLP, a list other than the one the header commits to,
    /// a pre-Amsterdam timestamp, a header without the list hash, and transactions that
    /// are not hex or not RLP.
    #[tokio::test]
    async fn new_payload_v5_fast_path_matches_the_standard_handler() {
        let tx_count = MIN_TRANSACTIONS_FOR_PAYLOAD_POOL as u64 + 8;
        let (block, bal, requests) = amsterdam_block(tx_count).await;
        let valid = serde_json::json!(ExecutionPayload::from_block(block.clone(), Some(bal)));
        let with = |field: &str, value: Value| {
            let mut payload = valid.clone();
            payload[field] = value;
            payload
        };
        let error_message = |response: &Value| response["error"]["message"].clone();

        let response = v5_parity(&valid, &requests, true, true).await;
        assert_valid(&response, &block);

        let mut missing = valid.clone();
        missing.as_object_mut().unwrap().remove("blockAccessList");
        let response = v5_parity(&missing, &requests, true, false).await;
        assert_eq!(response["error"]["code"], -32602, "{response}");

        let response = v5_parity(
            &with("blockAccessList", Value::Null),
            &requests,
            true,
            false,
        )
        .await;
        assert_eq!(response["error"]["code"], -32602, "{response}");

        let response = v5_parity(
            &with("blockAccessList", "0xzz".into()),
            &requests,
            true,
            false,
        )
        .await;
        assert_eq!(response["error"]["code"], -32602, "{response}");

        for undecodable in ["0x", "0x01", "0x0x01"] {
            let response = v5_parity(
                &with("blockAccessList", undecodable.into()),
                &requests,
                true,
                false,
            )
            .await;
            if undecodable == "0x0x01" {
                assert_eq!(response["error"]["code"], -32602, "{response}");
            } else {
                assert_eq!(response["result"]["status"], "INVALID", "{response}");
                assert!(
                    response["result"]["validationError"]
                        .as_str()
                        .unwrap()
                        .starts_with("Failed to RLP decode BAL"),
                    "{response}"
                );
            }
        }

        let other_list = format!(
            "0x{}",
            hex::encode(BlockAccessList::default().encode_to_vec())
        );
        let response = v5_parity(
            &with("blockAccessList", other_list.into()),
            &requests,
            true,
            true,
        )
        .await;
        assert_eq!(response["result"]["status"], "INVALID", "{response}");
        assert!(
            response["result"]["validationError"]
                .as_str()
                .unwrap()
                .starts_with("Invalid block hash"),
            "{response}"
        );

        let response = v5_parity(&valid, &requests, false, true).await;
        assert_eq!(response["error"]["code"], -38005, "{response}");

        let mut header = block.header.clone();
        header.block_access_list_hash = None;
        let without_hash = header.compute_block_hash(&NativeCrypto);
        let response = v5_parity(
            &with("blockHash", serde_json::json!(without_hash)),
            &requests,
            true,
            true,
        )
        .await;
        assert_eq!(response["error"]["code"], -32602, "{response}");
        assert!(
            error_message(&response)
                .as_str()
                .unwrap()
                .contains("missing block_access_list_hash field"),
            "{response}"
        );

        let mut transactions = valid["transactions"].clone();
        transactions[0] = "0xzz".into();
        let response = v5_parity(&with("transactions", transactions), &requests, true, false).await;
        assert_eq!(response["error"]["code"], -32602, "{response}");

        let mut transactions = valid["transactions"].clone();
        transactions[0] = "0x01ff".into();
        let response = v5_parity(&with("transactions", transactions), &requests, true, true).await;
        assert_eq!(response["result"]["status"], "INVALID", "{response}");
    }

    /// A small valid block, decoded on the calling thread with no header lookup ahead,
    /// gets the same answer from both paths too.
    #[tokio::test]
    async fn new_payload_v5_fast_path_matches_for_a_block_decoded_inline() {
        let (block, bal, requests) = amsterdam_block(2).await;
        let valid = serde_json::json!(ExecutionPayload::from_block(block.clone(), Some(bal)));
        let response = v5_parity(&valid, &requests, true, true).await;
        assert_valid(&response, &block);
    }

    /// Stores the header of a block like `block` whose state is missing, as a block
    /// received before its state is available is, and returns a payload for a child of it
    /// with `block`'s other fields, no transactions, and `block_access_list`.
    ///
    /// `newPayload` cannot execute the child before its parent's state exists, so it
    /// stashes the child instead. The stash is written on a task of its own, which on a
    /// test's single-threaded runtime runs only once the test yields: polled once, the
    /// request stops there, before it starts or joins an execution.
    async fn child_of_a_parent_without_state(
        store: &Store,
        block: &Block,
        block_access_list: Option<BlockAccessList>,
    ) -> ExecutionPayload {
        let mut parent = block.header.clone();
        parent.state_root = H256::repeat_byte(0x5a);
        parent.hash = Default::default();
        let parent_hash = parent.hash();
        store
            .add_block_header(parent_hash, parent.clone())
            .await
            .expect("store the parent's header");
        let block_access_list_hash = block_access_list
            .as_ref()
            .map(|list| ethrex_common::utils::keccak(list.encode_to_vec()));
        let mut child = ExecutionPayload::from_block(block.clone(), block_access_list);
        child.parent_hash = parent_hash;
        child.block_number = parent.number + 1;
        child.timestamp = parent.timestamp + 12;
        child.transactions = Vec::new();
        child.block_hash = get_block_from_payload(
            &child,
            Some(H256::zero()),
            Some(compute_requests_hash(&[])),
            block_access_list_hash,
        )
        .expect("the child decodes")
        .hash();
        child
    }

    /// A JSON-RPC request body for `method` with `params` written compactly, and the byte
    /// range of each parameter in it.
    fn request_with_ranges(method: &str, params: &[Value]) -> (String, Vec<Range<usize>>) {
        let texts: Vec<String> = params
            .iter()
            .map(|param| serde_json::to_string(param).unwrap())
            .collect();
        request_text_with_ranges(method, &texts)
    }

    /// [`request_with_ranges`] with each parameter given as JSON text.
    fn request_text_with_ranges(method: &str, params: &[String]) -> (String, Vec<Range<usize>>) {
        let mut body = format!(r#"{{"jsonrpc":"2.0","id":7,"method":"{method}","params":["#);
        let mut ranges = Vec::new();
        for (index, param) in params.iter().enumerate() {
            if index > 0 {
                body.push(',');
            }
            let start = body.len();
            body.push_str(param);
            ranges.push(start..body.len());
        }
        body.push_str("]}");
        (body, ranges)
    }

    /// The permit an Auth-RPC request body holds against the in-flight body budget.
    fn body_permit() -> tokio::sync::OwnedSemaphorePermit {
        Arc::new(tokio::sync::Semaphore::new(1))
            .try_acquire_owned()
            .unwrap()
    }

    /// Polls `new_payload`, a request for a [`child_of_a_parent_without_state`], until it
    /// stops at the stash, and checks that it still counts as receiving `block_hash` there,
    /// so that a forkchoice update for the block waits for it. Returns what the request
    /// and then the update answer once the stash is written.
    async fn receiving_until_stashed<T>(
        context: &RpcApiContext,
        block_hash: H256,
        new_payload: impl std::future::Future<Output = Result<T, RpcErr>>,
    ) -> (T, PayloadValidationStatus) {
        use crate::types::fork_choice::ForkChoiceState;

        let in_flight = context.block_worker_channel.in_flight();
        let mut new_payload = std::pin::pin!(tokio::task::unconstrained(new_payload));
        assert!(
            futures::poll!(new_payload.as_mut()).is_pending(),
            "newPayload must stop at the stash"
        );
        assert!(
            in_flight.is_receiving(block_hash),
            "newPayload must count as receiving its block until the stash is written"
        );
        assert!(
            in_flight.get(block_hash).is_none(),
            "a stashed block does not execute"
        );

        let state = ForkChoiceState {
            head_block_hash: block_hash,
            safe_block_hash: H256::zero(),
            finalized_block_hash: H256::zero(),
        };
        let mut update = std::pin::pin!(tokio::task::unconstrained(
            crate::engine::fork_choice::handle_forkchoice_with_wait_timeout(
                &state,
                context.clone(),
                4,
                false,
                std::time::Duration::from_secs(60),
            )
        ));
        assert!(
            futures::poll!(update.as_mut()).is_pending(),
            "a forkchoice update for the block must wait for its newPayload"
        );
        assert_eq!(in_flight.receiving_waiter_count(block_hash), 1);

        let (new_payload, update) =
            tokio::time::timeout(std::time::Duration::from_secs(30), async {
                tokio::join!(new_payload, update)
            })
            .await
            .expect("newPayload and the update must answer once the stash is written");
        assert!(!in_flight.is_receiving(block_hash));
        let (_, response) = update.expect("forkchoiceUpdated returns a response");
        (
            new_payload.expect("newPayload returns a response"),
            response.payload_status.status,
        )
    }

    #[tokio::test]
    async fn raw_new_payload_v4_counts_as_receiving_its_block_until_the_block_is_stashed() {
        let (block, store) = prague_block_and_store().await;
        let child = child_of_a_parent_without_state(&store, &block, None).await;
        let ctx = default_context_with_storage(store).await;
        let (body, ranges) = request_with_ranges(
            "engine_newPayloadV4",
            &[
                serde_json::json!(child),
                serde_json::json!(Vec::<H256>::new()),
                serde_json::json!(H256::zero()),
                serde_json::json!(Vec::<EncodedRequests>::new()),
            ],
        );

        let (response, update_status) = receiving_until_stashed(
            &ctx,
            child.block_hash,
            handle_new_payload_v3_v4_raw_json(
                &RpcRequestId::Number(7),
                true,
                body,
                Some(ranges),
                body_permit(),
                ctx.clone(),
                None,
            ),
        )
        .await;

        let response: Value = serde_json::from_slice(&response).unwrap();
        assert_eq!(response["result"]["status"], "ACCEPTED", "{response}");
        assert_eq!(update_status, PayloadValidationStatus::Syncing);
    }

    #[tokio::test]
    async fn raw_new_payload_v5_counts_as_receiving_its_block_until_the_block_is_stashed() {
        let (block, _, _) = amsterdam_block(0).await;
        let store = amsterdam_store(true).await;
        let child =
            child_of_a_parent_without_state(&store, &block, Some(BlockAccessList::default())).await;
        let ctx = default_context_with_storage(store).await;
        let (body, ranges) = request_with_ranges(
            "engine_newPayloadV5",
            &[
                serde_json::json!(child),
                serde_json::json!(Vec::<H256>::new()),
                serde_json::json!(H256::zero()),
                serde_json::json!(Vec::<EncodedRequests>::new()),
            ],
        );
        let chain_config = ctx.storage.get_chain_config();
        assert!(
            matches!(
                well_formed_new_payload_v5(&body, &ranges, &Arc::default(), &chain_config),
                Some(Ok(_))
            ),
            "the request must take the fast path"
        );

        let (output, update_status) = receiving_until_stashed(
            &ctx,
            child.block_hash,
            handle_new_payload_v5_raw_json(body, Some(ranges), body_permit(), 0, ctx.clone(), None),
        )
        .await;

        let status: Value = match output {
            RpcOutput::Value(value) => value,
            RpcOutput::Raw(bytes) => serde_json::from_slice(&bytes).unwrap(),
        };
        assert_eq!(status["status"], "ACCEPTED", "{status}");
        assert_eq!(update_status, PayloadValidationStatus::Syncing);
    }

    #[tokio::test]
    async fn new_payload_v4_counts_as_receiving_its_block_until_the_block_is_stashed() {
        let (block, store) = prague_block_and_store().await;
        let child = child_of_a_parent_without_state(&store, &block, None).await;
        let block_hash = child.block_hash;
        let ctx = default_context_with_storage(store).await;
        let request = NewPayloadV4Request {
            payload: child,
            expected_blob_versioned_hashes: Vec::new(),
            parent_beacon_block_root: H256::zero(),
            execution_requests: Vec::new(),
        };

        let (status, update_status) =
            receiving_until_stashed(&ctx, block_hash, request.handle(ctx.clone())).await;

        assert_eq!(status["status"], "ACCEPTED", "{status}");
        assert_eq!(update_status, PayloadValidationStatus::Syncing);
    }

    #[tokio::test]
    async fn a_cancelled_new_payload_counts_as_receiving_its_block_until_the_stash_is_written() {
        use crate::types::fork_choice::ForkChoiceState;

        let (block, store) = prague_block_and_store().await;
        let child = child_of_a_parent_without_state(&store, &block, None).await;
        let block_hash = child.block_hash;
        let ctx = default_context_with_storage(store).await;
        let in_flight = ctx.block_worker_channel.in_flight();
        let request = NewPayloadV4Request {
            payload: child,
            expected_blob_versioned_hashes: Vec::new(),
            parent_beacon_block_root: H256::zero(),
            execution_requests: Vec::new(),
        };
        let mut new_payload = Box::pin(tokio::task::unconstrained(request.handle(ctx.clone())));
        assert!(
            futures::poll!(new_payload.as_mut()).is_pending(),
            "newPayload must stop at the stash"
        );

        // The consensus client that sent the request went away.
        drop(new_payload);

        assert!(
            in_flight.is_receiving(block_hash),
            "a cancelled request must count as receiving its block until the stash is written"
        );
        assert_eq!(
            ctx.storage.get_block_header_by_hash(block_hash).unwrap(),
            None,
            "the stash is not written yet"
        );
        let state = ForkChoiceState {
            head_block_hash: block_hash,
            safe_block_hash: H256::zero(),
            finalized_block_hash: H256::zero(),
        };
        let mut update = std::pin::pin!(tokio::task::unconstrained(
            crate::engine::fork_choice::handle_forkchoice_with_wait_timeout(
                &state,
                ctx.clone(),
                4,
                false,
                std::time::Duration::from_secs(60),
            )
        ));
        assert!(
            futures::poll!(update.as_mut()).is_pending(),
            "a forkchoice update for the block must wait for the stash"
        );
        assert_eq!(in_flight.receiving_waiter_count(block_hash), 1);

        let (_, response) = tokio::time::timeout(std::time::Duration::from_secs(30), update)
            .await
            .expect("the update must answer once the stash is written")
            .expect("forkchoiceUpdated returns a response");

        assert!(!in_flight.is_receiving(block_hash));
        assert!(
            ctx.storage
                .get_block_header_by_hash(block_hash)
                .unwrap()
                .is_some(),
            "the update must answer only after the stash is written"
        );
        assert_eq!(
            response.payload_status.status,
            PayloadValidationStatus::Syncing
        );
    }

    /// The version a forkchoice update waiting on the requests receiving `hash` saw last.
    /// It changes whenever those updates are woken.
    fn receiving_version(context: &RpcApiContext, hash: H256) -> u64 {
        match context.block_worker_channel.in_flight().observe(hash) {
            crate::engine::in_flight::InFlightState::Receiving { seen_version, .. } => seen_version,
            _ => panic!("{hash:#x} is not being received"),
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_cancelled_new_payload_counts_as_receiving_its_block_until_it_is_recorded_invalid() {
        use crate::types::fork_choice::ForkChoiceState;
        use std::time::Duration;
        use tokio::{
            runtime::Handle,
            task::unconstrained,
            time::{Instant, timeout},
        };

        let (block, store) = prague_block_and_store().await;
        let ctx = default_context_with_storage(store).await;
        let in_flight = ctx.block_worker_channel.in_flight();
        let latest_valid = block.header.parent_hash;
        let invalid_parent = H256::repeat_byte(0x13);
        ctx.storage
            .set_latest_valid_ancestor(invalid_parent, latest_valid)
            .await
            .expect("record the parent as invalid");
        let mut child = ExecutionPayload::from_block(block, None);
        child.parent_hash = invalid_parent;
        child.transactions = Vec::new();
        child.block_hash = get_block_from_payload(
            &child,
            Some(H256::zero()),
            Some(compute_requests_hash(&[])),
            None,
        )
        .expect("the child decodes")
        .hash();
        let child_hash = child.block_hash;
        // A duplicate of the child's newPayload is slow to decode the payload.
        let slow_duplicate = in_flight.begin_receiving(child_hash);
        let state = ForkChoiceState {
            head_block_hash: child_hash,
            safe_block_hash: H256::zero(),
            finalized_block_hash: H256::zero(),
        };
        let mut update = std::pin::pin!(unconstrained(
            crate::engine::fork_choice::handle_forkchoice_with_wait_timeout(
                &state,
                ctx.clone(),
                4,
                false,
                Duration::from_secs(60),
            )
        ));
        // The paused clock moves only while the runtime is idle and no blocking-pool task
        // runs, so by then the update has read the store and waits on the requests
        // receiving the child alone.
        let a_while = Duration::from_millis(100);
        let started = Instant::now();
        assert!(
            timeout(a_while, update.as_mut()).await.is_err(),
            "the update must wait while the child's newPayload is received"
        );

        // The request reads the store on the blocking pool, finds the parent invalid and
        // spawns the task that records the child as invalid. That task cannot run before
        // the test yields to the runtime.
        let request = NewPayloadV4Request {
            payload: child,
            expected_blob_versioned_hashes: Vec::new(),
            parent_beacon_block_root: H256::zero(),
            execution_requests: Vec::new(),
        };
        let tasks = Handle::current().metrics().num_alive_tasks();
        let mut new_payload = Box::pin(unconstrained(request.handle(ctx.clone())));
        let polling = std::time::Instant::now();
        while Handle::current().metrics().num_alive_tasks() == tasks {
            assert!(
                futures::poll!(new_payload.as_mut()).is_pending(),
                "newPayload must wait for the record of the child as invalid"
            );
            assert!(
                polling.elapsed() < Duration::from_secs(5),
                "newPayload must record the child as invalid on a task of its own"
            );
            std::thread::yield_now();
        }
        let version = receiving_version(&ctx, child_hash);

        // The consensus client that sent the request went away before the record was written.
        drop(new_payload);

        assert_eq!(
            receiving_version(&ctx, child_hash),
            version,
            "a cancelled request must not wake the update before the record is written"
        );
        assert!(
            futures::poll!(update.as_mut()).is_pending(),
            "the update must wait for the record"
        );
        let (_, response) = timeout(a_while, update)
            .await
            .expect("the update must answer once the record is written")
            .expect("forkchoiceUpdated returns a response");

        assert_eq!(
            started.elapsed(),
            a_while,
            "the update must not wait for the slow duplicate"
        );
        assert_eq!(
            response.payload_status.status,
            PayloadValidationStatus::Invalid
        );
        assert_eq!(
            response.payload_status.latest_valid_hash,
            Some(latest_valid)
        );
        assert_eq!(
            ctx.storage
                .get_latest_valid_ancestor(child_hash)
                .await
                .unwrap(),
            Some(latest_valid)
        );
        assert!(
            in_flight.is_receiving(child_hash),
            "the duplicate is still being received"
        );
        drop(slow_duplicate);
    }

    #[test]
    fn peek_payload_block_hash_reads_only_the_claimed_hash() {
        let block_hash = H256::repeat_byte(0x33);
        // Members a full parse would reject: neither the transactions nor the block
        // access list are decoded.
        let params = Some(vec![
            serde_json::value::to_raw_value(&serde_json::json!({
                "parentHash": "not a hash",
                "blockHash": block_hash,
                "transactions": ["0xzz"],
                "blockAccessList": "0x0x",
                "unknownMember": [1, 2, 3],
            }))
            .unwrap(),
        ]);
        assert_eq!(peek_payload_block_hash(&params), Some(block_hash));

        let without_prefix = Some(vec![
            serde_json::value::to_raw_value(&serde_json::json!({
                "blockHash": "33".repeat(32),
            }))
            .unwrap(),
        ]);
        assert_eq!(peek_payload_block_hash(&without_prefix), None);

        let without_hash = Some(vec![
            serde_json::value::to_raw_value(&serde_json::json!({"transactions": []})).unwrap(),
        ]);
        assert_eq!(peek_payload_block_hash(&without_hash), None);
        assert_eq!(peek_payload_block_hash(&Some(Vec::new())), None);
        assert_eq!(peek_payload_block_hash(&None), None);
    }

    #[tokio::test]
    async fn new_payload_with_witness_v5_counts_as_receiving_its_block_until_the_block_is_stashed()
    {
        let (block, _, _) = amsterdam_block(0).await;
        let store = amsterdam_store(true).await;
        let child =
            child_of_a_parent_without_state(&store, &block, Some(BlockAccessList::default())).await;
        let ctx = default_context_with_storage(store).await;
        let request = RpcRequest::new(
            "engine_newPayloadWithWitnessV5",
            Some(vec![
                serde_json::json!(child),
                serde_json::json!(Vec::<H256>::new()),
                serde_json::json!(H256::zero()),
                serde_json::json!(Vec::<EncodedRequests>::new()),
            ]),
        );

        let (status, update_status) = receiving_until_stashed(
            &ctx,
            child.block_hash,
            crate::rpc::map_authrpc_requests(&request, ctx.clone()),
        )
        .await;

        assert_eq!(status["status"], "ACCEPTED", "{status}");
        assert_eq!(update_status, PayloadValidationStatus::Syncing);
    }

    /// A block access list written with JSON escapes is the same list, and the raw-body path
    /// reads it like any other. Before Amsterdam it answers -38005 before it decodes the
    /// list, which here is no RLP list: a path that decoded it first would leave the request
    /// to the standard handler. On Amsterdam it takes the request, which counts as receiving
    /// its block.
    #[tokio::test]
    async fn raw_new_payload_v5_reads_an_escaped_block_access_list() {
        let escaped_request = |payload: &Value| {
            let text = serde_json::to_string(payload).unwrap();
            let escaped = text.replacen(
                r#""blockAccessList":"0x"#,
                r#""blockAccessList":"\u0030x"#,
                1,
            );
            assert_ne!(escaped, text, "the block access list must be escaped");
            request_text_with_ranges(
                "engine_newPayloadV5",
                &[
                    escaped,
                    "[]".to_string(),
                    serde_json::to_string(&H256::zero()).unwrap(),
                    "[]".to_string(),
                ],
            )
        };

        let mut before_amsterdam = serde_json::json!(ExecutionPayload {
            timestamp: 12,
            ..v5_payload()
        });
        // "0x01" is no RLP list.
        before_amsterdam["blockAccessList"] = "0x01".into();
        let (body, ranges) = escaped_request(&before_amsterdam);
        let osaka = amsterdam_store(false).await.get_chain_config();
        assert!(matches!(
            well_formed_new_payload_v5(&body, &ranges, &Arc::default(), &osaka),
            Some(Err(RpcErr::UnsupportedFork(_)))
        ));
        let (standard, _) = auth_response(&body, false, false).await;
        let (fast, _) = auth_response(&body, false, true).await;
        assert_eq!(standard, fast);
        let response: Value = serde_json::from_slice(&fast).unwrap();
        assert_eq!(response["error"]["code"], -38005, "{response}");

        let (block, _, _) = amsterdam_block(0).await;
        let store = amsterdam_store(true).await;
        let child =
            child_of_a_parent_without_state(&store, &block, Some(BlockAccessList::default())).await;
        let ctx = default_context_with_storage(store).await;
        let (body, ranges) = escaped_request(&serde_json::json!(child));
        let chain_config = ctx.storage.get_chain_config();
        assert!(
            matches!(
                well_formed_new_payload_v5(&body, &ranges, &Arc::default(), &chain_config),
                Some(Ok(_))
            ),
            "the request must take the fast path"
        );

        let (output, update_status) = receiving_until_stashed(
            &ctx,
            child.block_hash,
            handle_new_payload_v5_raw_json(body, Some(ranges), body_permit(), 0, ctx.clone(), None),
        )
        .await;

        let status: Value = match output {
            RpcOutput::Value(value) => value,
            RpcOutput::Raw(bytes) => serde_json::from_slice(&bytes).unwrap(),
        };
        assert_eq!(status["status"], "ACCEPTED", "{status}");
        assert_eq!(update_status, PayloadValidationStatus::Syncing);
    }

    /// Leaves `block_hash` with a duplicate request still receiving it after an execution
    /// of it ended, so a forkchoice update finds nothing to wait for, and returns the
    /// duplicate. Only a new request that starts receiving the block changes that.
    fn ended_execution_with_a_duplicate_receiving(
        context: &RpcApiContext,
        block_hash: H256,
    ) -> ReceivingGuard {
        let in_flight = context.block_worker_channel.in_flight();
        let duplicate = in_flight.begin_receiving(block_hash);
        let joined: Result<Role<()>, RpcErr> = in_flight.join_or_start(block_hash, || Ok(()));
        let Ok(Role::Leader { completion, .. }) = joined else {
            panic!("nothing else may be executing {block_hash:#x}");
        };
        completion.publish(Ok(PayloadStatus::valid_with_hash(block_hash)));
        assert!(matches!(
            in_flight.observe(block_hash),
            in_flight::InFlightState::Idle
        ));
        duplicate
    }

    /// `engine_newPayloadV5` params whose payload has a readable `blockHash` and nothing
    /// else, so parsing the request fails.
    fn unparsable_new_payload_v5_params(block_hash: H256) -> Vec<Value> {
        vec![
            serde_json::json!({ "blockHash": block_hash }),
            serde_json::json!(Vec::<H256>::new()),
            serde_json::json!(H256::zero()),
            serde_json::json!(Vec::<EncodedRequests>::new()),
        ]
    }

    /// A V5 request is registered as receiving its block before it is parsed, which a
    /// request whose parse fails shows: its registration marks the block as received again
    /// even though nothing after the parse runs.
    #[tokio::test]
    async fn new_payload_v5_requests_are_registered_before_they_are_parsed() {
        let ctx = default_context_with_storage(amsterdam_store(true).await).await;
        let in_flight = ctx.block_worker_channel.in_flight();
        for (index, method) in ["engine_newPayloadV5", "engine_newPayloadWithWitnessV5"]
            .into_iter()
            .enumerate()
        {
            let block_hash = H256::repeat_byte(0x60 + index as u8);
            let _duplicate = ended_execution_with_a_duplicate_receiving(&ctx, block_hash);
            let request =
                RpcRequest::new(method, Some(unparsable_new_payload_v5_params(block_hash)));

            let answer = crate::rpc::map_authrpc_requests(&request, ctx.clone()).await;

            assert!(
                matches!(answer, Err(RpcErr::WrongParam(_))),
                "{method}: {answer:?}"
            );
            assert!(
                matches!(
                    in_flight.observe(block_hash),
                    in_flight::InFlightState::Receiving { .. }
                ),
                "{method} must register the request before parsing it"
            );
        }

        // A request the raw-body fast path leaves to the standard handler.
        let block_hash = H256::repeat_byte(0x6f);
        let _duplicate = ended_execution_with_a_duplicate_receiving(&ctx, block_hash);
        let (body, ranges) = request_with_ranges(
            "engine_newPayloadV5",
            &unparsable_new_payload_v5_params(block_hash),
        );
        let chain_config = ctx.storage.get_chain_config();
        assert!(
            well_formed_new_payload_v5(&body, &ranges, &Arc::default(), &chain_config).is_none()
        );

        let answer =
            handle_new_payload_v5_raw_json(body, Some(ranges), body_permit(), 0, ctx.clone(), None)
                .await;

        assert!(matches!(answer, Err(RpcErr::WrongParam(_))));
        assert!(
            matches!(
                in_flight.observe(block_hash),
                in_flight::InFlightState::Receiving { .. }
            ),
            "the standard handler must register the request before parsing it"
        );
    }

    async fn read_http_json(response: axum::response::Response) -> Value {
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        serde_json::from_slice(&bytes).unwrap()
    }

    fn make_v3_v4_test_payload(block: &Block) -> Value {
        serde_json::json!(ExecutionPayload::from_block(block.clone(), None))
    }

    async fn prague_test_store_and_block(tx_count: usize) -> (Store, Block) {
        use ethrex_common::types::{Genesis, Withdrawal};
        let mut genesis = Genesis::default();
        genesis.config.shanghai_time = Some(0);
        genesis.config.cancun_time = Some(0);
        genesis.config.prague_time = Some(0);
        genesis.config.amsterdam_time = Some(100_000);
        let mut store = Store::new("", EngineType::InMemory).unwrap();
        store.add_initial_state(genesis).await.unwrap();
        let genesis_header = store.get_block_header(0).unwrap().unwrap();
        let withdrawals: Vec<Withdrawal> = (0..4u64)
            .map(|i| Withdrawal {
                index: i,
                validator_index: 500 + i,
                address: ethrex_common::Address::from_low_u64_be(i + 1),
                amount: 1_000_000_000,
            })
            .collect();
        let transactions: Vec<ethrex_common::types::Transaction> = (0..tx_count)
            .map(|i| {
                ethrex_common::types::Transaction::EIP1559Transaction(
                    ethrex_common::types::EIP1559Transaction {
                        chain_id: 1,
                        nonce: i as u64,
                        max_priority_fee_per_gas: U256::from(1u64),
                        max_fee_per_gas: U256::from(10u64),
                        gas_limit: 21_000,
                        ..Default::default()
                    },
                )
            })
            .collect();
        let transactions_root =
            ethrex_common::types::compute_transactions_root(&transactions, &NativeCrypto);
        let withdrawals_root =
            ethrex_common::types::compute_withdrawals_root(&withdrawals, &NativeCrypto);
        let header = BlockHeader {
            parent_hash: genesis_header.hash(),
            ommers_hash: *ethrex_common::constants::DEFAULT_OMMERS_HASH,
            number: 1,
            timestamp: 12,
            gas_limit: 30_000_000,
            base_fee_per_gas: Some(1),
            transactions_root,
            withdrawals_root: Some(withdrawals_root),
            blob_gas_used: Some(0),
            excess_blob_gas: Some(0),
            parent_beacon_block_root: Some(H256::zero()),
            requests_hash: Some(compute_requests_hash(&[])),
            ..Default::default()
        };
        let block = Block::new(
            header,
            BlockBody {
                transactions,
                ommers: vec![],
                withdrawals: Some(withdrawals),
            },
        );
        (store, block)
    }

    /// Single-pass streaming parsing for `engine_newPayloadV3` and `engine_newPayloadV4`:
    /// - `method` before `params` takes the single-pass fast path (`single_pass_new_payload_hits`)
    /// - `params` before `method` takes the 2-pass fallback with identical response
    /// - escaped `"method"` string still takes the single-pass fast path
    /// - `PayloadBackup::RawRpcBody::rebuild_block` reconstructs the exact same block
    /// - every malformed-params / bad-JSON / BadHex / BadRlp case preserves exact JSON-RPC
    ///   error codes, messages, and request `id` compared to the non-streaming path.
    #[tokio::test]
    async fn single_pass_streaming_new_payload_v3_v4_fast_path_fallback_and_error_parity() {
        let counters = Arc::new(crate::rpc::StreamingParseCounters::default());
        crate::rpc::STREAMING_PARSE_COUNTERS
            .scope(Arc::clone(&counters), async move {
                let single_pass_hits = || {
                    counters
                        .single_pass_hits
                        .load(std::sync::atomic::Ordering::Relaxed)
                };
                let fallback_retries = || {
                    counters
                        .fallback_retries
                        .load(std::sync::atomic::Ordering::Relaxed)
                };

                let (store, block) = prague_test_store_and_block(40).await;
                let ctx = default_context_with_storage(store).await;
                let payload_json = make_v3_v4_test_payload(&block);
                let payload_str = serde_json::to_string(&payload_json).unwrap();
                let beacon_str = serde_json::to_string(&H256::zero()).unwrap();

                let call_authrpc = |body: String, with_permit: bool| {
                    let ctx = ctx.clone();
                    async move {
                        let permit = with_permit
                            .then(|| crate::rpc::BodyBudgetPermit::holding(body_permit()));
                        let resp = crate::rpc::handle_authrpc_request(
                            axum::extract::State(ctx),
                            body,
                            permit,
                            None,
                        )
                        .await
                        .unwrap();
                        read_http_json(resp).await
                    }
                };

                // 1. V4 method-before-params -> single-pass fast path hit!
                let v4_method_first = format!(
                    r#"{{"jsonrpc":"2.0","id":42,"method":"engine_newPayloadV4","params":[{payload_str},[],{beacon_str},[]]}}"#
                );
                let hits_before = single_pass_hits();
                let resp_fast = call_authrpc(v4_method_first.clone(), true).await;
                assert_eq!(
                    single_pass_hits(),
                    hits_before + 1,
                    "V4 method-before-params must take the single-pass streaming fast path"
                );

                // 2. V4 params-before-method on a fresh store -> 2-pass fallback, identical response!
                let (store_fallback, _) = prague_test_store_and_block(40).await;
                let ctx_fallback = default_context_with_storage(store_fallback).await;
                let v4_params_first = format!(
                    r#"{{"jsonrpc":"2.0","id":42,"params":[{payload_str},[],{beacon_str},[]],"method":"engine_newPayloadV4"}}"#
                );
                let hits_before = single_pass_hits();
                let resp_fallback = read_http_json(
                    crate::rpc::handle_authrpc_request(
                        axum::extract::State(ctx_fallback.clone()),
                        v4_params_first,
                        Some(crate::rpc::BodyBudgetPermit::holding(body_permit())),
                        None,
                    )
                    .await
                    .unwrap(),
                )
                .await;
                assert_eq!(
                    single_pass_hits(),
                    hits_before,
                    "params-before-method must not increment single-pass counter"
                );
                assert_eq!(resp_fast, resp_fallback);

                // 3. V4 escaped method name on a fresh store -> still takes single-pass fast path and matches!
                let (store_escaped, _) = prague_test_store_and_block(40).await;
                let ctx_escaped = default_context_with_storage(store_escaped).await;
                let v4_escaped_method = format!(
                    r#"{{"jsonrpc":"2.0","id":42,"method":"engine_newPayload\u00564","params":[{payload_str},[],{beacon_str},[]]}}"#
                );
                let hits_before = single_pass_hits();
                let resp_escaped = read_http_json(
                    crate::rpc::handle_authrpc_request(
                        axum::extract::State(ctx_escaped.clone()),
                        v4_escaped_method,
                        Some(crate::rpc::BodyBudgetPermit::holding(body_permit())),
                        None,
                    )
                    .await
                    .unwrap(),
                )
                .await;
                assert_eq!(single_pass_hits(), hits_before + 1);
                assert_eq!(resp_fast, resp_escaped);

                // 4. V3 method-before-params vs params-before-method (returns -38005 on Prague,
                //    proving fork check runs identically after single-pass parse!).
                let v3_method_first = format!(
                    r#"{{"jsonrpc":"2.0","id":9,"method":"engine_newPayloadV3","params":[{payload_str},[],{beacon_str}]}}"#
                );
                let v3_params_first = format!(
                    r#"{{"jsonrpc":"2.0","id":9,"params":[{payload_str},[],{beacon_str}],"method":"engine_newPayloadV3"}}"#
                );
                let hits_before = single_pass_hits();
                let v3_fast = call_authrpc(v3_method_first, true).await;
                assert_eq!(single_pass_hits(), hits_before + 1);
                let v3_fallback = call_authrpc(v3_params_first, true).await;
                assert_eq!(v3_fast, v3_fallback);
                assert_eq!(v3_fast["id"], 9);
                assert_eq!(v3_fast["error"]["code"], -38005);

                // 5. Cold-path `PayloadBackup::RawRpcBody::rebuild_block` rebuilds the exact Block.
                let backup = PayloadBackup::RawRpcBody {
                    body: v4_method_first,
                    retained_id_bytes: 0,
                    _body_permit: body_permit(),
                };
                let rebuilt = backup
                    .rebuild_block(Some(H256::zero()), Some(compute_requests_hash(&[])), None)
                    .unwrap();
                assert_eq!(rebuilt.hash(), block.hash());
                assert_eq!(
                    rebuilt.header.withdrawals_root,
                    block.header.withdrawals_root
                );
                assert_eq!(
                    rebuilt.body.transactions.len(),
                    block.body.transactions.len()
                );

                // 6. Exhaustive error-code / id / message parity between streaming (with_permit=true)
                //    and standard non-streaming (with_permit=false) across malformed requests!
                let mut bad_hex_txs = payload_json.clone();
                bad_hex_txs["transactions"][0] = "0x01ff".into(); // BadRlp first
                bad_hex_txs["transactions"][1] = "0xzzzz".into(); // BadHex second (must win -> -32602!)
                let mut bad_rlp_txs = payload_json.clone();
                bad_rlp_txs["transactions"][0] = "0x01ff".into();
                let mut bad_gas_payload = payload_json.clone();
                bad_gas_payload["gasUsed"] = "0xnothex".into();

                let error_cases: Vec<(&str, String)> = vec![
                    (
                        "v4 wrong arity (3 params)",
                        format!(
                            r#"{{"jsonrpc":"2.0","id":101,"method":"engine_newPayloadV4","params":[{payload_str},[],{beacon_str}]}}"#
                        ),
                    ),
                    (
                        "v4 wrong arity (5 params)",
                        format!(
                            r#"{{"jsonrpc":"2.0","id":102,"method":"engine_newPayloadV4","params":[{payload_str},[],{beacon_str},[],1]}}"#
                        ),
                    ),
                    (
                        "v3 wrong arity (4 params)",
                        format!(
                            r#"{{"jsonrpc":"2.0","id":103,"method":"engine_newPayloadV3","params":[{payload_str},[],{beacon_str},[]]}}"#
                        ),
                    ),
                    (
                        "v4 null params",
                        r#"{"jsonrpc":"2.0","id":104,"method":"engine_newPayloadV4","params":null}"#
                            .to_string(),
                    ),
                    (
                        "v4 missing params",
                        r#"{"jsonrpc":"2.0","id":105,"method":"engine_newPayloadV4"}"#.to_string(),
                    ),
                    (
                        "v4 malformed payload field",
                        format!(
                            r#"{{"jsonrpc":"2.0","id":106,"method":"engine_newPayloadV4","params":[{bad_gas_payload},[],{beacon_str},[]]}}"#
                        ),
                    ),
                    (
                        "v4 malformed blob hashes",
                        format!(
                            r#"{{"jsonrpc":"2.0","id":107,"method":"engine_newPayloadV4","params":[{payload_str},["not-a-hash"],{beacon_str},[]]}}"#
                        ),
                    ),
                    (
                        "v4 malformed beacon root",
                        format!(
                            r#"{{"jsonrpc":"2.0","id":108,"method":"engine_newPayloadV4","params":[{payload_str},[],"0x1234",[]]}}"#
                        ),
                    ),
                    (
                        "v4 malformed execution_requests",
                        format!(
                            r#"{{"jsonrpc":"2.0","id":109,"method":"engine_newPayloadV4","params":[{payload_str},[],{beacon_str},["0xzz"]]}}"#
                        ),
                    ),
                    (
                        "v4 BadHex beats BadRlp",
                        format!(
                            r#"{{"jsonrpc":"2.0","id":110,"method":"engine_newPayloadV4","params":[{bad_hex_txs},[],{beacon_str},[]]}}"#
                        ),
                    ),
                    (
                        "v4 BadRlp returns INVALID",
                        format!(
                            r#"{{"jsonrpc":"2.0","id":111,"method":"engine_newPayloadV4","params":[{bad_rlp_txs},[],{beacon_str},[]]}}"#
                        ),
                    ),
                    (
                        "duplicate method key",
                        format!(
                            r#"{{"jsonrpc":"2.0","id":112,"method":"engine_newPayloadV4","method":"engine_newPayloadV4","params":[{payload_str},[],{beacon_str},[]]}}"#
                        ),
                    ),
                    (
                        "missing jsonrpc field",
                        format!(
                            r#"{{"id":113,"method":"engine_newPayloadV4","params":[{payload_str},[],{beacon_str},[]]}}"#
                        ),
                    ),
                    (
                        "trailing garbage",
                        format!(
                            r#"{{"jsonrpc":"2.0","id":114,"method":"engine_newPayloadV4","params":[{payload_str},[],{beacon_str},[]]}} trailing"#
                        ),
                    ),
                    (
                        "missing colon after params key",
                        format!(
                            r#"{{"jsonrpc":"2.0","id":114,"method":"engine_newPayloadV4","params" [{payload_str},[],{beacon_str},[]]}}"#
                        ),
                    ),
                    // Combined-error precedence parity: invalid tx hex in `payload` must still
                    // report `"payload"` even when a later auxiliary parameter or V4 request check
                    // also fails (matching the owned handler's parameter order).
                    (
                        "combined bad tx hex + malformed blob hashes",
                        format!(
                            r#"{{"jsonrpc":"2.0","id":115,"method":"engine_newPayloadV4","params":[{bad_hex_txs},["not-a-hash"],{beacon_str},[]]}}"#
                        ),
                    ),
                    (
                        "combined bad tx hex + malformed beacon root",
                        format!(
                            r#"{{"jsonrpc":"2.0","id":116,"method":"engine_newPayloadV4","params":[{bad_hex_txs},[],"0x1234",[]]}}"#
                        ),
                    ),
                    (
                        "combined bad tx hex + malformed execution_requests",
                        format!(
                            r#"{{"jsonrpc":"2.0","id":117,"method":"engine_newPayloadV4","params":[{bad_hex_txs},[],{beacon_str},["0xzz"]]}}"#
                        ),
                    ),
                    (
                        "combined bad tx hex + unordered execution_requests",
                        format!(
                            r#"{{"jsonrpc":"2.0","id":118,"method":"engine_newPayloadV4","params":[{bad_hex_txs},[],{beacon_str},["0x0101","0x0001"]]}}"#
                        ),
                    ),
                    (
                        "combined bad tx hex + params-before-method malformed blob hashes",
                        format!(
                            r#"{{"jsonrpc":"2.0","id":119,"params":[{bad_hex_txs},["not-a-hash"],{beacon_str},[]],"method":"engine_newPayloadV4"}}"#
                        ),
                    ),
                ];

                for (label, body) in error_cases {
                    let is_envelope_err = matches!(
                        label,
                        "duplicate method key"
                            | "missing jsonrpc field"
                            | "trailing garbage"
                            | "missing colon after params key"
                    );
                    let retries_before = fallback_retries();
                    let streamed = call_authrpc(body.clone(), true).await;
                    if is_envelope_err {
                        assert_eq!(
                            fallback_retries(),
                            retries_before,
                            "envelope error '{label}' must not trigger a fallback retry"
                        );
                    }
                    let standard = call_authrpc(body, false).await;
                    assert_eq!(
                        streamed, standard,
                        "error parity mismatch for case '{label}': streamed={streamed} vs standard={standard}"
                    );
                    if label.starts_with("combined ") {
                        assert_eq!(streamed["error"]["code"], -32602, "{label}: {streamed}");
                        assert!(
                            streamed["error"]["message"]
                                .as_str()
                                .unwrap_or_default()
                                .contains("payload"),
                            "combined error '{label}' must identify 'payload': {streamed}"
                        );
                    }
                }

                // 7. Oversized body (> MAX_STREAMING_NEW_PAYLOAD_BODY_BYTES) skips single-pass
                //    streaming without retrying and falls through to the capped raw path cleanly.
                let padding = " ".repeat(crate::rpc::MAX_STREAMING_NEW_PAYLOAD_BODY_BYTES + 64);
                let oversized_wrong_arity = format!(
                    r#"{{"jsonrpc":"2.0","id":200,"method":"engine_newPayloadV4","params":[{payload_str},[],{beacon_str}]{padding}}}"#
                );
                let hits_before = single_pass_hits();
                let retries_before = fallback_retries();
                let oversized_resp = call_authrpc(oversized_wrong_arity, true).await;
                assert_eq!(single_pass_hits(), hits_before);
                assert_eq!(fallback_retries(), retries_before);
                assert_eq!(oversized_resp["id"], 200);
                assert_eq!(oversized_resp["error"]["code"], -32602);
            })
            .await;
    }

    /// A plain (non-witness) duplicate `engine_newPayload` follower must drop its
    /// `PayloadBackup` (and any owned `expected_blob_versioned_hashes` vector) immediately
    /// upon joining the in-flight leader:
    /// - For a numeric ID (`77`), the full body permit is released while waiting (tested on
    ///   both the single-pass streamed path and the `params`-before-`method` raw fallback
    ///   with a non-empty EIP-4844 blob-versioned-hashes list).
    /// - For a large `RpcRequestId::String`, the raw body bytes are released immediately
    ///   while the byte charge covering the surviving string ID stays held in the
    ///   semaphore until the follower completes and drops its response ID.
    #[tokio::test]
    async fn plain_duplicate_follower_releases_body_budget_permit_while_waiting() {
        let (store, mut block) = prague_test_store_and_block(4).await;
        // Include a blob transaction with 64 versioned hashes so `expected_blob_versioned_hashes`
        // is non-empty and must be validated and dropped before `in_flight::wait`.
        let blob_hashes: Vec<H256> = (0..64u64)
            .map(|i| {
                let mut bytes = [0u8; 32];
                bytes[0] = 0x01;
                bytes[24..].copy_from_slice(&i.to_be_bytes());
                H256::from(bytes)
            })
            .collect();
        block
            .body
            .transactions
            .push(ethrex_common::types::Transaction::EIP4844Transaction(
                ethrex_common::types::EIP4844Transaction {
                    chain_id: 1,
                    nonce: 100,
                    max_priority_fee_per_gas: U256::from(1u64),
                    max_fee_per_gas: U256::from(10u64),
                    gas: 21_000,
                    blob_versioned_hashes: blob_hashes.clone(),
                    ..Default::default()
                },
            ));
        block.header.transactions_root = ethrex_common::types::compute_transactions_root(
            &block.body.transactions,
            &NativeCrypto,
        );
        let ctx = default_context_with_storage(store).await;
        let block_hash = block.hash();

        // Simulate an already-running leader execution in `in_flight`.
        let in_flight = ctx.block_worker_channel.in_flight();
        let leader_joined: Role<()> = in_flight
            .join_or_start(block_hash, || Ok::<(), RpcErr>(()))
            .unwrap();
        let Role::Leader { completion, .. } = leader_joined else {
            panic!("expected leader slot");
        };

        let payload_json = make_v3_v4_test_payload(&block);
        let payload_str = serde_json::to_string(&payload_json).unwrap();
        let blob_hashes_str = serde_json::to_string(&blob_hashes).unwrap();
        let beacon_str = serde_json::to_string(&H256::zero()).unwrap();

        // Case A: Numeric ID (streamed) -> full body permit released immediately before wait.
        let body_num = format!(
            r#"{{"jsonrpc":"2.0","id":77,"method":"engine_newPayloadV4","params":[{payload_str},{blob_hashes_str},{beacon_str},[]]}}"#
        );
        let num_budget = body_num.len();
        let sem_num = Arc::new(tokio::sync::Semaphore::new(num_budget));
        let permit_num = sem_num
            .clone()
            .try_acquire_many_owned(num_budget as u32)
            .unwrap();
        assert_eq!(sem_num.available_permits(), 0);

        let mut num_fut = std::pin::pin!(crate::rpc::handle_authrpc_request(
            axum::extract::State(ctx.clone()),
            body_num,
            Some(crate::rpc::BodyBudgetPermit::holding(permit_num)),
            None,
        ));
        assert!(
            futures::poll!(num_fut.as_mut()).is_pending(),
            "numeric-ID follower must wait for the in-flight leader"
        );
        assert_eq!(
            sem_num.available_permits(),
            num_budget,
            "numeric-ID follower must release full BodyBudgetPermit before waiting on leader"
        );

        // Case B: Numeric ID (params-before-method raw fallback) -> full body permit released.
        let body_raw = format!(
            r#"{{"jsonrpc":"2.0","id":78,"params":[{payload_str},{blob_hashes_str},{beacon_str},[]],"method":"engine_newPayloadV4"}}"#
        );
        let raw_budget = body_raw.len();
        let sem_raw = Arc::new(tokio::sync::Semaphore::new(raw_budget));
        let permit_raw = sem_raw
            .clone()
            .try_acquire_many_owned(raw_budget as u32)
            .unwrap();
        assert_eq!(sem_raw.available_permits(), 0);

        let mut raw_fut = std::pin::pin!(crate::rpc::handle_authrpc_request(
            axum::extract::State(ctx.clone()),
            body_raw,
            Some(crate::rpc::BodyBudgetPermit::holding(permit_raw)),
            None,
        ));
        assert!(
            futures::poll!(raw_fut.as_mut()).is_pending(),
            "raw-fallback numeric-ID follower must wait for the in-flight leader"
        );
        assert_eq!(
            sem_raw.available_permits(),
            raw_budget,
            "raw-fallback numeric-ID follower must release full BodyBudgetPermit before waiting"
        );

        // Case C: Large string ID -> body bytes are released immediately while the string
        // ID's byte charge stays held in the semaphore until the follower finishes!
        let large_id = "x".repeat(4096);
        let body_str_id = format!(
            r#"{{"jsonrpc":"2.0","id":"{large_id}","method":"engine_newPayloadV4","params":[{payload_str},{blob_hashes_str},{beacon_str},[]]}}"#
        );
        let str_budget = body_str_id.len();
        assert!(str_budget > large_id.len() + 500);
        let sem_str = Arc::new(tokio::sync::Semaphore::new(str_budget));
        let permit_str = sem_str
            .clone()
            .try_acquire_many_owned(str_budget as u32)
            .unwrap();
        assert_eq!(sem_str.available_permits(), 0);

        let mut str_fut = std::pin::pin!(crate::rpc::handle_authrpc_request(
            axum::extract::State(ctx.clone()),
            body_str_id,
            Some(crate::rpc::BodyBudgetPermit::holding(permit_str)),
            None,
        ));
        assert!(
            futures::poll!(str_fut.as_mut()).is_pending(),
            "string-ID follower must wait for the in-flight leader"
        );
        let released_while_waiting = sem_str.available_permits();
        let still_charged_while_waiting = str_budget - released_while_waiting;
        assert!(
            released_while_waiting > 0,
            "string-ID follower must release raw body bytes while waiting"
        );
        assert!(
            still_charged_while_waiting >= large_id.len(),
            "string-ID follower must keep at least the ID byte charge ({}) while waiting, got {}",
            large_id.len(),
            still_charged_while_waiting
        );

        // Publish leader completion and confirm all followers finish and release everything.
        completion.publish(Ok(PayloadStatus::valid_with_hash(block_hash)));
        let resp_num = num_fut.await.unwrap();
        let json_num = read_http_json(resp_num).await;
        assert_eq!(json_num["id"], 77);
        assert_eq!(json_num["result"]["status"], "VALID", "{json_num}");

        let resp_raw = raw_fut.await.unwrap();
        let json_raw = read_http_json(resp_raw).await;
        assert_eq!(json_raw["id"], 78);
        assert_eq!(json_raw["result"]["status"], "VALID", "{json_raw}");

        let resp_str = str_fut.await.unwrap();
        let json_str = read_http_json(resp_str).await;
        assert_eq!(json_str["id"], large_id);
        assert_eq!(json_str["result"]["status"], "VALID", "{json_str}");
        assert_eq!(
            sem_str.available_permits(),
            str_budget,
            "remaining string-ID permit must be released once follower returns"
        );
    }

    #[test]
    fn early_parallel_ecdsa_recovery_prioritizes_head_cancels_and_preserves_invalid_sig_errors() {
        use ethrex_common::types::{EIP1559Transaction, Transaction, TxKind};
        use secp256k1::{PublicKey, Secp256k1, SecretKey};

        let secp = Secp256k1::new();
        let sk = SecretKey::from_byte_array(&[0x42; 32]).unwrap();
        let pk = PublicKey::from_secret_key(&secp, &sk);
        let pub_uncompressed = pk.serialize_uncompressed();
        let expected_sender = ethrex_common::Address::from_slice(
            &ethrex_common::utils::keccak(&pub_uncompressed[1..])[12..],
        );

        let make_signed_tx = |nonce: u64| -> Transaction {
            let mut tx = Transaction::EIP1559Transaction(EIP1559Transaction {
                chain_id: 1,
                nonce,
                max_priority_fee_per_gas: U256::from(1u64),
                max_fee_per_gas: U256::from(100u64),
                gas_limit: 21_000,
                to: TxKind::Call(ethrex_common::Address::repeat_byte(0x99)),
                value: U256::from(nonce),
                data: Bytes::from(format!("early-ecdsa-unique-payload-{nonce}").into_bytes()),
                ..Default::default()
            });
            let (payload, _) = tx.signing_payload().unwrap().unwrap();
            let message = secp256k1::Message::from_digest(ethrex_common::utils::keccak(&payload).0);
            let (recovery_id, signature) = secp
                .sign_ecdsa_recoverable(&message, &sk)
                .serialize_compact();
            if let Transaction::EIP1559Transaction(inner) = &mut tx {
                inner.signature_r = U256::from_big_endian(&signature[..32]);
                inner.signature_s = U256::from_big_endian(&signature[32..]);
                inner.signature_y_parity = U256::from(u8::from(i32::from(recovery_id) != 0));
            }
            // Fresh decoded instance so `sender_cache` starts `None`.
            let raw = tx.encode_canonical_to_vec();
            Transaction::decode_canonical(&raw).expect("decode signed tx")
        };

        // 1. Pre-cancelled flag must skip all recovery work immediately without populating caches.
        let txs_cancelled: Vec<Transaction> = (10_000..10_040).map(make_signed_tx).collect();
        let block_cancelled = Block::new(
            BlockHeader::default(),
            BlockBody {
                transactions: txs_cancelled,
                ..Default::default()
            },
        );
        let cancel_pre = Arc::new(AtomicBool::new(true));
        recover_sender_batches(&block_cancelled, &cancel_pre);
        assert!(
            block_cancelled
                .body
                .transactions
                .iter()
                .all(|tx| tx.cached_sender().is_none()),
            "pre-cancelled early recovery must not recover any transaction"
        );

        // 2. Strict 0..32 priority before 32..N + invalid signature preservation:
        //    Put an invalid-signature tx at index 5 (inside 0..32) and another at index 40 (in 32..N).
        let mut txs: Vec<Transaction> = (20_000..20_048).map(make_signed_tx).collect();
        let invalid_tx_a = Transaction::EIP1559Transaction(EIP1559Transaction {
            chain_id: 1,
            nonce: 999_001,
            signature_r: U256::zero(),
            signature_s: U256::zero(),
            ..Default::default()
        });
        let invalid_tx_b = Transaction::EIP1559Transaction(EIP1559Transaction {
            chain_id: 1,
            nonce: 999_002,
            signature_r: U256::zero(),
            signature_s: U256::zero(),
            ..Default::default()
        });
        txs[5] = invalid_tx_a;
        txs[40] = invalid_tx_b;

        // Verify strict batch ordering: run on a 1-thread pool and check that flipping `cancel`
        // right after batch 1 completes leaves ALL 0..32 valid txs cached and ALL 32..N uncached.
        let single_pool = rayon::ThreadPoolBuilder::new()
            .num_threads(1)
            .build()
            .unwrap();
        let block_order = Arc::new(Block::new(
            BlockHeader::default(),
            BlockBody {
                transactions: txs.clone(),
                ..Default::default()
            },
        ));
        let cancel_after_head = Arc::new(AtomicBool::new(false));
        let split = block_order
            .body
            .transactions
            .len()
            .min(EARLY_ECDSA_HEAD_WINDOW);
        single_pool.install(|| {
            // Run batch 1 only (simulating cancel landing between batch 1 and batch 2).
            recover_sender_slice(&block_order.body.transactions[..split], &cancel_after_head);
            cancel_after_head.store(true, Ordering::Release);
            recover_sender_slice(&block_order.body.transactions[split..], &cancel_after_head);
        });
        for (idx, tx) in block_order.body.transactions.iter().enumerate() {
            if idx < 32 {
                if idx == 5 {
                    assert!(
                        tx.cached_sender().is_none(),
                        "invalid signature must not populate sender_cache"
                    );
                    assert!(
                        tx.sender(&NativeCrypto).is_err(),
                        "canonical sender() must still return Err for invalid signature"
                    );
                } else {
                    assert_eq!(tx.cached_sender(), Some(expected_sender));
                }
            } else {
                assert!(
                    tx.cached_sender().is_none(),
                    "cancelled tail tx {idx} must remain unrecovered"
                );
            }
        }

        // 3. Full non-blocking spawn on `payload_pool()` + RAII guard cancellation check
        //    (using an isolated admission counter so concurrent tests cannot contend for slots):
        static TEST_SPAWN_IN_FLIGHT: AtomicUsize = AtomicUsize::new(0);
        TEST_SPAWN_IN_FLIGHT.store(0, Ordering::SeqCst);
        let block_full = Arc::new(Block::new(
            BlockHeader::default(),
            BlockBody {
                transactions: txs,
                ..Default::default()
            },
        ));
        let pool = crate::types::payload::payload_pool().expect("payload_pool available");
        let guard = spawn_early_sender_recovery_on_pool_with_counter(
            pool,
            &block_full,
            &TEST_SPAWN_IN_FLIGHT,
        )
        .expect("guard created for uncached txs");
        let cancel_flag = guard.cancel_flag();
        assert!(!cancel_flag.load(Ordering::Acquire));
        // Poll briefly until all valid txs are recovered on `payload_pool()`.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while std::time::Instant::now() < deadline {
            let valid_recovered = block_full
                .body
                .transactions
                .iter()
                .enumerate()
                .filter(|(idx, _)| *idx != 5 && *idx != 40)
                .all(|(_, tx)| tx.cached_sender() == Some(expected_sender));
            if valid_recovered {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        for (idx, tx) in block_full.body.transactions.iter().enumerate() {
            if idx == 5 || idx == 40 {
                assert!(tx.cached_sender().is_none());
                assert!(tx.sender(&NativeCrypto).is_err());
            } else {
                assert_eq!(tx.cached_sender(), Some(expected_sender));
            }
        }
        // Dropping the guard MUST set `cancel` immediately without blocking.
        drop(guard);
        assert!(cancel_flag.load(Ordering::Acquire));

        // Re-spawning when all valid txs are already cached skips those indices (only invalid txs
        // remain uncached); a block with all cached senders returns `None` without spawning.
        let all_cached_block = Arc::new(Block::new(
            BlockHeader::default(),
            BlockBody {
                transactions: block_full
                    .body
                    .transactions
                    .iter()
                    .enumerate()
                    .filter(|(idx, _)| *idx != 5 && *idx != 40)
                    .map(|(_, tx)| tx.clone())
                    .collect(),
                ..Default::default()
            },
        ));
        assert!(spawn_early_sender_recovery(&all_cached_block).is_none());

        // 4. Deterministic bounded admission + immediate queued Weak<Block> non-retention using
        //    an isolated admission counter and a deterministically blocked 1-thread Rayon pool.
        static ISOLATED_IN_FLIGHT: AtomicUsize = AtomicUsize::new(0);
        ISOLATED_IN_FLIGHT.store(0, Ordering::SeqCst);
        let blocked_pool = rayon::ThreadPoolBuilder::new()
            .num_threads(1)
            .build()
            .unwrap();
        let worker_entered = Arc::new(std::sync::Barrier::new(2));
        let release_worker = Arc::new(std::sync::Barrier::new(2));
        {
            let entered = Arc::clone(&worker_entered);
            let release = Arc::clone(&release_worker);
            blocked_pool.spawn(move || {
                entered.wait();
                release.wait();
            });
        }
        // Wait until the single worker thread is deterministically parked inside the blocker job.
        worker_entered.wait();

        let queued_block_1 = Arc::new(Block::new(
            BlockHeader::default(),
            BlockBody {
                transactions: vec![make_signed_tx(30_000)],
                ..Default::default()
            },
        ));
        let queued_block_2 = Arc::new(Block::new(
            BlockHeader::default(),
            BlockBody {
                transactions: vec![make_signed_tx(30_001)],
                ..Default::default()
            },
        ));
        let overflow_block = Arc::new(Block::new(
            BlockHeader::default(),
            BlockBody {
                transactions: vec![make_signed_tx(30_002)],
                ..Default::default()
            },
        ));
        let weak_probe = Arc::downgrade(&queued_block_1);

        let guard_1 = spawn_early_sender_recovery_on_pool_with_counter(
            &blocked_pool,
            &queued_block_1,
            &ISOLATED_IN_FLIGHT,
        )
        .expect("slot 1 admitted");
        let guard_2 = spawn_early_sender_recovery_on_pool_with_counter(
            &blocked_pool,
            &queued_block_2,
            &ISOLATED_IN_FLIGHT,
        )
        .expect("slot 2 admitted");
        assert!(
            spawn_early_sender_recovery_on_pool_with_counter(
                &blocked_pool,
                &overflow_block,
                &ISOLATED_IN_FLIGHT,
            )
            .is_none(),
            "3rd concurrent job must be rejected when MAX_EARLY_RECOVERY_IN_FLIGHT == 2"
        );
        assert_eq!(
            ISOLATED_IN_FLIGHT.load(Ordering::Acquire),
            MAX_EARLY_RECOVERY_IN_FLIGHT
        );

        // Drop `guard_1` and `queued_block_1` WHILE the worker thread is STILL blocked: the
        // queued job only holds `Weak<Block>`, so block memory MUST be freed immediately.
        drop(guard_1);
        drop(queued_block_1);
        assert!(
            weak_probe.upgrade().is_none(),
            "queued early recovery job must not retain Arc<Block> after caller drops it"
        );
        drop(guard_2);

        // Release the worker thread so both cancelled jobs drain and refund their slots.
        release_worker.wait();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while ISOLATED_IN_FLIGHT.load(Ordering::Acquire) != 0
            && std::time::Instant::now() < deadline
        {
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        assert_eq!(
            ISOLATED_IN_FLIGHT.load(Ordering::Acquire),
            0,
            "all drained jobs must release their admission slots"
        );
        assert!(
            queued_block_2.body.transactions[0]
                .cached_sender()
                .is_none(),
            "cancelled queued job must skip recovery once dequeued"
        );
    }

    #[tokio::test]
    async fn leader_classifier_guard_hands_off_when_dropped_outside_tokio_runtime() {
        let ctx = test_context().await;
        let syncer = ctx.syncer.clone().expect("test context has syncer");
        let in_flight = ctx.block_worker_channel.in_flight().clone();
        let block_hash = H256::repeat_byte(0xab);
        let (tx, rx) = oneshot::channel::<Result<Option<ExecutionWitness>, ChainError>>();
        let (classifier_token, force_cancel) = ctx
            .block_worker_channel
            .try_reserve_classifier()
            .expect("gate open");
        let role = in_flight
            .join_or_start_with_receiving(block_hash, None, || Ok::<_, ChainError>(()))
            .expect("leader joins");
        let (outcome, completion) = match role {
            Role::Leader {
                outcome,
                completion,
                ..
            } => (outcome, completion),
            Role::Follower { .. } => panic!("expected leader role"),
        };

        let guard = LeaderClassifierGuard {
            runtime: tokio::runtime::Handle::current(),
            state: Some(LeaderClassifierState {
                classifier_token,
                force_cancel,
                execution_result: rx,
                completion,
                execution: PayloadExecution {
                    storage: ctx.storage.clone(),
                    syncer,
                    payload: Arc::new(PayloadBackup::from_payload(&ExecutionPayload::from_block(
                        Block::default(),
                        None,
                    ))),
                    block_hash,
                    block_number: 1,
                    latest_valid_hash: H256::zero(),
                    reexecuting_canonical_block: false,
                    make_witness: false,
                    parent_beacon_block_root: None,
                    requests_hash: None,
                    block_access_list_hash: None,
                },
            }),
        };

        // Drop the guard on a plain OS thread with NO ambient Tokio runtime context; its
        // captured `runtime` handle must still spawn `run_detached_classifier` and wake waiters.
        std::thread::spawn(move || drop(guard))
            .join()
            .expect("drop thread joins");

        assert!(tx.send(Ok(None)).is_ok(), "send execution result");
        let status = in_flight::wait(outcome)
            .await
            .expect("detached classifier must publish VALID even after non-runtime drop");
        assert!(matches!(status.status, PayloadValidationStatus::Valid));
        assert_eq!(status.latest_valid_hash, Some(block_hash));
    }

    #[test]
    fn payload_to_block_with_rlp_size_matches_block_length_serial_and_parallel() {
        use ethrex_common::types::{
            AuthorizationTuple, EIP1559Transaction, EIP2930Transaction, EIP4844Transaction,
            EIP7702Transaction, LegacyTransaction, Transaction, TxKind, Withdrawal,
        };

        let samples = [
            Transaction::LegacyTransaction(LegacyTransaction {
                nonce: 1,
                gas_price: U256::from(100),
                gas: 21_000,
                to: TxKind::Call(ethrex_common::Address::repeat_byte(0x11)),
                data: Bytes::from(vec![0xaa; 32]),
                v: U256::from(27),
                r: U256::from(1),
                s: U256::from(2),
                ..Default::default()
            }),
            Transaction::EIP2930Transaction(EIP2930Transaction {
                chain_id: 1,
                nonce: 2,
                gas_price: U256::from(200u64),
                gas_limit: 50_000,
                to: TxKind::Call(ethrex_common::Address::repeat_byte(0x22)),
                data: Bytes::from(vec![0xbb; 80]),
                signature_r: U256::from(3),
                signature_s: U256::from(4),
                ..Default::default()
            }),
            Transaction::EIP1559Transaction(EIP1559Transaction {
                chain_id: 1,
                nonce: 3,
                max_priority_fee_per_gas: U256::from(1u64),
                max_fee_per_gas: U256::from(300u64),
                gas_limit: 100_000,
                to: TxKind::Create,
                data: Bytes::from(vec![0xcc; 256]),
                signature_r: U256::from(5),
                signature_s: U256::from(6),
                ..Default::default()
            }),
            Transaction::EIP4844Transaction(EIP4844Transaction {
                chain_id: 1,
                nonce: 4,
                gas: 120_000,
                to: ethrex_common::Address::repeat_byte(0x44),
                blob_versioned_hashes: vec![H256::repeat_byte(0x01)],
                signature_r: U256::from(7),
                signature_s: U256::from(8),
                ..Default::default()
            }),
            Transaction::EIP7702Transaction(EIP7702Transaction {
                chain_id: 1,
                nonce: 5,
                gas_limit: 150_000,
                to: ethrex_common::Address::repeat_byte(0x55),
                authorization_list: vec![AuthorizationTuple {
                    chain_id: U256::from(1),
                    address: ethrex_common::Address::repeat_byte(0x66),
                    nonce: 0,
                    y_parity: U256::zero(),
                    r_signature: U256::from(9),
                    s_signature: U256::from(10),
                }],
                signature_r: U256::from(11),
                signature_s: U256::from(12),
                ..Default::default()
            }),
        ];

        // Test both below and above `MIN_TRANSACTIONS_FOR_PAYLOAD_POOL` (serial and parallel paths).
        for repeat in [1usize, 8usize] {
            let mut txs = Vec::with_capacity(samples.len() * repeat);
            for _ in 0..repeat {
                txs.extend(samples.iter().cloned());
            }
            let block = Block::new(
                BlockHeader {
                    number: 100,
                    timestamp: 1200,
                    gas_limit: 30_000_000,
                    base_fee_per_gas: Some(1_000_000_000),
                    blob_gas_used: Some(0),
                    excess_blob_gas: Some(0),
                    parent_beacon_block_root: Some(H256::repeat_byte(0xaa)),
                    requests_hash: Some(H256::repeat_byte(0xbb)),
                    ..Default::default()
                },
                BlockBody {
                    transactions: txs,
                    ommers: vec![],
                    withdrawals: Some(vec![Withdrawal {
                        index: 1,
                        validator_index: 7,
                        address: ethrex_common::Address::repeat_byte(0x77),
                        amount: 5000,
                    }]),
                },
            );
            let payload = ExecutionPayload::from_block(block, None);
            let rebuilt = payload
                .to_sized_block(
                    Some(H256::repeat_byte(0xaa)),
                    Some(H256::repeat_byte(0xbb)),
                    None,
                )
                .unwrap();
            assert_eq!(
                rebuilt.rlp_size(),
                Some(rebuilt.length()),
                "fast_len must equal Block::length() for tx_count={}",
                rebuilt.body.transactions.len()
            );
        }
    }

    /// Sends `payload` through `engine_newPayloadV4`, returning the handler's error
    /// instead of panicking on it.
    async fn try_new_payload_v4(
        context: &RpcApiContext,
        payload: &ExecutionPayload,
    ) -> Result<Value, RpcErr> {
        NewPayloadV4Request::parse(&raw_params(&v4_payload_params(payload)))
            .expect("parse")
            .handle(context.clone())
            .await
    }

    /// Sends `payload` through `engine_newPayloadWithWitnessV4`, which runs the same
    /// handler as `engine_newPayloadV4`.
    async fn try_new_payload_with_witness_v4(
        context: &RpcApiContext,
        payload: &ExecutionPayload,
    ) -> Result<Value, RpcErr> {
        NewPayloadWithWitnessV4Request::parse(&raw_params(&v4_payload_params(payload)))
            .expect("parse")
            .handle(context.clone())
            .await
    }

    fn v4_payload_params(payload: &ExecutionPayload) -> Option<Vec<serde_json::Value>> {
        Some(vec![
            serde_json::json!(payload),
            serde_json::json!(Vec::<H256>::new()),
            serde_json::json!(H256::zero()),
            serde_json::json!(Vec::<EncodedRequests>::new()),
        ])
    }

    /// A database read that fails while a valid block executes is a failure of this node,
    /// not proof that the block is invalid. The payload must not be answered INVALID,
    /// and nothing may be written to the bad-block or latest-valid-ancestor records:
    /// those outlive the request, so a block recorded there stays INVALID on every
    /// retry. Retrying the identical payload once the read succeeds must return VALID.
    ///
    /// A genuinely invalid payload on the same parent is the control: it is still
    /// answered INVALID and recorded.
    #[tokio::test]
    async fn failed_database_read_does_not_make_a_valid_payload_invalid() {
        let (block, store) = prague_block_and_store().await;
        let ctx = default_context_with_storage(store).await;
        let hash = block.hash();
        let parent_hash = block.header.parent_hash;
        let payload = ExecutionPayload::from_block(block.clone(), None);

        // Every read of the EIP-4788 beacon-roots contract fails until the failure is cleared.
        // Block execution always loads that account, for the pre-block system call. The block
        // warmer prefetches it into the cache execution reads through, and may get there first,
        // but its reads fail as well and cache nothing, so execution's own read must fail.
        ctx.storage
            .fail_account_state_reads(ethrex_vm::system_contracts::BEACON_ROOTS_ADDRESS.address);
        let result = try_new_payload_with_witness_v4(&ctx, &payload).await;
        assert!(
            ctx.storage.clear_account_state_read_failure() > 0,
            "the injected read failure never fired, so the test proves nothing"
        );
        assert!(
            matches!(&result, Err(RpcErr::Internal(_))),
            "a failed database read must be answered with an internal error, got {result:?}"
        );
        assert!(
            ctx.storage.get_bad_blocks().await.unwrap().is_empty(),
            "a local read failure recorded the block as bad"
        );
        assert_eq!(
            ctx.storage.get_latest_valid_ancestor(hash).await.unwrap(),
            None,
            "a local read failure recorded a latest valid ancestor for the block"
        );

        // The identical payload, with the database healthy again.
        let response = try_new_payload_v4(&ctx, &payload)
            .await
            .expect("retry succeeds");
        assert_eq!(response["status"], "VALID", "{response:?}");
        assert_eq!(response["latestValidHash"], serde_json::json!(hash));

        // Control: a block on the same parent whose state root is wrong.
        let invalid = Block {
            header: BlockHeader {
                hash: Default::default(),
                state_root: H256::repeat_byte(0x42),
                ..block.header.clone()
            },
            body: block.body.clone(),
        };
        let invalid_hash = invalid.hash();
        assert_ne!(invalid_hash, hash);
        let response = try_new_payload_v4(&ctx, &ExecutionPayload::from_block(invalid, None))
            .await
            .expect("an invalid payload is answered, not an error");
        assert_eq!(response["status"], "INVALID", "{response:?}");
        assert_eq!(
            ctx.storage
                .get_latest_valid_ancestor(invalid_hash)
                .await
                .unwrap(),
            Some(parent_hash)
        );
        let bad_blocks = ctx.storage.get_bad_blocks().await.unwrap();
        assert_eq!(bad_blocks.len(), 1);
        assert_eq!(bad_blocks[0].hash(), invalid_hash);
    }

    /// A payload rejected for a transaction with an invalid signature is recorded as a bad
    /// block, and `debug_getBadBlocks` serves it although that sender cannot be recovered.
    #[tokio::test]
    async fn payload_rejected_for_an_invalid_signature_is_served_as_a_bad_block() {
        use crate::debug::bad_blocks::GetBadBlocksRequest;
        use ethrex_common::Address;
        use ethrex_common::types::{
            EIP1559Transaction, Transaction, TxKind, compute_transactions_root,
        };

        let (block, store) = prague_block_and_store().await;
        let ctx = default_context_with_storage(store).await;
        // The signature is all zeros.
        let transactions = vec![Transaction::EIP1559Transaction(EIP1559Transaction {
            chain_id: ctx.storage.get_chain_config().chain_id,
            max_fee_per_gas: U256::MAX,
            gas_limit: 21_000,
            to: TxKind::Call(Address::repeat_byte(0x11)),
            ..Default::default()
        })];
        let invalid = Block {
            header: BlockHeader {
                hash: Default::default(),
                transactions_root: compute_transactions_root(&transactions, &NativeCrypto),
                gas_used: 21_000,
                ..block.header.clone()
            },
            body: BlockBody {
                transactions,
                ..block.body.clone()
            },
        };
        let invalid_hash = invalid.hash();

        let response = try_new_payload_v4(&ctx, &ExecutionPayload::from_block(invalid, None))
            .await
            .expect("an invalid payload is answered, not an error");
        assert_eq!(response["status"], "INVALID", "{response:?}");
        let error = response["validationError"].as_str().unwrap();
        assert!(error.contains("recover"), "{error}");

        let bad_blocks = GetBadBlocksRequest
            .handle(ctx.clone())
            .await
            .expect("bad blocks are listed");
        assert_eq!(bad_blocks[0]["hash"], serde_json::json!(invalid_hash));
        assert_eq!(
            bad_blocks[0]["block"]["transactions"][0]["from"],
            serde_json::json!(Address::zero())
        );
    }

    /// The `engine_newPayload` versions Auth-RPC serves from a zero-copy fast path.
    #[derive(Clone, Copy, Debug)]
    enum Version {
        V3,
        V4,
        V5,
    }

    impl Version {
        fn method(self) -> &'static str {
            match self {
                Version::V3 => "engine_newPayloadV3",
                Version::V4 => "engine_newPayloadV4",
                Version::V5 => "engine_newPayloadV5",
            }
        }

        /// The fork of the genesis a store for this version starts in: one this version
        /// serves. V4 serves Prague and Osaka; its default store is Osaka.
        fn genesis(self) -> GenesisFork {
            match self {
                Version::V3 => GenesisFork::Cancun,
                Version::V4 => GenesisFork::Osaka,
                Version::V5 => GenesisFork::Amsterdam,
            }
        }

        /// The request parameters for `payload`.
        fn params(self, payload: Value, requests: &[EncodedRequests]) -> Vec<Value> {
            let mut params = vec![
                payload,
                serde_json::json!(Vec::<H256>::new()),
                serde_json::json!(H256::zero()),
            ];
            if !matches!(self, Version::V3) {
                params.push(serde_json::json!(requests));
            }
            params
        }
    }

    /// The fork a test store's genesis, and the block built on it, is in.
    #[derive(Clone, Copy, Debug)]
    enum GenesisFork {
        Cancun,
        Prague,
        Osaka,
        Amsterdam,
    }

    impl GenesisFork {
        /// A funded store on the `l1-bal.json` genesis with every fork after this one
        /// never activated.
        async fn store(self) -> Store {
            funded_store(|config| {
                if matches!(self, GenesisFork::Cancun) {
                    config.prague_time = None;
                }
                if matches!(self, GenesisFork::Cancun | GenesisFork::Prague) {
                    config.osaka_time = None;
                }
                if !matches!(self, GenesisFork::Amsterdam) {
                    config.amsterdam_time = None;
                }
            })
            .await
        }
    }

    /// `payload` as a positional JSON array: its fields' values in the order it
    /// serializes them, which is the order its struct declares them in.
    fn positional(payload: &ExecutionPayload) -> Value {
        struct InOrder(Vec<Value>);
        impl<'de> serde::Deserialize<'de> for InOrder {
            fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
                struct Fields;
                impl<'de> serde::de::Visitor<'de> for Fields {
                    type Value = InOrder;
                    fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                        f.write_str("an object")
                    }
                    fn visit_map<A: serde::de::MapAccess<'de>>(
                        self,
                        mut map: A,
                    ) -> Result<InOrder, A::Error> {
                        let mut values = Vec::new();
                        while let Some((_, value)) = map.next_entry::<String, Value>()? {
                            values.push(value);
                        }
                        Ok(InOrder(values))
                    }
                }
                deserializer.deserialize_map(Fields)
            }
        }
        let text = serde_json::to_string(payload).unwrap();
        Value::Array(serde_json::from_str::<InOrder>(&text).unwrap().0)
    }

    /// How Auth-RPC answered a request in [`auth_value`].
    struct AuthAnswer {
        response: Value,
        /// The hashes of the bad blocks it recorded.
        bad_blocks: Vec<H256>,
        /// Whether it took the body's budget permit out of the slot it came in, which only
        /// the `engine_newPayload` fast path does. The test keeps a handle on the slot, so
        /// the budget is free again after the request exactly when the permit was taken.
        took_permit: bool,
        /// How often the single-pass streaming parser parsed the request
        /// (`single_pass_hits`) and how often it rejected it and handed it to the raw
        /// retry (`fallback_retries`). Only a single V3/V4 request reaches it.
        single_pass_hits: u64,
        fallback_retries: u64,
    }

    /// A context on a fresh store for `store`, holding `canonical` (stored without being
    /// executed, and made the canonical chain above genesis).
    async fn context_on(store: GenesisFork, canonical: &[Block]) -> TestContext {
        let storage = store.store().await;
        for block in canonical {
            storage.add_block(block.clone()).await.unwrap();
        }
        if let Some(head) = canonical.last() {
            let chain = canonical
                .iter()
                .map(|b| (b.header.number, b.hash()))
                .collect();
            storage
                .forkchoice_update(chain, head.header.number, head.hash(), None, None)
                .await
                .unwrap();
        }
        default_context_with_storage(storage).await
    }

    /// The Auth-RPC answer to `body` on `ctx`, given the request body's budget permit (which
    /// a single newPayload request needs to take the fast path).
    async fn auth_value(ctx: &TestContext, body: String, permit: bool) -> AuthAnswer {
        let budget = Arc::new(tokio::sync::Semaphore::new(1));
        let slot = permit.then(|| {
            crate::rpc::BodyBudgetPermit::holding(budget.clone().try_acquire_owned().unwrap())
        });
        let kept_slot = slot.clone();
        let counters = Arc::new(crate::rpc::StreamingParseCounters::default());
        let response = crate::rpc::STREAMING_PARSE_COUNTERS
            .scope(
                Arc::clone(&counters),
                crate::rpc::handle_authrpc_request(
                    axum::extract::State(RpcApiContext::clone(ctx)),
                    body,
                    slot,
                    None,
                ),
            )
            .await
            .unwrap();
        let single_pass_hits = counters
            .single_pass_hits
            .load(std::sync::atomic::Ordering::Relaxed);
        let fallback_retries = counters
            .fallback_retries
            .load(std::sync::atomic::Ordering::Relaxed);
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let took_permit = permit && budget.available_permits() == 1;
        drop(kept_slot);
        let bad_blocks = ctx.storage.get_bad_blocks().await.unwrap();
        AuthAnswer {
            response: serde_json::from_slice(&bytes).unwrap(),
            bad_blocks: bad_blocks.iter().map(Block::hash).collect(),
            took_permit,
            single_pass_hits,
            fallback_retries,
        }
    }

    /// The answer to `params` sent as a single request, which Auth-RPC serves from the
    /// fast path, after checking that the same request in a batch of one, which it serves
    /// from the standard handler, gets the same answer.
    async fn fast_slow_parity(version: Version, case: &str, params: Vec<Value>) -> Value {
        fast_slow_parity_on(version, version.genesis(), case, params)
            .await
            .0
    }

    /// [`fast_slow_parity`] for `method`'s `engine_newPayload` version sent to a store
    /// whose genesis is in `store`, which need not be a fork the method serves. Both paths
    /// must record the same bad blocks, which are returned with the answer, and the single
    /// request must have been served by the fast path and the batch by the standard handler.
    async fn fast_slow_parity_on(
        method: Version,
        store: GenesisFork,
        case: &str,
        params: Vec<Value>,
    ) -> (Value, Vec<H256>) {
        fast_slow_parity_with(method, store, &[], case, params, false).await
    }

    /// [`fast_slow_parity`] for parameters the streaming parser must reject as malformed,
    /// so a V3 or V4 single is answered by the raw retry.
    async fn fast_slow_parity_retried(version: Version, case: &str, params: Vec<Value>) -> Value {
        fast_slow_parity_with(version, version.genesis(), &[], case, params, true)
            .await
            .0
    }

    /// [`fast_slow_parity_on`] on stores that hold `canonical` as the canonical chain,
    /// stored without being executed. With `retried`, the streaming parser must reject a
    /// V3 or V4 single and hand it to the raw retry.
    async fn fast_slow_parity_with(
        method: Version,
        store: GenesisFork,
        canonical: &[Block],
        case: &str,
        params: Vec<Value>,
        retried: bool,
    ) -> (Value, Vec<H256>) {
        let contexts = [
            context_on(store, canonical).await,
            context_on(store, canonical).await,
        ];
        fast_slow_parity_between(&contexts, method, store, case, params, retried).await
    }

    /// [`fast_slow_parity_with`] on two contexts on stores for `store`: the first answers
    /// the single request and the second the batch. Requests that leave nothing behind,
    /// such as ones refused when they are parsed, can share them.
    async fn fast_slow_parity_between(
        [fast_ctx, slow_ctx]: &[TestContext; 2],
        method: Version,
        store: GenesisFork,
        case: &str,
        params: Vec<Value>,
        retried: bool,
    ) -> (Value, Vec<H256>) {
        let single = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 7,
            "method": method.method(),
            "params": params,
        })
        .to_string();
        let batch = format!("[{single}]");
        let fast = auth_value(fast_ctx, single, true).await;
        let slow = auth_value(slow_ctx, batch, true).await;
        assert!(
            fast.took_permit,
            "{method:?} on a {store:?} store, {case}: the single request missed the fast path"
        );
        assert!(
            !slow.took_permit,
            "{method:?} on a {store:?} store, {case}: the batch took the fast path"
        );
        // A V3 or V4 single goes through the streaming parser. Parameters the caller says
        // are malformed must go to the raw retry; well-formed ones, which get a payload
        // status, must be parsed in one pass; an error the handler raises after parsing
        // may come from either. V5 has no streaming parser, and a batch never streams.
        let paths = (fast.single_pass_hits, fast.fallback_retries);
        let expected: &[(u64, u64)] = if matches!(method, Version::V5) {
            &[(0, 0)]
        } else if retried {
            &[(0, 1)]
        } else if fast.response.get("result").is_some() {
            &[(1, 0)]
        } else {
            &[(1, 0), (0, 1)]
        };
        assert!(
            expected.contains(&paths),
            "{method:?} on a {store:?} store, {case}: (single-pass hits, raw retries) = {paths:?}, expected one of {expected:?}: {}",
            fast.response
        );
        assert_eq!(
            (slow.single_pass_hits, slow.fallback_retries),
            (0, 0),
            "{method:?} on a {store:?} store, {case}: the batch went through the streaming parser"
        );
        assert_eq!(
            slow.response,
            Value::Array(vec![fast.response.clone()]),
            "{method:?} on a {store:?} store, {case}: the fast path and the standard handler disagree"
        );
        assert_eq!(
            fast.bad_blocks, slow.bad_blocks,
            "{method:?} on a {store:?} store, {case}: the paths record different bad blocks"
        );
        (fast.response, fast.bad_blocks)
    }

    /// For `engine_newPayloadV3`, `V4` and `V5`, the fast path a single Auth-RPC request
    /// takes and the standard handler a batch of one takes give the same answer to the
    /// same parameters: a valid payload, the payload as a positional JSON array (rejected
    /// with -32602 on both), each optional field `null` and absent, a `"0x"` block access
    /// list, and one parameter too few or too many.
    #[tokio::test]
    async fn new_payload_fast_path_and_standard_handler_agree() {
        for version in [Version::V3, Version::V4, Version::V5] {
            let (block, bal, requests) = version_block(version, 2).await;
            let payload = ExecutionPayload::from_block(block.clone(), bal);
            let object = serde_json::json!(payload);

            let response =
                fast_slow_parity(version, "valid", version.params(object.clone(), &requests)).await;
            assert_valid(&response, &block);

            let response = fast_slow_parity_retried(
                version,
                "positional payload",
                version.params(positional(&payload), &requests),
            )
            .await;
            assert_eq!(response["error"]["code"], -32602, "{version:?}: {response}");

            for field in [
                "withdrawals",
                "blobGasUsed",
                "excessBlobGas",
                "slotNumber",
                "blockAccessList",
            ] {
                let mut with_null = object.clone();
                with_null[field] = Value::Null;
                fast_slow_parity(
                    version,
                    &format!("{field} null"),
                    version.params(with_null, &requests),
                )
                .await;
                let mut absent = object.clone();
                absent.as_object_mut().unwrap().remove(field);
                fast_slow_parity(
                    version,
                    &format!("{field} absent"),
                    version.params(absent, &requests),
                )
                .await;
            }

            let mut empty_bal = object.clone();
            empty_bal["blockAccessList"] = "0x".into();
            fast_slow_parity(
                version,
                "\"0x\" block access list",
                version.params(empty_bal, &requests),
            )
            .await;

            let mut too_few = version.params(object.clone(), &requests);
            too_few.pop();
            let response = fast_slow_parity_retried(version, "one param too few", too_few).await;
            assert_eq!(response["error"]["code"], -32602, "{version:?}: {response}");

            let mut too_many = version.params(object.clone(), &requests);
            too_many.push(Value::Null);
            let response = fast_slow_parity_retried(version, "one param too many", too_many).await;
            assert_eq!(response["error"]["code"], -32602, "{version:?}: {response}");
        }
    }

    /// Told when the held commit is reached, waited on to release it, and told when the
    /// held batch landed.
    type HeldCommit = (
        tokio::sync::oneshot::Sender<()>,
        std::sync::mpsc::Receiver<()>,
        tokio::sync::oneshot::Sender<()>,
    );

    /// Holds the commit of the next write batch that touches `CANONICAL_BLOCK_HASHES`,
    /// once armed, until the test releases it, and says when that batch landed.
    #[derive(Debug, Default)]
    struct HeldCanonicalWrite {
        hold: std::sync::Mutex<Option<HeldCommit>>,
    }

    /// An in-memory backend that holds the commit of an armed forkchoice write. The
    /// in-memory batch applies at commit, as RocksDB's does, so the held write is not
    /// visible before it is released.
    #[derive(Debug)]
    struct HeldCanonicalBackend {
        inner: ethrex_storage::backend::in_memory::InMemoryBackend,
        state: Arc<HeldCanonicalWrite>,
    }

    struct HeldCanonicalBatch {
        inner: Box<dyn ethrex_storage::api::StorageWriteBatch + 'static>,
        state: Arc<HeldCanonicalWrite>,
        writes_canonical: bool,
    }

    impl ethrex_storage::api::StorageWriteBatch for HeldCanonicalBatch {
        fn put_batch(
            &mut self,
            table: &'static str,
            batch: Vec<(Vec<u8>, Vec<u8>)>,
        ) -> Result<(), StoreError> {
            self.writes_canonical |= table == ethrex_storage::api::tables::CANONICAL_BLOCK_HASHES;
            self.inner.put_batch(table, batch)
        }

        fn delete(&mut self, table: &'static str, key: &[u8]) -> Result<(), StoreError> {
            self.inner.delete(table, key)
        }

        fn delete_range(
            &mut self,
            table: &'static str,
            start: &[u8],
            end: &[u8],
        ) -> Result<(), StoreError> {
            self.inner.delete_range(table, start, end)
        }

        fn merge(
            &mut self,
            table: &'static str,
            key: &[u8],
            operand: &[u8],
        ) -> Result<(), StoreError> {
            self.inner.merge(table, key, operand)
        }

        fn commit(&mut self) -> Result<(), StoreError> {
            let hold = if self.writes_canonical {
                self.state.hold.lock().unwrap().take()
            } else {
                None
            };
            let landed = hold.map(|(entered, release, landed)| {
                let _ = entered.send(());
                let _ = release.recv();
                landed
            });
            self.inner.commit()?;
            if let Some(landed) = landed {
                let _ = landed.send(());
            }
            Ok(())
        }
    }

    impl ethrex_storage::api::StorageBackend for HeldCanonicalBackend {
        fn clear_table(&self, table: &'static str) -> Result<(), StoreError> {
            self.inner.clear_table(table)
        }

        fn begin_read(&self) -> Result<Arc<dyn ethrex_storage::api::StorageReadView>, StoreError> {
            self.inner.begin_read()
        }

        fn begin_write(
            &self,
        ) -> Result<Box<dyn ethrex_storage::api::StorageWriteBatch + 'static>, StoreError> {
            Ok(Box::new(HeldCanonicalBatch {
                inner: self.inner.begin_write()?,
                state: Arc::clone(&self.state),
                writes_canonical: false,
            }))
        }

        fn begin_locked(
            &self,
            table_name: &'static str,
        ) -> Result<Box<dyn ethrex_storage::api::StorageLockedView + 'static>, StoreError> {
            self.inner.begin_locked(table_name)
        }

        fn create_checkpoint(&self, path: &std::path::Path) -> Result<(), StoreError> {
            self.inner.create_checkpoint(path)
        }

        fn flush(&self) -> Result<(), StoreError> {
            self.inner.flush()
        }
    }

    /// A store on the `execution-api.json` genesis over a [`HeldCanonicalBackend`], with a
    /// payload for a child of a stored parent whose state is missing (see
    /// [`child_of_a_parent_without_state`]), and a forkchoice update to that parent started
    /// and held at its commit. Returns the store, the payload, the update's task, the sender
    /// that releases the commit, and the receiver told when it landed.
    async fn stash_with_held_forkchoice_to_its_parent() -> (
        Store,
        ExecutionPayload,
        tokio::task::JoinHandle<Result<(), StoreError>>,
        std::sync::mpsc::Sender<()>,
        tokio::sync::oneshot::Receiver<()>,
    ) {
        use ethrex_common::types::Genesis;

        let (block, _) = prague_block_and_store().await;
        let held = Arc::new(HeldCanonicalWrite::default());
        let backend = HeldCanonicalBackend {
            inner: ethrex_storage::backend::in_memory::InMemoryBackend::open().unwrap(),
            state: Arc::clone(&held),
        };
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::from_backend_for_test(Arc::new(backend), dir.path()).unwrap();
        let genesis_path = std::path::Path::new(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../../fixtures/genesis/execution-api.json"
        ));
        store
            .add_initial_state(Genesis::try_from(genesis_path).expect("load genesis"))
            .await
            .expect("genesis");
        let child = child_of_a_parent_without_state(&store, &block, None).await;
        let (parent_number, parent_hash) = (child.block_number - 1, child.parent_hash);

        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let (landed_tx, landed_rx) = tokio::sync::oneshot::channel();
        *held.hold.lock().unwrap() = Some((entered_tx, release_rx, landed_tx));
        let update_store = store.clone();
        let update = tokio::spawn(async move {
            update_store
                .forkchoice_update(
                    vec![(parent_number, parent_hash)],
                    parent_number,
                    parent_hash,
                    None,
                    None,
                )
                .await
        });
        entered_rx
            .await
            .expect("the forkchoice write reaches its commit");
        assert_ne!(
            store.get_latest_block_header().hash(),
            parent_hash,
            "the in-memory head does not move before the commit succeeds"
        );
        (store, child, update, release_tx, landed_rx)
    }

    /// Sends `child` through `engine_newPayloadV4` and returns its status.
    async fn send_v4(ctx: &RpcApiContext, child: &ExecutionPayload) -> Value {
        let params = Some(vec![
            serde_json::json!(child),
            serde_json::json!(Vec::<H256>::new()),
            serde_json::json!(H256::zero()),
            serde_json::json!(Vec::<EncodedRequests>::new()),
        ]);
        NewPayloadV4Request::parse(&raw_params(&params))
            .expect("parse")
            .handle(ctx.clone())
            .await
            .expect("newPayload answers")
    }

    /// A payload stashed because its parent's state is missing is answered against the
    /// durable head synchronized with the FCU commit seqlock. While a forkchoice update
    /// making the payload's parent the head is held mid-commit, the in-memory head has not
    /// moved yet, and a concurrent `newPayload` waits for the commit to settle rather than
    /// observing an unconfirmed head; once the commit lands, it answers SYNCING.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn stash_status_uses_the_durable_head_not_a_pending_forkchoice() {
        let (store, child, update, release, _landed) =
            stash_with_held_forkchoice_to_its_parent().await;
        let ctx = default_context_with_storage(store.clone()).await;

        assert_ne!(
            store.canonical_head_snapshot().1.hash(),
            child.parent_hash,
            "the committed-head snapshot does not advance before commit"
        );

        let inflight_ctx = ctx.clone();
        let inflight_child = child.clone();
        let inflight = tokio::spawn(async move { send_v4(&inflight_ctx, &inflight_child).await });

        release.send(()).unwrap();
        update
            .await
            .unwrap()
            .expect("the forkchoice update commits");
        let committed = inflight.await.unwrap();
        assert_eq!(committed["status"], "SYNCING", "{committed}");
    }

    /// For a forkchoice update whose caller is dropped while its write is held, the
    /// commit-owned blocking task still commits AND publishes the committed-head snapshot
    /// and in-memory head, and `newPayload` for a child of that head answers SYNCING.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn stash_status_uses_the_durable_head_after_a_dropped_forkchoice() {
        let (store, child, update, release, landed) =
            stash_with_held_forkchoice_to_its_parent().await;
        let ctx = default_context_with_storage(store.clone()).await;

        update.abort();
        assert!(update.await.unwrap_err().is_cancelled());
        release.send(()).unwrap();
        landed
            .await
            .expect("the dropped update's write still lands");

        let response = send_v4(&ctx, &child).await;
        assert_eq!(response["status"], "SYNCING", "{response}");
        assert_eq!(
            store.canonical_head_snapshot().1.hash(),
            child.parent_hash,
            "commit-owned publication updates the committed-head snapshot even after caller drop"
        );
        assert_eq!(
            store.get_latest_block_header().hash(),
            child.parent_hash,
            "commit-owned publication updates the in-memory head even after caller drop"
        );
    }

    /// `payload` with `tx` appended to its transactions, encoded as the engine API sends it.
    fn with_transaction(payload: &Value, tx: &ethrex_common::types::Transaction) -> Value {
        let mut payload = payload.clone();
        payload["transactions"]
            .as_array_mut()
            .unwrap()
            .push(serde_json::json!(
                crate::types::payload::EncodedTransaction(Bytes::from(
                    tx.encode_canonical_to_vec()
                ))
            ));
        payload
    }

    /// The `validationError` of an INVALID payload status, after checking it is one.
    fn invalid_reason(response: &Value) -> String {
        assert_eq!(response["result"]["status"], "INVALID", "{response}");
        response["result"]["validationError"]
            .as_str()
            .unwrap_or_default()
            .to_owned()
    }

    /// `response` is VALID with `block` as the latest valid hash.
    fn assert_valid(response: &Value, block: &Block) {
        assert_eq!(response["result"]["status"], "VALID", "{response}");
        assert_eq!(
            response["result"]["latestValidHash"],
            serde_json::json!(block.hash()),
            "{response}"
        );
    }

    /// `block` with its state root replaced, rehashed so that it passes the block hash
    /// check and is only found invalid by executing it.
    fn with_wrong_state_root(block: &Block) -> Block {
        let mut header = block.header.clone();
        header.state_root = H256::repeat_byte(0x5e);
        header.hash = Default::default();
        Block::new(header, block.body.clone())
    }

    const BLOB_HASH_MISMATCH: &str = "Invalid blob_versioned_hashes";
    const BLOCK_HASH_MISMATCH: &str = "Invalid block hash";
    const UNSUPPORTED_FORK: i64 = -38005;

    /// For `engine_newPayloadV3` and `V4`, the fast path and the standard handler also
    /// agree on the parameters after the payload, on blocks found invalid only by
    /// executing them, and on the fork: expected blob versioned hashes that are malformed,
    /// not a list, `null`, or a list other than the one the payload's blob transaction
    /// carries (missing, reordered, extra); a parent beacon block root that is malformed,
    /// `null`, another well-formed root than the block's, or a nonzero root the block
    /// does commit to; for V4, execution requests that are `null`, `"0x"`, empty, out of
    /// order, or well formed but not the block's; a block large enough for the header
    /// lookup; and a block with a wrong state root, which both paths record as bad.
    #[tokio::test]
    async fn new_payload_v3_v4_fast_path_and_standard_handler_agree_on_hashes_and_roots() {
        use ethrex_common::types::{EIP4844Transaction, Transaction};

        for version in [Version::V3, Version::V4] {
            let (block, _, requests) = version_block(version, 2).await;
            let object = serde_json::json!(ExecutionPayload::from_block(block.clone(), None));
            let params = |hashes: Value, root: Value| {
                let mut params = version.params(object.clone(), &requests);
                params[1] = hashes;
                params[2] = root;
                params
            };
            let zero_root = serde_json::json!(H256::zero());
            let no_hashes = serde_json::json!(Vec::<H256>::new());

            // The well-formed request the cases below change one thing of.
            let response = fast_slow_parity(
                version,
                "valid",
                params(no_hashes.clone(), zero_root.clone()),
            )
            .await;
            assert_valid(&response, &block);

            // Expected blob versioned hashes the parser rejects.
            for (case, hashes) in [
                ("hashes null", Value::Null),
                ("hashes \"0x\"", "0x".into()),
                ("hashes an object", serde_json::json!({})),
                (
                    "hashes a single hash, not a list",
                    serde_json::json!(H256::repeat_byte(1)),
                ),
                ("hash too short", serde_json::json!(["0x01"])),
                (
                    "hash too long",
                    serde_json::json!([format!("0x{}", "11".repeat(33))]),
                ),
                (
                    "hash not hex",
                    serde_json::json!([format!("0x{}", "zz".repeat(32))]),
                ),
            ] {
                let response =
                    fast_slow_parity(version, case, params(hashes, zero_root.clone())).await;
                assert_eq!(
                    response["error"]["code"], -32602,
                    "{version:?} {case}: {response}"
                );
            }

            // A well-formed hash the block's transactions do not carry.
            let response = fast_slow_parity(
                version,
                "an unexpected hash",
                params(serde_json::json!([H256::repeat_byte(1)]), zero_root.clone()),
            )
            .await;
            assert_eq!(invalid_reason(&response), BLOB_HASH_MISMATCH, "{version:?}");

            // A blob transaction carrying hashes `a` and `b`, appended to the payload. The
            // block hash no longer matches, so a request whose hashes pass the blob check
            // is then rejected by the block hash check.
            let (a, b) = (H256::repeat_byte(0xa1), H256::repeat_byte(0xb2));
            let blob_tx = Transaction::EIP4844Transaction(EIP4844Transaction {
                chain_id: 1,
                nonce: 9,
                gas: 21_000,
                to: ethrex_common::Address::repeat_byte(0x42),
                blob_versioned_hashes: vec![a, b],
                ..Default::default()
            });
            let with_blob = with_transaction(&object, &blob_tx);
            let blob_params = |hashes: Vec<H256>| {
                let mut params = version.params(with_blob.clone(), &requests);
                params[1] = serde_json::json!(hashes);
                params
            };
            let response =
                fast_slow_parity(version, "blob hashes match", blob_params(vec![a, b])).await;
            assert!(
                invalid_reason(&response).starts_with(BLOCK_HASH_MISMATCH),
                "{version:?}: {response}"
            );
            for (case, hashes) in [
                ("blob hashes reordered", vec![b, a]),
                ("blob hash missing", vec![a]),
                ("blob hashes none", vec![]),
                ("blob hash extra", vec![a, b, a]),
            ] {
                let response = fast_slow_parity(version, case, blob_params(hashes)).await;
                assert_eq!(
                    invalid_reason(&response),
                    BLOB_HASH_MISMATCH,
                    "{version:?} {case}"
                );
            }

            // Parent beacon block roots the parser rejects.
            for (case, root) in [
                ("root null", Value::Null),
                ("root \"0x\"", "0x".into()),
                ("root too short", "0x01".into()),
                ("root too long", format!("0x{}", "00".repeat(33)).into()),
                ("root a number", serde_json::json!(0)),
                ("root a list", serde_json::json!([H256::zero()])),
            ] {
                let response =
                    fast_slow_parity(version, case, params(no_hashes.clone(), root)).await;
                assert_eq!(
                    response["error"]["code"], -32602,
                    "{version:?} {case}: {response}"
                );
            }

            // A well-formed root other than the one the block was built with: the header
            // the node rebuilds hashes differently.
            let response = fast_slow_parity(
                version,
                "a different root",
                params(no_hashes.clone(), serde_json::json!(H256::repeat_byte(1))),
            )
            .await;
            assert!(
                invalid_reason(&response).starts_with(BLOCK_HASH_MISMATCH),
                "{version:?}: {response}"
            );

            // A nonzero root the block was built with, which its execution stores through
            // the beacon roots contract.
            let root = H256::repeat_byte(0xbe);
            let (rooted, _, rooted_requests) = fork_block(version.genesis(), 2, root).await;
            let rooted_object =
                serde_json::json!(ExecutionPayload::from_block(rooted.clone(), None));
            let mut rooted_params = version.params(rooted_object, &rooted_requests);
            rooted_params[2] = serde_json::json!(root);
            let response = fast_slow_parity(version, "a nonzero root", rooted_params).await;
            assert_valid(&response, &rooted);

            // A block large enough for the fast path to look its header up concurrently.
            let pooled_count = MIN_TRANSACTIONS_FOR_PAYLOAD_POOL as u64 + 8;
            let (pooled, _, pooled_requests) =
                fork_block(version.genesis(), pooled_count, H256::zero()).await;
            let pooled_object =
                serde_json::json!(ExecutionPayload::from_block(pooled.clone(), None));
            let response = fast_slow_parity(
                version,
                "a block with a header lookup that misses",
                version.params(pooled_object, &pooled_requests),
            )
            .await;
            assert_valid(&response, &pooled);

            // The same lookup finding the header. The block and its parent are canonical
            // but were never executed here, so the parent's state is missing: a node that
            // finds the header answers VALID, as for a block below a snap-sync pivot,
            // while one that misses it can only store the block and, the block's parent
            // not being the head, answer ACCEPTED. A fast
            // path that dropped or misdirected its lookup would disagree.
            let (parent, known, known_requests) =
                fork_block_on_a_child(version.genesis(), pooled_count).await;
            let known_object = serde_json::json!(ExecutionPayload::from_block(known.clone(), None));
            let (response, _) = fast_slow_parity_with(
                version,
                version.genesis(),
                &[parent, known.clone()],
                "a block with a header lookup that finds it",
                version.params(known_object, &known_requests),
                false,
            )
            .await;
            assert_valid(&response, &known);

            // A block found invalid only by executing it, which both paths record as bad.
            let bad = with_wrong_state_root(&block);
            let bad_object = serde_json::json!(ExecutionPayload::from_block(bad.clone(), None));
            let (response, bad_blocks) = fast_slow_parity_on(
                version,
                version.genesis(),
                "a wrong state root",
                version.params(bad_object, &requests),
            )
            .await;
            // Exactly the state-root check, not some earlier execution failure that
            // also records the block as bad.
            let reason = invalid_reason(&response);
            assert!(
                reason.contains(
                    &ethrex_common::errors::InvalidBlockError::StateRootMismatch.to_string()
                ),
                "{version:?}: {response}"
            );
            assert_eq!(bad_blocks, vec![bad.hash()], "{version:?}: {response}");

            // Execution requests, for V4.
            if matches!(version, Version::V4) {
                for (case, execution_requests) in [
                    ("requests null", Value::Null),
                    ("requests \"0x\"", "0x".into()),
                    ("requests an object", serde_json::json!({})),
                    ("request empty", serde_json::json!(["0x"])),
                    (
                        "request with a type and no data",
                        serde_json::json!(["0x00"]),
                    ),
                    (
                        "requests out of order",
                        serde_json::json!(["0x01aa", "0x00bb"]),
                    ),
                    ("requests repeated", serde_json::json!(["0x00aa", "0x00bb"])),
                ] {
                    let mut params = version.params(object.clone(), &requests);
                    params[3] = execution_requests;
                    let response = fast_slow_parity(version, case, params).await;
                    assert_eq!(response["error"]["code"], -32602, "V4 {case}: {response}");
                }

                // Well-formed, ordered requests the block does not commit to: both paths
                // accept and hash them, and the rebuilt header no longer matches.
                let mut params = version.params(object.clone(), &requests);
                params[3] = serde_json::json!(["0x00aa", "0x01bb", "0x02cc"]);
                let response = fast_slow_parity(version, "requests not the block's", params).await;
                assert!(
                    invalid_reason(&response).starts_with(BLOCK_HASH_MISMATCH),
                    "V4: {response}"
                );
            }
        }
    }

    /// `engine_newPayloadV3` and `V4` payloads sent to a store in a fork the method does
    /// not serve get the same answer from both paths: -38005 for V3 on Prague, Osaka and
    /// Amsterdam and for V4 on Cancun and Amsterdam, and VALID for V4 on Prague. A V5
    /// payload keeps its block access list and slot number, which V3 and V4 reject first
    /// with -32602, so it is also sent without its V5 fields.
    #[tokio::test]
    async fn new_payload_v3_v4_fast_path_and_standard_handler_agree_on_forks() {
        let (prague, _, prague_requests) = fork_block(GenesisFork::Prague, 2, H256::zero()).await;
        let object = serde_json::json!(ExecutionPayload::from_block(prague.clone(), None));
        let (response, _) = fast_slow_parity_on(
            Version::V4,
            GenesisFork::Prague,
            "a Prague payload",
            Version::V4.params(object, &prague_requests),
        )
        .await;
        assert_valid(&response, &prague);

        for (method, fork) in [
            (Version::V3, GenesisFork::Prague),
            (Version::V3, GenesisFork::Osaka),
            (Version::V3, GenesisFork::Amsterdam),
            (Version::V4, GenesisFork::Cancun),
            (Version::V4, GenesisFork::Amsterdam),
        ] {
            let (block, bal, requests) = fork_block(fork, 2, H256::zero()).await;
            let object = serde_json::json!(ExecutionPayload::from_block(block, bal));
            let amsterdam = matches!(fork, GenesisFork::Amsterdam);

            let case = format!("a {fork:?} payload");
            let (response, _) = fast_slow_parity_on(
                method,
                fork,
                &case,
                method.params(object.clone(), &requests),
            )
            .await;
            let expected = if amsterdam { -32602 } else { UNSUPPORTED_FORK };
            assert_eq!(
                response["error"]["code"], expected,
                "{method:?} {case}: {response}"
            );

            if amsterdam {
                let mut stripped = object.clone();
                stripped.as_object_mut().unwrap().remove("blockAccessList");
                stripped.as_object_mut().unwrap().remove("slotNumber");
                let case = format!("a {fork:?} payload without V5 fields");
                let (response, _) =
                    fast_slow_parity_on(method, fork, &case, method.params(stripped, &requests))
                        .await;
                assert_eq!(
                    response["error"]["code"], UNSUPPORTED_FORK,
                    "{method:?} {case}: {response}"
                );
            }
        }
    }

    /// A request with two invalid parameters, a non-hex transaction and null blob hashes,
    /// gets the same -32602 answer from both paths: the standard handler decodes the
    /// payload's transactions when it parses the payload, and the fast path's raw retry,
    /// which the streaming parser hands the request to, gives a bad transaction the same
    /// precedence, so both name `payload`.
    #[tokio::test]
    async fn new_payload_v3_v4_paths_agree_on_which_bad_param_they_report() {
        for version in [Version::V3, Version::V4] {
            let (block, _, requests) = version_block(version, 2).await;
            let mut object = serde_json::json!(ExecutionPayload::from_block(block, None));
            object["transactions"][0] = "0xzz".into();
            let mut params = version.params(object, &requests);
            params[1] = Value::Null;
            let response =
                fast_slow_parity_retried(version, "non-hex transaction and null hashes", params)
                    .await;
            assert_eq!(response["error"]["code"], -32602, "{version:?}: {response}");
            assert!(
                response["error"]["message"]
                    .as_str()
                    .is_some_and(|message| message.contains("payload")),
                "{version:?}: {response}"
            );
        }
    }

    /// A range starting at the last block number ends past `u64::MAX`; it is cut at the
    /// latest known block, which leaves nothing to return and no trailing nulls
    /// (execution-apis shanghai.md and amsterdam.md, engine_getPayloadBodiesByRange).
    #[tokio::test]
    async fn get_payload_bodies_by_range_starting_at_u64_max_returns_no_bodies() {
        let ctx = default_context_with_storage(genesis_store().await).await;
        let params = Some(vec![
            serde_json::json!("0xffffffffffffffff"),
            serde_json::json!("0x2"),
        ]);

        let v1 = GetPayloadBodiesByRangeV1Request::parse(&raw_params(&params))
            .expect("parse")
            .handle(ctx.clone())
            .await
            .expect("handle");
        assert_eq!(v1, serde_json::json!([]));

        let v2 = GetPayloadBodiesByRangeV2Request::parse(&raw_params(&params))
            .expect("parse")
            .handle(ctx.clone())
            .await
            .expect("handle");
        assert_eq!(v2, serde_json::json!([]));
    }

    /// `engine_newPayloadV2` serves payloads before Cancun only: from the Cancun timestamp
    /// on it answers `-38005: Unsupported fork` (execution-apis cancun.md, "Update the
    /// methods of previous forks"), whether the payload has the V2 shape or the V3 one.
    #[tokio::test]
    async fn new_payload_v2_rejects_cancun_timestamps_with_unsupported_fork() {
        // execution-api.json activates Cancun at timestamp 0.
        let ctx = default_context_with_storage(genesis_store().await).await;
        let v2_shape = ExecutionPayload {
            timestamp: 12,
            blob_gas_used: None,
            excess_blob_gas: None,
            ..v4_payload()
        };
        let v3_shape = ExecutionPayload {
            timestamp: 12,
            ..v4_payload()
        };

        for payload in [v2_shape, v3_shape] {
            let params = Some(vec![serde_json::json!(payload)]);
            let err = NewPayloadV2Request::parse(&raw_params(&params))
                .expect("parse")
                .handle(ctx.clone())
                .await
                .expect_err("a Cancun payload is not a V2 concern");
            assert!(matches!(err, RpcErr::UnsupportedFork(_)), "{err:?}");
        }
    }

    /// The Auth-RPC response to the Engine API call `method(params)` on a fresh
    /// `l1-bal.json` store (with or without Amsterdam), after checking that the fast path
    /// and the standard handler give the same answer.
    async fn engine_response_on_both_paths(
        method: &str,
        params: &[Value],
        amsterdam: bool,
    ) -> Value {
        let body = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 7,
            "method": method,
            "params": params,
        })
        .to_string();
        let (standard, _) = auth_response(&body, amsterdam, false).await;
        let (fast, _) = auth_response(&body, amsterdam, true).await;
        let standard: Value = serde_json::from_slice(&standard).unwrap();
        let fast: Value = serde_json::from_slice(&fast).unwrap();
        assert_eq!(standard, fast, "{method}");
        standard
    }

    /// newPayload V3, V4 and V5 check the fork (-38005) and the payload fields (-32602)
    /// before they decode the transactions or the block access list, so a payload that
    /// fails one of those checks is answered with that error, not with an INVALID status
    /// for content it never had to decode (execution-apis cancun.md,
    /// engine_newPayloadV3, points 1 and 2; amsterdam.md, engine_newPayloadV5, points 1
    /// to 3).
    #[tokio::test]
    async fn new_payload_answers_fork_and_field_errors_before_undecodable_content() {
        let with_undecodable_transaction = |payload: ExecutionPayload| {
            let mut payload = serde_json::json!(ExecutionPayload {
                timestamp: 12,
                ..payload
            });
            // Hex, but no transaction: a typed-transaction byte with nothing after it.
            payload["transactions"] = serde_json::json!(["0x02"]);
            payload
        };
        let no_requests = serde_json::json!(Vec::<EncodedRequests>::new());
        let tail = [
            serde_json::json!(Vec::<H256>::new()),
            serde_json::json!(H256::zero()),
        ];

        // Without Amsterdam the chain is at Osaka, so V3 is the wrong version.
        let v3 = with_undecodable_transaction(v4_payload());
        let response = engine_response_on_both_paths(
            "engine_newPayloadV3",
            &[v3, tail[0].clone(), tail[1].clone()],
            false,
        )
        .await;
        assert_eq!(response["error"]["code"], -38005, "{response}");

        // V4 is the right version there, but the payload misses blobGasUsed.
        let mut v4 = with_undecodable_transaction(v4_payload());
        v4.as_object_mut().unwrap().remove("blobGasUsed");
        let response = engine_response_on_both_paths(
            "engine_newPayloadV4",
            &[v4, tail[0].clone(), tail[1].clone(), no_requests.clone()],
            false,
        )
        .await;
        assert_eq!(response["error"]["code"], -32602, "{response}");

        // V5 before Amsterdam, with an undecodable transaction or block access list.
        let v5 = with_undecodable_transaction(v5_payload());
        let mut v5_undecodable_list = serde_json::json!(ExecutionPayload {
            timestamp: 12,
            ..v5_payload()
        });
        v5_undecodable_list["blockAccessList"] = serde_json::json!("0x01");
        for payload in [v5, v5_undecodable_list.clone()] {
            let response = engine_response_on_both_paths(
                "engine_newPayloadV5",
                &[
                    payload,
                    tail[0].clone(),
                    tail[1].clone(),
                    no_requests.clone(),
                ],
                false,
            )
            .await;
            assert_eq!(response["error"]["code"], -38005, "{response}");
        }

        // V5 at Amsterdam with an undecodable block access list and no slotNumber.
        v5_undecodable_list
            .as_object_mut()
            .unwrap()
            .remove("slotNumber");
        let response = engine_response_on_both_paths(
            "engine_newPayloadV5",
            &[
                v5_undecodable_list,
                tail[0].clone(),
                tail[1].clone(),
                no_requests,
            ],
            true,
        )
        .await;
        assert_eq!(response["error"]["code"], -32602, "{response}");
    }

    /// engine_newPayloadV5 checks the fork (-38005) before the presence of the block access
    /// list (-32602), so a payload from before Amsterdam, which has no list, is answered that
    /// the fork is wrong (execution-apis amsterdam.md, engine_newPayloadV5, points 1 and 2).
    /// A list given as `null` is a missing one. The other payload fields are still checked
    /// first.
    #[tokio::test]
    async fn new_payload_v5_answers_an_unsupported_fork_before_a_missing_block_access_list() {
        let absent = {
            let mut payload = serde_json::json!(ExecutionPayload {
                timestamp: 12,
                ..v5_payload()
            });
            payload.as_object_mut().unwrap().remove("blockAccessList");
            payload
        };
        let mut null = absent.clone();
        null["blockAccessList"] = Value::Null;
        let params = |payload: &Value| {
            [
                payload.clone(),
                serde_json::json!(Vec::<H256>::new()),
                serde_json::json!(H256::zero()),
                serde_json::json!(Vec::<EncodedRequests>::new()),
            ]
        };

        for (payload, amsterdam, code) in [
            (&absent, false, -38005),
            (&absent, true, -32602),
            (&null, false, -38005),
            (&null, true, -32602),
        ] {
            let response =
                engine_response_on_both_paths("engine_newPayloadV5", &params(payload), amsterdam)
                    .await;
            assert_eq!(
                response["error"]["code"], code,
                "Amsterdam {amsterdam}, {payload}: {response}"
            );
        }

        for field in ["withdrawals", "blobGasUsed", "excessBlobGas", "slotNumber"] {
            let mut payload = absent.clone();
            payload.as_object_mut().unwrap().remove(field);
            let response =
                engine_response_on_both_paths("engine_newPayloadV5", &params(&payload), false)
                    .await;
            assert_eq!(
                response["error"]["code"], -32602,
                "without {field}: {response}"
            );
        }
    }

    /// The raw-body path answers a V5 payload for an unsupported fork itself, without
    /// decoding or hashing its block access list or its transactions: content that decodes
    /// to nothing does not stop that answer, while on Amsterdam the same list is what keeps
    /// the request off the fast path. Text that is not hex is still left to the standard
    /// handler, which answers -32602 when it parses the request.
    #[tokio::test]
    async fn raw_new_payload_v5_answers_an_unsupported_fork_before_decoding() {
        let osaka = amsterdam_store(false).await.get_chain_config();
        let amsterdam = amsterdam_store(true).await.get_chain_config();
        let block_hash = H256::repeat_byte(0x6e);
        let request = |block_access_list: &str, transaction: &str| {
            let mut payload = serde_json::json!(ExecutionPayload {
                timestamp: 12,
                block_hash,
                ..v5_payload()
            });
            payload["blockAccessList"] = block_access_list.into();
            payload["transactions"] = serde_json::json!([transaction]);
            new_payload_v5_body(&payload, &[])
        };
        let read = |(body, ranges): &(String, Vec<Range<usize>>), chain_config: &ChainConfig| {
            well_formed_new_payload_v5(body, ranges, &Arc::default(), chain_config)
                .map(|parts| parts.map(|_| ()))
        };

        // "0x01" is no RLP list and "0x02" is a transaction type with nothing after it.
        let undecodable = request("0x01", "0x02");
        assert!(matches!(
            read(&undecodable, &osaka),
            Some(Err(RpcErr::UnsupportedFork(_)))
        ));
        assert!(read(&undecodable, &amsterdam).is_none());

        // A list given as `null` is missing: the same answer, given without the standard
        // handler too.
        let (body, _) = &undecodable;
        let null = body.replace(r#""blockAccessList":"0x01""#, r#""blockAccessList":null"#);
        assert_ne!(&null, body);
        let mut params = serde_json::from_str::<Value>(&null).unwrap()["params"].take();
        let null = new_payload_v5_body(&params[0].take(), &[]);
        assert!(matches!(
            read(&null, &osaka),
            Some(Err(RpcErr::UnsupportedFork(_)))
        ));
        assert!(read(&null, &amsterdam).is_none());

        for not_hex in [
            request("0xzz", "0x02"),
            request("0x1", "0x02"),
            request("01", "0x02"),
            request("0xc0", "0xzz"),
            request("0xc0", "0x2"),
        ] {
            assert!(read(&not_hex, &osaka).is_none(), "{}", not_hex.0);
            let (standard, _) = auth_response(&not_hex.0, false, false).await;
            let (fast, _) = auth_response(&not_hex.0, false, true).await;
            assert_eq!(standard, fast, "{}", not_hex.0);
            let response: Value = serde_json::from_slice(&fast).unwrap();
            assert_eq!(response["error"]["code"], -32602, "{response}");
        }

        // The request still counts as receiving its block from when its hash is read, and
        // no longer once it is answered.
        let ctx = default_context_with_storage(amsterdam_store(false).await).await;
        let in_flight = ctx.block_worker_channel.in_flight();
        let duplicate = ended_execution_with_a_duplicate_receiving(&ctx, block_hash);
        let (body, ranges) = undecodable;
        let answer =
            handle_new_payload_v5_raw_json(body, Some(ranges), body_permit(), 0, ctx.clone(), None)
                .await;
        assert!(matches!(answer, Err(RpcErr::UnsupportedFork(_))));
        assert!(matches!(
            in_flight.observe(block_hash),
            in_flight::InFlightState::Receiving { .. }
        ));
        drop(duplicate);
        assert!(!in_flight.is_receiving(block_hash));
    }

    /// `data`, fixed-width `DATA`, written in ways that are not: without its `0x`, with the
    /// prefix in upper case or repeated, and a byte short or long.
    fn malformed_fixed_data(data: &str) -> [String; 5] {
        let digits = data.strip_prefix("0x").unwrap();
        [
            digits.to_owned(),
            format!("0X{digits}"),
            format!("0x0x{digits}"),
            format!("0x{}", &digits[2..]),
            format!("0x{digits}00"),
        ]
    }

    /// `payload` with one fixed-width `DATA` member malformed, for each such member and each
    /// of [`malformed_fixed_data`], with the change it holds.
    fn payloads_with_malformed_fixed_data(payload: &Value) -> Vec<(String, Value)> {
        let fields = [
            "parentHash",
            "feeRecipient",
            "stateRoot",
            "receiptsRoot",
            "logsBloom",
            "prevRandao",
            "blockHash",
        ];
        let mut payloads = Vec::new();
        for field in fields {
            for malformed in malformed_fixed_data(payload[field].as_str().unwrap()) {
                let mut changed = payload.clone();
                changed[field] = malformed.as_str().into();
                payloads.push((format!("{field} {malformed}"), changed));
            }
        }
        payloads
    }

    /// `payload` with one withdrawal, all of whose members are on the Engine API encoding.
    fn payload_with_a_withdrawal(payload: &Value) -> Value {
        let mut payload = payload.clone();
        payload["withdrawals"] = serde_json::json!([{
            "index": "0x1",
            "validatorIndex": "0x1",
            "address": ethrex_common::Address::repeat_byte(0x1a),
            "amount": "0x1",
        }]);
        payload
    }

    /// [`payload_with_a_withdrawal`] with one member of the withdrawal malformed, for each
    /// member, with the change it holds.
    fn payloads_with_a_malformed_withdrawal(payload: &Value) -> Vec<(String, Value)> {
        let payload = payload_with_a_withdrawal(payload);
        let address = payload["withdrawals"][0]["address"].as_str().unwrap();
        let mut changes: Vec<(&str, Value)> = malformed_fixed_data(address)
            .into_iter()
            .map(|malformed| ("address", malformed.into()))
            .collect();
        for field in ["index", "validatorIndex", "amount"] {
            for malformed in ["1", "0x01", "0x0x1", "0x", ""] {
                changes.push((field, malformed.into()));
            }
            changes.push((field, 1.into()));
        }
        changes
            .into_iter()
            .map(|(field, malformed)| {
                let mut changed = payload.clone();
                changed["withdrawals"][0][field] = malformed.clone();
                (format!("withdrawal {field} {malformed}"), changed)
            })
            .collect()
    }

    /// `engine_newPayloadV1` and `V2` take the payload only as an object, not as a positional
    /// array of its members (paris.md and shanghai.md, `ExecutionPayloadV1` and `V2`), and
    /// hold its values to the encoding as the later versions do. The payload claims a hash
    /// that is not its block's, so one that is read is answered `INVALID` for it and never
    /// -32602.
    #[tokio::test]
    async fn new_payload_v1_v2_refuse_payloads_off_the_engine_api_schema() {
        let store = funded_store(|config| {
            config.cancun_time = None;
            config.prague_time = None;
            config.osaka_time = None;
            config.amsterdam_time = None;
        })
        .await;
        let ctx = default_context_with_storage(store).await;
        for (method, withdrawals) in [
            ("engine_newPayloadV1", None),
            ("engine_newPayloadV2", Some(Vec::new())),
        ] {
            let payload = ExecutionPayload {
                withdrawals,
                blob_gas_used: None,
                excess_blob_gas: None,
                ..v4_payload()
            };
            let object = serde_json::json!(payload);
            let answer = async |payload: Value| -> Value {
                let body = serde_json::json!({
                    "jsonrpc": "2.0",
                    "id": 7,
                    "method": method,
                    "params": [payload],
                });
                let response = crate::rpc::handle_authrpc_request(
                    axum::extract::State(RpcApiContext::clone(&ctx)),
                    body.to_string(),
                    None,
                    None,
                )
                .await
                .unwrap();
                let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
                    .await
                    .unwrap();
                serde_json::from_slice(&bytes).unwrap()
            };

            let mut read = vec![object.clone()];
            let mut refused = vec![("positional payload".to_owned(), positional(&payload))];
            refused.extend(payloads_with_malformed_fixed_data(&object));
            if payload.withdrawals.is_some() {
                read.push(payload_with_a_withdrawal(&object));
                refused.extend(payloads_with_a_malformed_withdrawal(&object));
            }
            for payload in read {
                let reason = invalid_reason(&answer(payload).await);
                assert!(
                    reason.starts_with(BLOCK_HASH_MISMATCH),
                    "{method}: {reason}"
                );
            }
            for (case, payload) in refused {
                let response = answer(payload).await;
                assert_eq!(
                    response["error"]["code"], -32602,
                    "{method} {case}: {response}"
                );
            }
        }
    }

    /// Each transaction and each execution request is `DATA`, each hash, address and bloom
    /// `DATA` of its width, and each number of the payload and its withdrawals a `QUANTITY`
    /// (execution-apis common.md, Encoding), for every payload version. Anything else is a
    /// malformed parameter, answered -32602 on both paths, where a more lenient decoder would
    /// go on to check the block it reads.
    #[tokio::test]
    async fn new_payload_refuses_values_off_the_engine_api_encoding() {
        for version in [Version::V3, Version::V4, Version::V5] {
            let (block, list, requests) = version_block(version, 1).await;
            let valid = serde_json::json!(ExecutionPayload::from_block(block, list));
            let genesis = version.genesis();
            let contexts = [
                context_on(genesis, &[]).await,
                context_on(genesis, &[]).await,
            ];
            let refused = async |case: String, params: Vec<Value>| {
                let (response, _) =
                    fast_slow_parity_between(&contexts, version, genesis, &case, params, true)
                        .await;
                assert_eq!(
                    response["error"]["code"], -32602,
                    "{version:?} {case}: {response}"
                );
            };

            let transaction = valid["transactions"][0].as_str().unwrap();
            let digits = transaction.strip_prefix("0x").unwrap();
            for malformed in [
                digits.to_owned(),
                format!("0x0x{digits}"),
                format!("0X{digits}"),
                format!("0x0{digits}"),
                format!("{transaction} "),
            ] {
                let mut payload = valid.clone();
                payload["transactions"][0] = malformed.as_str().into();
                let case = format!("transaction {}", &malformed[..6]);
                refused(case, version.params(payload, &requests)).await;
            }

            let mut fields = vec![
                "blockNumber",
                "gasLimit",
                "gasUsed",
                "timestamp",
                "baseFeePerGas",
                "blobGasUsed",
                "excessBlobGas",
            ];
            if matches!(version, Version::V5) {
                fields.push("slotNumber");
            }
            for field in fields {
                let digits = valid[field]
                    .as_str()
                    .and_then(|text| text.strip_prefix("0x"))
                    .unwrap_or_else(|| panic!("{version:?} {field}: {}", valid[field]));
                let number = u64::from_str_radix(digits, 16).unwrap();
                for malformed in [
                    Value::from(number),
                    digits.into(),
                    "".into(),
                    "0x".into(),
                    format!("0x0{digits}").into(),
                    format!("0x0x{digits}").into(),
                ] {
                    let mut payload = valid.clone();
                    payload[field] = malformed.clone();
                    let case = format!("{field} {malformed}");
                    refused(case, version.params(payload, &requests)).await;
                }
            }

            for (case, payload) in payloads_with_malformed_fixed_data(&valid) {
                refused(case, version.params(payload, &requests)).await;
            }

            // A well-formed withdrawal is read, and is not one the block commits to.
            let payload = payload_with_a_withdrawal(&valid);
            let params = version.params(payload, &requests);
            let response = fast_slow_parity(version, "withdrawal", params).await;
            assert!(
                invalid_reason(&response).starts_with(BLOCK_HASH_MISMATCH),
                "{version:?}: {response}"
            );
            for (case, payload) in payloads_with_a_malformed_withdrawal(&valid) {
                refused(case, version.params(payload, &requests)).await;
            }

            for malformed in malformed_fixed_data(&format!("{:#x}", H256::zero())) {
                let mut params = version.params(valid.clone(), &requests);
                params[1] = serde_json::json!([malformed]);
                refused(format!("blob versioned hash {malformed}"), params).await;

                let mut params = version.params(valid.clone(), &requests);
                params[2] = malformed.as_str().into();
                refused(format!("parent beacon block root {malformed}"), params).await;
            }

            if !matches!(version, Version::V3) {
                for malformed in ["0001", "0x0x0001", "0x001", "0X0001"] {
                    let mut params = version.params(valid.clone(), &requests);
                    params[3] = serde_json::json!([malformed]);
                    refused(format!("request {malformed}"), params).await;
                }
            }
        }
    }

    /// The base fee of a payload is a 256-bit `QUANTITY`. One that does not fit a header, and
    /// so is not the base fee its parent sets, makes an INVALID payload on both paths; one
    /// past 256 bits is a malformed parameter.
    #[tokio::test]
    async fn new_payload_answers_a_base_fee_above_64_bits_as_invalid() {
        for version in [Version::V3, Version::V4, Version::V5] {
            let (block, list, requests) = version_block(version, 1).await;
            let valid = serde_json::json!(ExecutionPayload::from_block(block, list));
            for base_fee in [
                "0x10000000000000000".to_owned(),
                format!("0x{}", "f".repeat(64)),
            ] {
                let mut payload = valid.clone();
                payload["baseFeePerGas"] = base_fee.as_str().into();
                let response =
                    fast_slow_parity(version, &base_fee, version.params(payload, &requests)).await;
                let reason = invalid_reason(&response);
                assert!(
                    reason.contains("Base fee per gas is incorrect"),
                    "{version:?} {base_fee}: {reason}"
                );
            }

            let mut payload = valid.clone();
            payload["baseFeePerGas"] = format!("0x1{}", "0".repeat(64)).into();
            let params = version.params(payload, &requests);
            let response = fast_slow_parity_retried(version, "257 bits", params).await;
            assert_eq!(response["error"]["code"], -32602, "{version:?}: {response}");
        }
    }

    /// Each transaction of a V5 payload is `DATA`. One without its `0x` or with the prefix
    /// repeated is a malformed parameter, answered -32602 through both Auth-RPC entry points:
    /// before Amsterdam too, where a payload that parses is answered that the fork is wrong,
    /// and on Amsterdam, where the hex after the prefixes would otherwise be decoded. The
    /// raw-body path leaves such a request to the standard handler.
    #[tokio::test]
    async fn new_payload_v5_answers_a_transaction_that_is_not_data_as_invalid_params() {
        // "02" is a typed-transaction byte with nothing after it: hex, but no transaction.
        for transaction in ["02", "0x0x02", "0x0x"] {
            for amsterdam in [false, true] {
                let mut payload = serde_json::json!(ExecutionPayload {
                    timestamp: 12,
                    ..v5_payload()
                });
                payload["transactions"] = serde_json::json!([transaction]);
                let (body, ranges) = new_payload_v5_body(&payload, &[]);
                let chain_config = amsterdam_store(amsterdam).await.get_chain_config();
                assert!(
                    well_formed_new_payload_v5(&body, &ranges, &Arc::default(), &chain_config)
                        .is_none(),
                    "{transaction}, Amsterdam {amsterdam}"
                );
                let (standard, _) = auth_response(&body, amsterdam, false).await;
                let (fast, _) = auth_response(&body, amsterdam, true).await;
                assert_eq!(standard, fast, "{transaction}, Amsterdam {amsterdam}");
                let response: Value = serde_json::from_slice(&fast).unwrap();
                assert_eq!(
                    response["error"]["code"], -32602,
                    "{transaction}, Amsterdam {amsterdam}: {response}"
                );
            }
        }
    }

    /// A payload with the `transactions` member twice is malformed: -32602 through both
    /// Auth-RPC entry points, before Amsterdam and on it. Its block access list does not
    /// decode, so the standard handler reads the payload a second time. Each order is sent:
    /// the last member holds a transaction that is not `DATA`, or no transaction at all.
    #[tokio::test]
    async fn new_payload_v5_answers_a_repeated_transactions_member_as_invalid_params() {
        let mut payload = serde_json::json!(ExecutionPayload {
            timestamp: 12,
            ..v5_payload()
        });
        payload["blockAccessList"] = "0x01".into();
        payload.as_object_mut().unwrap().remove("transactions");
        let payload = serde_json::to_string(&payload).unwrap();
        let other_members = payload.strip_prefix('{').unwrap();
        for not_data in ["02", "0x0x02"] {
            let malformed = format!(r#""transactions":["{not_data}"]"#);
            let empty = r#""transactions":[]"#.to_string();
            for (first, last) in [(&empty, &malformed), (&malformed, &empty)] {
                let text = format!("{{{first},{last},{other_members}");
                let (body, ranges) = new_payload_v5_body_from_text(&text, &[]);
                for amsterdam in [false, true] {
                    let chain_config = amsterdam_store(amsterdam).await.get_chain_config();
                    assert!(
                        well_formed_new_payload_v5(&body, &ranges, &Arc::default(), &chain_config)
                            .is_none(),
                        "{text}, Amsterdam {amsterdam}"
                    );
                    let (standard, _) = auth_response(&body, amsterdam, false).await;
                    let (fast, _) = auth_response(&body, amsterdam, true).await;
                    assert_eq!(standard, fast, "{text}, Amsterdam {amsterdam}");
                    let response: Value = serde_json::from_slice(&fast).unwrap();
                    assert_eq!(
                        response["error"]["code"], -32602,
                        "{text}, Amsterdam {amsterdam}: {response}"
                    );
                }
            }
        }
    }

    /// A payload with any member twice is malformed: -32602 through both Auth-RPC entry
    /// points, before Amsterdam and on it, and never a payload status. Its block access list
    /// does not decode, so the standard handler reads the payload a second time, which must
    /// still see both members. `timestamp` is sent twice with two values, the last one on
    /// Amsterdam, then each member of the payload is sent twice as it is.
    #[tokio::test]
    async fn new_payload_v5_answers_any_repeated_payload_member_as_invalid_params() {
        let mut payload = serde_json::json!(ExecutionPayload {
            timestamp: 12,
            ..v5_payload()
        });
        payload["blockAccessList"] = "0x01".into();
        let members: Vec<String> = payload
            .as_object()
            .unwrap()
            .iter()
            .map(|(key, value)| format!("{}:{value}", Value::from(key.as_str())))
            .collect();
        let all_members = members.join(",");
        let mut texts = vec![format!(r#"{{"timestamp":"0x0",{all_members}}}"#)];
        texts.extend(
            members
                .iter()
                .map(|member| format!("{{{member},{all_members}}}")),
        );
        for text in texts {
            let (body, ranges) = new_payload_v5_body_from_text(&text, &[]);
            for amsterdam in [false, true] {
                let chain_config = amsterdam_store(amsterdam).await.get_chain_config();
                assert!(
                    well_formed_new_payload_v5(&body, &ranges, &Arc::default(), &chain_config)
                        .is_none(),
                    "{text}, Amsterdam {amsterdam}"
                );
                let (standard, _) = auth_response(&body, amsterdam, false).await;
                let (fast, _) = auth_response(&body, amsterdam, true).await;
                assert_eq!(standard, fast, "{text}, Amsterdam {amsterdam}");
                let response: Value = serde_json::from_slice(&fast).unwrap();
                assert_eq!(
                    response["error"]["code"], -32602,
                    "{text}, Amsterdam {amsterdam}: {response}"
                );
                assert!(
                    response.get("result").is_none(),
                    "{text}, Amsterdam {amsterdam}: {response}"
                );
            }
        }
    }

    /// newPayload V3 and V4 check the payload fields (-32602) before the fork (-38005), so
    /// a payload for an unsupported fork that misses a required field is answered -32602,
    /// by the standard handler and on the raw-body path alike (execution-apis cancun.md,
    /// engine_newPayloadV3, points 1 and 2, which prague.md keeps for
    /// engine_newPayloadV4).
    #[tokio::test]
    async fn new_payload_v3_v4_answer_a_missing_field_before_an_unsupported_fork() {
        let counters = Arc::new(crate::rpc::StreamingParseCounters::default());
        crate::rpc::STREAMING_PARSE_COUNTERS
            .scope(Arc::clone(&counters), async move {
                let single_pass_hits = || {
                    counters
                        .single_pass_hits
                        .load(std::sync::atomic::Ordering::Relaxed)
                };
                let payload = serde_json::json!(ExecutionPayload {
                    timestamp: 12,
                    ..v4_payload()
                });
                let blob_hashes = serde_json::json!(Vec::<H256>::new());
                let beacon_root = serde_json::json!(H256::zero());
                let no_requests = serde_json::json!(Vec::<EncodedRequests>::new());
                // V3 is the wrong version on a chain at Osaka, and V4 on one at Amsterdam.
                let cases = [
                    ("engine_newPayloadV3", Vec::new(), false),
                    ("engine_newPayloadV4", vec![no_requests], true),
                ];

                for (method, requests, amsterdam) in cases {
                    let params_with = |payload: Value| {
                        [payload, blob_hashes.clone(), beacon_root.clone()]
                            .into_iter()
                            .chain(requests.clone())
                            .collect::<Vec<_>>()
                    };

                    // With every field present, the fork is what fails.
                    let response = engine_response_on_both_paths(
                        method,
                        &params_with(payload.clone()),
                        amsterdam,
                    )
                    .await;
                    assert_eq!(response["error"]["code"], -38005, "{method}: {response}");

                    for field in ["withdrawals", "blobGasUsed", "excessBlobGas"] {
                        let mut incomplete = payload.clone();
                        incomplete.as_object_mut().unwrap().remove(field);
                        let hits_before = single_pass_hits();

                        let response = engine_response_on_both_paths(
                            method,
                            &params_with(incomplete),
                            amsterdam,
                        )
                        .await;

                        assert_eq!(
                            single_pass_hits(),
                            hits_before + 1,
                            "{method} without {field} must take the raw-body path"
                        );
                        assert_eq!(
                            response["error"]["code"], -32602,
                            "{method} without {field}: {response}"
                        );
                    }
                }
            })
            .await;
    }

    /// A payload id is 8 bytes of DATA: `getPayload` takes it with all 16 hex digits and
    /// refuses any other spelling with -32602, the short `0x1` among them. The request the
    /// node builds for an id writes all 16 digits, leading zeros included, so every
    /// `getPayload` version reads it back as the same id.
    #[test]
    fn get_payload_takes_a_payload_id_only_with_all_16_hex_digits() {
        let parse =
            |text: &str| parse_get_payload_request(&raw_params(&Some(vec![Value::from(text)])));
        assert_eq!(parse("0x0000000000000001").unwrap(), 1);
        assert_eq!(parse("0x0123456789ABCDEF").unwrap(), 0x0123_4567_89ab_cdef);
        for refused in [
            "0x1",
            "0x",
            "0x000000000000001",
            "0x00000000000000001",
            "0x+000000000000001",
            "0x000000000000000g",
        ] {
            let error = parse(refused).unwrap_err();
            assert!(
                matches!(error, RpcErr::WrongParam(_)),
                "{refused}: {error:?}"
            );
            assert_eq!(
                crate::utils::RpcErrorMetadata::from(error).code,
                -32602,
                "{refused}"
            );
        }

        for payload_id in [0, 1, 0x00ff_0000_0000_0000, 0x0123_4567_89ab_cdef, u64::MAX] {
            let requests: [RpcRequest; 4] = [
                GetPayloadV3Request { payload_id }.into(),
                GetPayloadV4Request { payload_id }.into(),
                GetPayloadV5Request { payload_id }.into(),
                GetPayloadV6Request { payload_id }.into(),
            ];
            for request in requests {
                let text = request.params.as_ref().unwrap()[0].get().to_string();
                assert_eq!(
                    text.len(),
                    "\"0x\"".len() + 16,
                    "{}: {text}",
                    request.method
                );
                assert_eq!(
                    parse_get_payload_request(&request.params).unwrap(),
                    payload_id,
                    "{}: {text}",
                    request.method
                );
            }
        }
    }
}
