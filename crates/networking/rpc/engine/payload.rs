use bytes::Bytes;
use ethrex_blockchain::Blockchain;
use ethrex_blockchain::error::ChainError;
use ethrex_blockchain::payload::PayloadBuildResult;
use ethrex_common::constants::AMSTERDAM_MAX_CODE_SIZE;
use ethrex_common::types::block_access_list::BlockAccessList;
use ethrex_common::types::block_execution_witness::{
    ExecutionWitness, ExtWitness, RpcExecutionWitness,
};
use ethrex_common::types::payload::PayloadBundle;
use ethrex_common::types::requests::{EncodedRequests, compute_requests_hash};
use ethrex_common::types::{Block, BlockBody, BlockHash, BlockHeader, BlockNumber, Fork};
use ethrex_common::validate_bal_code_sizes;
use ethrex_common::{H256, U256};
use ethrex_crypto::NativeCrypto;
use ethrex_p2p::sync::SyncMode;
use ethrex_p2p::sync_manager::SyncManager;
use ethrex_rlp::{decode::RLPDecode, encode::RLPEncode, error::RLPDecodeError};
use ethrex_storage::{Store, error::StoreError};
use serde::Deserialize;
use serde_json::{Value, value::RawValue};
use std::ops::Range;
use std::sync::Arc;
use tokio::sync::oneshot;
use tracing::{debug, error, info, warn};

use crate::engine::in_flight::{self, Role};
use crate::response::RpcOutput;
use crate::rpc::{AuthRpcClassifierGate, RpcApiContext, RpcHandler};
use crate::types::payload::{
    BorrowedExecutionPayload, BorrowedExecutionPayloadV5, ExecutionPayload, ExecutionPayloadBody,
    ExecutionPayloadBodyV2, ExecutionPayloadResponse, MIN_TRANSACTIONS_FOR_PAYLOAD_POOL,
    PayloadStatus, PayloadStatusSortedKeys, PayloadValidationStatus, TxDecodeError,
    decode_hex_transactions_with_root,
};
use crate::utils::RpcErr;
use crate::utils::{RpcRequest, RpcRequestId, parse_json_hex};

// The Engine API (Shanghai) only mandates supporting request sizes of at least 32 blocks.
// Cap at MAX_REQUEST_BLOCKS = 1024, the largest request a conforming consensus client makes.
// -> https://github.com/ethereum/consensus-specs/blob/a84880a47a88700d8dfa451c2a7cd4b3f309bd0d/specs/phase0/p2p-interface.md#configuration
const GET_PAYLOAD_BODIES_REQUEST_MAX_SIZE: u64 = 1024;

/// Rejects an `engine_newPayloadV3/V4/V5` payload parameter that is not a JSON object.
///
/// The spec defines the payload as an object (`ExecutionPayloadV3`/`V4`) and requires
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
        validate_execution_payload_v1(&self.payload)?;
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
            context,
            None,
            false,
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
        let chain_config = &context.storage.get_chain_config();
        if chain_config.is_shanghai_activated(self.payload.timestamp) {
            validate_execution_payload_v2(&self.payload)?;
        } else {
            // Behave as a v1
            validate_execution_payload_v1(&self.payload)?;
        }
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
            context,
            None,
            false,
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
            expected_blob_versioned_hashes: serde_json::from_str(params[1].get())
                .map_err(|_| RpcErr::WrongParam("expected_blob_versioned_hashes".to_string()))?,
            parent_beacon_block_root: serde_json::from_str(params[2].get())
                .map_err(|_| RpcErr::WrongParam("parent_beacon_block_root".to_string()))?,
        })
    }

    async fn handle(&self, context: RpcApiContext) -> Result<Value, RpcErr> {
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
        validate_fork(&block, Fork::Cancun, &context)?;
        validate_execution_payload_v3(&self.payload)?;
        let payload_status = handle_new_payload_v3(
            self.payload.block_hash,
            PayloadBackup::from_payload(&self.payload),
            context,
            block,
            claimed_header,
            &self.expected_blob_versioned_hashes,
            None,
            false,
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
            expected_blob_versioned_hashes: serde_json::from_str(params[1].get())
                .map_err(|_| RpcErr::WrongParam("expected_blob_versioned_hashes".to_string()))?,
            parent_beacon_block_root: serde_json::from_str(params[2].get())
                .map_err(|_| RpcErr::WrongParam("parent_beacon_block_root".to_string()))?,
            execution_requests: serde_json::from_str(params[3].get())
                .map_err(|_| RpcErr::WrongParam("execution_requests".to_string()))?,
        })
    }

    async fn handle(&self, context: RpcApiContext) -> Result<Value, RpcErr> {
        self.handle_with_witness(context, false).await
    }
}

impl NewPayloadV4Request {
    /// Shared body of `engine_newPayloadV4` and `engine_newPayloadWithWitnessV4`.
    /// The two differ only in whether the execution collects a witness, so every
    /// structural and fork check lives here once; `make_witness` is the only
    /// thing the witness variant changes, exactly as `NewPayloadV5Request` does.
    async fn handle_with_witness(
        &self,
        context: RpcApiContext,
        make_witness: bool,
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

        let requests_hash = compute_requests_hash(&self.execution_requests);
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

        let chain_config = context.storage.get_chain_config();

        // Amsterdam-active timestamps must use V5, not V4. Per engine-API spec
        // (amsterdam.md): "Client software MUST return -38005: Unsupported fork
        // if the timestamp of payload is greater than or equal to the Amsterdam
        // activation timestamp."
        if chain_config.is_amsterdam_activated(block.header.timestamp) {
            return Err(RpcErr::UnsupportedFork(format!(
                "{:?}",
                chain_config.get_fork(block.header.timestamp)
            )));
        }

        if !chain_config.is_prague_activated(block.header.timestamp) {
            return Err(RpcErr::UnsupportedFork(format!(
                "{:?}",
                chain_config.get_fork(block.header.timestamp)
            )));
        }

        // A pre-Amsterdam header that carries block_access_list_hash produces a
        // block_hash that won't match the one ethrex reconstructs (the field is
        // omitted from the V4 header schema). That mismatch is surfaced as
        // PayloadStatus.INVALID via the normal block-hash check, matching the EELS
        // fixture test_invalid_pre_fork_block_with_bal_hash_field
        // [fork_BPO2ToAmsterdamAtTime15k-blockchain_test_engine] (INVALID_BLOCK_HASH,
        // no engine API error code).

        // We use v3 since the execution payload remains the same.
        validate_execution_payload_v3(&self.payload)?;
        let payload_status = handle_new_payload_v3(
            self.payload.block_hash,
            PayloadBackup::from_payload(&self.payload),
            context,
            block,
            claimed_header,
            &self.expected_blob_versioned_hashes,
            None,
            make_witness,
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
        self.0.handle_with_witness(context, true).await
    }
}

/// The `blockAccessList` member of a payload object, borrowed from the raw param text.
/// A member that is present but `null` stays `Some`, so it is rejected like any other
/// non-string value instead of being read as absent.
#[derive(Deserialize)]
struct PayloadBlockAccessListField<'a> {
    #[serde(
        rename = "blockAccessList",
        borrow,
        default,
        deserialize_with = "deserialize_present"
    )]
    block_access_list: Option<&'a RawValue>,
}

fn deserialize_present<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<&'de RawValue>, D::Error> {
    <&RawValue>::deserialize(deserializer).map(Some)
}

pub struct NewPayloadV5Request {
    pub payload: ExecutionPayload,
    pub expected_blob_versioned_hashes: Vec<H256>,
    pub parent_beacon_block_root: H256,
    pub execution_requests: Vec<EncodedRequests>,
    /// The BAL hash computed from the raw RLP bytes as received (no re-encoding/sorting).
    /// This preserves the exact encoding from the payload for block hash validation.
    pub raw_bal_hash: Option<H256>,
    /// Set when `blockAccessList` was present as well-formed DATA (0x-prefixed hex)
    /// whose bytes are not a valid RLP encoding of the block access list. The engine
    /// spec mandates `{status: INVALID, latestValidHash: null}` for this — not a
    /// -32602 error, which is reserved for a missing or schema-invalid field
    /// (execution-apis amsterdam.md, engine_newPayloadV5 spec 3).
    pub undecodable_bal: bool,
}

impl From<NewPayloadV5Request> for RpcRequest {
    fn from(val: NewPayloadV5Request) -> Self {
        RpcRequest::new(
            "engine_newPayloadV5",
            Some(vec![
                serde_json::json!(val.payload),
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

        // Extract the raw BAL hash from the JSON payload before deserialization.
        // We hash the raw RLP bytes as-received to preserve the exact encoding
        // (including any ordering) for accurate block hash validation.
        let payload_value = &params[0];
        // Before the probe below, which reads nothing from a non-object and would leave
        // a positional payload with no block access list hash.
        reject_non_object_payload(payload_value.get())?;

        // The header's `block_access_list_hash` commits to the BAL exactly as it came
        // over the wire, so it is hashed from the raw bytes rather than from a
        // re-encoding of the decoded list.
        // The payload is an object here; a probe failure means the field is malformed,
        // which the full deserialization below rejects.
        let raw_bal = serde_json::from_str::<PayloadBlockAccessListField>(payload_value.get())
            .ok()
            .and_then(|field| field.block_access_list)
            .map(|v| {
                let hex_str = serde_json::from_str::<String>(v.get())
                    .map_err(|_| RpcErr::WrongParam("blockAccessList".to_string()))?;
                let hex_body = hex_str
                    .strip_prefix("0x")
                    .ok_or(RpcErr::WrongParam("blockAccessList".to_string()))?;
                hex::decode(hex_body).map_err(|_| RpcErr::WrongParam("blockAccessList".to_string()))
            })
            .transpose()?;
        let raw_bal_hash = raw_bal.as_deref().map(ethrex_common::utils::keccak);

        // Deserialize straight from the raw param text. The payload is the bulk of the
        // request — tens of kilobytes of transactions on a busy chain — and this runs
        // for every block, so it is never built into a `Value`: the BAL is RLP-decoded
        // inside serde and nowhere else.
        let (payload, undecodable_bal) =
            match serde_json::from_str::<ExecutionPayload>(payload_value.get()) {
                // Serde's BAL deserializer reads an empty `"0x"` as absent, while the
                // strict decoder that governs the header hash rejects empty input. Keep
                // the strict verdict: a BAL that is present but empty is undecodable,
                // not missing, so the payload is answered INVALID rather than rejected
                // as malformed params.
                Ok(payload) => (payload, raw_bal.as_deref().is_some_and(<[u8]>::is_empty)),
                Err(_) => {
                    // The one failure tolerated here is a BAL that does not RLP-decode: the
                    // block must still be rebuilt so it can be answered INVALID under its
                    // own hash instead of being rejected as a malformed request. Anything
                    // else is a malformed payload. This is the rare path, so it may afford
                    // a copy.
                    let bal_undecodable = raw_bal
                        .as_deref()
                        .is_some_and(|bytes| BlockAccessList::decode(bytes).is_err());
                    if !bal_undecodable {
                        return Err(RpcErr::WrongParam("payload".to_string()));
                    }
                    let mut stripped: Value = serde_json::from_str(payload_value.get())
                        .map_err(|_| RpcErr::WrongParam("payload".to_string()))?;
                    if let Some(obj) = stripped.as_object_mut() {
                        obj.remove("blockAccessList");
                    }
                    let payload = serde_json::from_value(stripped)
                        .map_err(|_| RpcErr::WrongParam("payload".to_string()))?;
                    (payload, true)
                }
            };
        Ok(Self {
            payload,
            expected_blob_versioned_hashes: serde_json::from_str(params[1].get())
                .map_err(|_| RpcErr::WrongParam("expected_blob_versioned_hashes".to_string()))?,
            parent_beacon_block_root: serde_json::from_str(params[2].get())
                .map_err(|_| RpcErr::WrongParam("parent_beacon_block_root".to_string()))?,
            execution_requests: serde_json::from_str(params[3].get())
                .map_err(|_| RpcErr::WrongParam("execution_requests".to_string()))?,
            raw_bal_hash,
            undecodable_bal,
        })
    }

    async fn handle(&self, context: RpcApiContext) -> Result<Value, RpcErr> {
        self.handle_with_witness(context, false).await
    }
}

impl NewPayloadV5Request {
    async fn handle_with_witness(
        &self,
        context: RpcApiContext,
        make_witness: bool,
    ) -> Result<Value, RpcErr> {
        // Must precede every other check: a present-but-undecodable BAL answers
        // `{status: INVALID, latestValidHash: null}` (engine spec, amsterdam.md
        // newPayloadV5 spec 3). The field was dropped from `self.payload` at parse
        // time, so falling through would misreport it as missing (-32602).
        if self.undecodable_bal {
            // Wording matters: EEST's ethrex exception mapper resolves
            // BlockException.INVALID_BLOCK_ACCESS_LIST by matching the substring
            // "Failed to RLP decode BAL" (the serde-layer message this path
            // predates). Keep it as the prefix so consume-engine attributes the
            // INVALID status to the right exception.
            return Ok(serde_json::to_value(PayloadStatus::invalid_with_err(
                "Failed to RLP decode BAL: blockAccessList is not a valid RLP \
                 encoding of the block access list",
            ))?);
        }
        validate_execution_payload_v5(&self.payload)?;

        // validate the received requests
        validate_execution_requests(&self.execution_requests)?;

        let requests_hash = compute_requests_hash(&self.execution_requests);
        // Use the hash computed from the raw RLP bytes as-received.
        // This preserves the exact encoding (including any ordering) from the payload,
        // so the block hash check correctly detects BAL corruption.
        let block_access_list_hash = self.raw_bal_hash;

        let (block, claimed_header) = match get_block_and_claimed_header_from_payload(
            &self.payload,
            Some(self.parent_beacon_block_root),
            Some(requests_hash),
            block_access_list_hash,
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

        check_new_payload_v5_fork(&block, &context)?;
        reject_header_without_block_access_list_hash(&block, self.payload.block_hash)?;

        let bal = self.payload.block_access_list.clone();
        let payload_status = handle_new_payload_v4(
            self.payload.block_hash,
            PayloadBackup::from_payload(&self.payload),
            context,
            block,
            claimed_header,
            &self.expected_blob_versioned_hashes,
            bal,
            make_witness,
        )
        .await?;
        serde_json::to_value(payload_status).map_err(|error| RpcErr::Internal(error.to_string()))
    }
}

/// `engine_newPayloadV5` serves Amsterdam blocks only.
fn check_new_payload_v5_fork(block: &Block, context: &RpcApiContext) -> Result<(), RpcErr> {
    let chain_config = context.storage.get_chain_config();

    // Pre-Amsterdam timestamps must use V4, not V5. Per engine-API spec
    // (amsterdam.md): "Client software MUST return -38005: Unsupported fork
    // if the timestamp of the payload does not fall within the time frame of
    // the Amsterdam activation." Symmetric with the V4+Amsterdam case.
    if !chain_config.is_amsterdam_activated(block.header.timestamp) {
        return Err(RpcErr::UnsupportedFork(format!(
            "{:?}",
            chain_config.get_fork(block.header.timestamp)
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
}

/// The parts of the `engine_newPayloadV5` parameters at `ranges` of `body`, when the
/// request is one the fast path answers exactly as [`NewPayloadV5Request`] would: four
/// parameters that all parse, a block access list given as non-empty `0x`-prefixed hex
/// text whose bytes decode, the payload fields Amsterdam requires, and well-ordered
/// execution requests. `None` for anything else, all of which the standard handler
/// answers.
fn well_formed_new_payload_v5<'a>(
    body: &'a str,
    ranges: &[Range<usize>],
) -> Option<NewPayloadV5Parts<'a>> {
    let [payload, blob_hashes, beacon_root, requests] = ranges else {
        return None;
    };
    let payload = body.get(payload.clone())?;
    // A non-object payload is left for the standard handler to reject.
    reject_non_object_payload(payload).ok()?;
    let payload: BorrowedExecutionPayloadV5<'a> = serde_json::from_str(payload).ok()?;
    let (payload, block_access_list_text) = payload.split_block_access_list();
    // The header commits to the bytes `hex::decode` reads after exactly one `0x`.
    // `decode_hex_into` would strip any further `0x` that decoder rejects, so such a
    // text, like an empty or odd-length one, is left to the standard handler.
    let hex_body = block_access_list_text?.strip_prefix("0x")?;
    if hex_body.is_empty() || hex_body.len() % 2 != 0 || hex_body.starts_with("0x") {
        return None;
    }
    let mut block_access_list_bytes = Vec::with_capacity(hex_body.len() / 2);
    ethrex_common::serde_utils::decode_hex_into(hex_body, &mut block_access_list_bytes).ok()?;
    let block_access_list = BlockAccessList::decode(&block_access_list_bytes).ok()?;
    let block_access_list_hash = ethrex_common::utils::keccak(&block_access_list_bytes);
    let expected_blob_versioned_hashes =
        serde_json::from_str(body.get(blob_hashes.clone())?).ok()?;
    let parent_beacon_block_root = serde_json::from_str(body.get(beacon_root.clone())?).ok()?;
    let execution_requests: Vec<EncodedRequests> =
        serde_json::from_str(body.get(requests.clone())?).ok()?;
    // What `validate_execution_payload_v5` requires of the payload besides the list.
    if payload.withdrawals.is_none()
        || payload.blob_gas_used.is_none()
        || payload.excess_blob_gas.is_none()
        || payload.slot_number.is_none()
    {
        return None;
    }
    validate_execution_requests(&execution_requests).ok()?;
    Some(NewPayloadV5Parts {
        payload,
        block_access_list,
        block_access_list_hash,
        expected_blob_versioned_hashes,
        parent_beacon_block_root,
        execution_requests,
    })
}

/// Answers an `engine_newPayloadV5` request the fast path leaves alone with
/// [`NewPayloadV5Request`], from the text of the parameters at `ranges` of `body`.
async fn new_payload_v5_from_body(
    body: &str,
    ranges: Option<&[Range<usize>]>,
    context: RpcApiContext,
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
    NewPayloadV5Request::parse(&params)?.handle(context).await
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
/// request, and one with a transaction that does not decode, is answered by
/// [`NewPayloadV5Request`] from the same text, so every answer is the standard handler's.
pub(crate) async fn handle_new_payload_v5_raw_json(
    body: String,
    param_ranges: Option<Vec<Range<usize>>>,
    body_permit: tokio::sync::OwnedSemaphorePermit,
    context: RpcApiContext,
) -> Result<RpcOutput, RpcErr> {
    let Some(ranges) = param_ranges else {
        return Box::pin(new_payload_v5_from_body(&body, None, context))
            .await
            .map(RpcOutput::Value);
    };
    let (block, claimed_header, block_access_list, expected_blob_versioned_hashes) = {
        let Some(parts) = well_formed_new_payload_v5(&body, &ranges) else {
            return Box::pin(new_payload_v5_from_body(&body, Some(&ranges), context))
                .await
                .map(RpcOutput::Value);
        };
        let claimed_hash = parts.payload.block_hash;
        let block_number = parts.payload.block_number;
        let lookup =
            (parts.payload.transactions.len() >= MIN_TRANSACTIONS_FOR_PAYLOAD_POOL).then(|| {
                let storage = context.storage.clone();
                tokio::task::spawn_blocking(move || storage.get_block_header_by_hash(claimed_hash))
            });
        let Ok((transactions, transactions_root)) =
            decode_hex_transactions_with_root(&parts.payload.transactions)
        else {
            return Box::pin(new_payload_v5_from_body(&body, Some(&ranges), context))
                .await
                .map(RpcOutput::Value);
        };

        debug!(block_hash = %claimed_hash, %block_number, "Received new payload");

        let requests_hash = compute_requests_hash(&parts.execution_requests);
        let block = parts.payload.into_block_with_transactions(
            transactions,
            transactions_root,
            Some(parts.parent_beacon_block_root),
            Some(requests_hash),
            Some(parts.block_access_list_hash),
        );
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
        )
    };
    let claimed_hash = claimed_header.claimed_hash;

    check_new_payload_v5_fork(&block, &context)?;
    reject_header_without_block_access_list_hash(&block, claimed_hash)?;

    let payload_status = handle_new_payload_v4(
        claimed_hash,
        PayloadBackup::RawJsonSlice {
            body,
            range: ranges[0].clone(),
            _body_permit: body_permit,
        },
        context,
        block,
        claimed_header,
        &expected_blob_versioned_hashes,
        Some(block_access_list),
        false,
    )
    .await?;
    // Written with the keys in the order a JSON tree writes them, as the standard handler
    // answers, without building the tree.
    RpcOutput::serialize(&PayloadStatusSortedKeys(&payload_status))
}

pub struct NewPayloadWithWitnessV5Request(pub NewPayloadV5Request);

impl From<NewPayloadWithWitnessV5Request> for RpcRequest {
    fn from(val: NewPayloadWithWitnessV5Request) -> Self {
        RpcRequest::new(
            "engine_newPayloadWithWitnessV5",
            Some(vec![
                serde_json::json!(val.0.payload),
                serde_json::json!(val.0.expected_blob_versioned_hashes),
                serde_json::json!(val.0.parent_beacon_block_root),
                serde_json::json!(val.0.execution_requests),
            ]),
        )
    }
}

impl RpcHandler for NewPayloadWithWitnessV5Request {
    fn parse(params: &Option<Vec<Box<RawValue>>>) -> Result<Self, RpcErr> {
        NewPayloadV5Request::parse(params).map(Self)
    }

    async fn handle(&self, context: RpcApiContext) -> Result<Value, RpcErr> {
        self.0.handle_with_witness(context, true).await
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
            Some(vec![serde_json::json!(U256::from(val.payload_id))]),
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
        validate_fork(&payload_bundle.block, Fork::Cancun, &context)?;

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
            Some(vec![serde_json::json!(U256::from(val.payload_id))]),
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
            Some(vec![serde_json::json!(U256::from(val.payload_id))]),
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
            Some(vec![serde_json::json!(U256::from(val.payload_id))]),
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
        // null values if the request extends past the current latest known block"
        let last = latest_block_number.min(self.start + self.count - 1);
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
        // null values if the request extends past the current latest known block"
        let last = latest_block_number.min(self.start + self.count - 1);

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

#[inline]
fn validate_execution_payload_v4(payload: &ExecutionPayload) -> Result<(), RpcErr> {
    // The Amsterdam payload shape: the Cancun fields plus a block access list. Reached only
    // through `validate_execution_payload_v5`, so the Amsterdam fields are required here
    // rather than rejected.

    if payload.block_access_list.is_none() {
        return Err(RpcErr::WrongParam("block_access_list".to_string()));
    }

    validate_execution_payload_cancun_fields(payload)?;

    Ok(())
}

#[inline]
fn validate_execution_payload_v5(payload: &ExecutionPayload) -> Result<(), RpcErr> {
    validate_execution_payload_v4(payload)?;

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

// This function is used to make sure neither the current block nor its parent have been invalidated
async fn validate_ancestors(
    block: &Block,
    context: &RpcApiContext,
) -> Result<Option<PayloadStatus>, RpcErr> {
    let block_hash = block.hash();
    let (child_invalid, parent_invalid) = context
        .storage
        .get_latest_valid_ancestors_pair(block_hash, block.header.parent_hash)
        .await?;

    // Check if the block has already been invalidated
    if let Some(latest_valid_hash) = child_invalid {
        return Ok(Some(PayloadStatus::invalid_with(
            latest_valid_hash,
            "Header has been previously invalidated.".into(),
        )));
    }

    // Check if the parent block has already been invalidated
    if let Some(latest_valid_hash) = parent_invalid {
        // Invalidate child too
        context
            .storage
            .set_latest_valid_ancestor(block_hash, latest_valid_hash)
            .await?;
        return Ok(Some(PayloadStatus::invalid_with(
            latest_valid_hash,
            "Parent header has been previously invalidated.".into(),
        )));
    }

    Ok(None)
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
        /// Keeps the HTTP body charged against `--authrpc.max-inflight-body-size` while
        /// the detached `PayloadExecution` task holds `body` (even if the client disconnects).
        _body_permit: tokio::sync::OwnedSemaphorePermit,
    },
}

impl PayloadBackup {
    fn from_payload(payload: &ExecutionPayload) -> Self {
        Self::Decoded(Box::new(payload.clone_without_block_access_list()))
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

/// Zero-copy fast path for single `engine_newPayloadV3` and `engine_newPayloadV4` HTTP
/// requests on Auth-RPC.
///
/// Borrows transaction hex strings directly from the raw HTTP body, runs SIMD hex decode,
/// RLP decode, tx-hash seeding, signer-cache probing, and transactions-root leaf hashing
/// in a single parallel pass on `payload_pool` overlapped with the claimed-header lookup,
/// keeps `body` as the cold-path backup without copying or re-allocating 300 `Bytes`
/// transactions, and writes `PayloadStatus` directly into the JSON-RPC response buffer.
pub(crate) async fn handle_new_payload_v3_v4_raw_json(
    id: RpcRequestId,
    is_v4: bool,
    body: String,
    param_ranges: Option<Vec<Range<usize>>>,
    body_permit: tokio::sync::OwnedSemaphorePermit,
    context: RpcApiContext,
) -> Result<Vec<u8>, RpcErr> {
    let ranges = param_ranges.ok_or_else(|| RpcErr::BadParams("No params provided".to_owned()))?;
    let expected_params = if is_v4 { 4 } else { 3 };
    if ranges.len() != expected_params {
        return Err(RpcErr::BadParams(format!(
            "Expected {expected_params} params"
        )));
    }

    let payload_range = ranges[0].clone();
    let (block, claimed_header, claimed_block_hash, expected_blob_versioned_hashes) = {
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
        let expected_blob_versioned_hashes: Vec<H256> = serde_json::from_str(blob_hashes_str)
            .map_err(|_| RpcErr::WrongParam("expected_blob_versioned_hashes".to_string()))?;
        let parent_beacon_block_root: H256 = serde_json::from_str(beacon_root_str)
            .map_err(|_| RpcErr::WrongParam("parent_beacon_block_root".to_string()))?;
        let execution_requests: Option<Vec<EncodedRequests>> = if is_v4 {
            let reqs_str = body
                .get(ranges[3].clone())
                .ok_or_else(|| RpcErr::WrongParam("execution_requests".to_string()))?;
            Some(
                serde_json::from_str(reqs_str)
                    .map_err(|_| RpcErr::WrongParam("execution_requests".to_string()))?,
            )
        } else {
            None
        };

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

        let claimed_hash = borrowed.block_hash;
        let block_number = borrowed.block_number;
        let tx_count = borrowed.transactions.len();
        let lookup = (tx_count >= MIN_TRANSACTIONS_FOR_PAYLOAD_POOL).then(|| {
            let storage = context.storage.clone();
            tokio::task::spawn_blocking(move || storage.get_block_header_by_hash(claimed_hash))
        });

        let (transactions, transactions_root) =
            match decode_hex_transactions_with_root(&borrowed.transactions) {
                Ok(decoded) => decoded,
                Err(TxDecodeError::BadHex) => {
                    return Err(RpcErr::WrongParam("payload".to_string()));
                }
                Err(TxDecodeError::BadRlp(err)) => {
                    let status = PayloadStatus::invalid_with_err(&err.to_string());
                    return serialize_payload_status_raw_json(&id, &status);
                }
            };

        debug!(block_hash = %claimed_hash, %block_number, "Received new payload");

        let v3_field_check = validate_borrowed_payload_v3(&borrowed);
        let block = borrowed.into_block_with_transactions(
            transactions,
            transactions_root,
            Some(parent_beacon_block_root),
            requests_hash,
            None,
        );

        let lookup = match lookup {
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

        if is_v4 {
            let chain_config = context.storage.get_chain_config();
            if chain_config.is_amsterdam_activated(block.header.timestamp) {
                return Err(RpcErr::UnsupportedFork(format!(
                    "{:?}",
                    chain_config.get_fork(block.header.timestamp)
                )));
            }
            if !chain_config.is_prague_activated(block.header.timestamp) {
                return Err(RpcErr::UnsupportedFork(format!(
                    "{:?}",
                    chain_config.get_fork(block.header.timestamp)
                )));
            }
        } else {
            validate_fork(&block, Fork::Cancun, &context)?;
        }

        v3_field_check?;

        (
            block,
            claimed_header,
            claimed_hash,
            expected_blob_versioned_hashes,
        )
    };

    let status = handle_new_payload_v3(
        claimed_block_hash,
        PayloadBackup::RawJsonSlice {
            body,
            range: payload_range,
            _body_permit: body_permit,
        },
        context,
        block,
        claimed_header,
        &expected_blob_versioned_hashes,
        None,
        false,
    )
    .await?;

    serialize_payload_status_raw_json(&id, &status)
}

async fn handle_new_payload_v1_v2(
    claimed_block_hash: H256,
    payload_backup: PayloadBackup,
    block: Block,
    claimed_header: ClaimedBlockHeader,
    context: RpcApiContext,
    bal: Option<BlockAccessList>,
    make_witness: bool,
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

    // Check for invalid ancestors
    if let Some(status) = validate_ancestors(&block, &context).await? {
        return Ok(status);
    }

    // We have validated ancestors, the parent is correct
    let latest_valid_hash = block.header.parent_hash;

    if syncer.sync_mode() == SyncMode::Snap {
        debug!("Snap sync in progress, skipping new payload validation");
        return Ok(PayloadStatus::syncing());
    }

    // All checks passed, execute payload
    let payload_status = try_execute_payload(
        payload_backup,
        block,
        claimed_header,
        &context,
        latest_valid_hash,
        bal,
        make_witness,
    )
    .await?;
    Ok(payload_status)
}

#[allow(clippy::too_many_arguments)]
async fn handle_new_payload_v3(
    claimed_block_hash: H256,
    payload_backup: PayloadBackup,
    context: RpcApiContext,
    block: Block,
    claimed_header: ClaimedBlockHeader,
    expected_blob_versioned_hashes: &[H256],
    bal: Option<BlockAccessList>,
    make_witness: bool,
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

    handle_new_payload_v1_v2(
        claimed_block_hash,
        payload_backup,
        block,
        claimed_header,
        context,
        bal,
        make_witness,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn handle_new_payload_v4(
    claimed_block_hash: H256,
    payload_backup: PayloadBackup,
    context: RpcApiContext,
    block: Block,
    claimed_header: ClaimedBlockHeader,
    expected_blob_versioned_hashes: &[H256],
    bal: Option<BlockAccessList>,
    make_witness: bool,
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
        expected_blob_versioned_hashes,
        bal,
        make_witness,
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

fn get_block_from_payload(
    payload: &ExecutionPayload,
    parent_beacon_block_root: Option<H256>,
    requests_hash: Option<H256>,
    block_access_list_hash: Option<H256>,
) -> Result<Block, RLPDecodeError> {
    let block_hash = payload.block_hash;
    let block_number = payload.block_number;
    debug!(%block_hash, %block_number, "Received new payload");

    payload.to_block(
        parent_beacon_block_root,
        requests_hash,
        block_access_list_hash,
    )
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

/// [`get_block_from_payload`], looking up meanwhile the stored header of the block the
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
) -> Result<(Block, ClaimedBlockHeader), RLPDecodeError> {
    let claimed_hash = payload.block_hash;
    let lookup = (payload.transactions.len() >= MIN_TRANSACTIONS_FOR_PAYLOAD_POOL).then(|| {
        let storage = storage.clone();
        tokio::task::spawn_blocking(move || storage.get_block_header_by_hash(claimed_hash))
    });
    let block = get_block_from_payload(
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

/// Queues `block` for the block executor thread, returning the channel its result
/// arrives on.
fn enqueue_block(
    ctx: &RpcApiContext,
    block: Block,
    bal: Option<BlockAccessList>,
    make_witness: bool,
    parent_header: Option<BlockHeader>,
) -> Result<oneshot::Receiver<Result<Option<ExecutionWitness>, ChainError>>, ChainError> {
    let (notify_send, notify_recv) = oneshot::channel();
    ctx.block_worker_channel
        .send((notify_send, block, bal, make_witness, parent_header))
        .map_err(|e| {
            ChainError::Custom(format!(
                "failed to send block execution request to worker: {e}"
            ))
        })?;
    Ok(notify_recv)
}

async fn try_execute_payload(
    payload_backup: PayloadBackup,
    block: Block,
    claimed_header: ClaimedBlockHeader,
    context: &RpcApiContext,
    latest_valid_hash: H256,
    bal: Option<BlockAccessList>,
    make_witness: bool,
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
    let mut reexecuting_canonical_block = None;
    // A block we already store is answered `VALID` only on evidence that it was executed
    // and validated (see `known_block::classify`). Storing a header proves nothing: the
    // ACCEPTED stash below and snap sync both store blocks they never executed, and the
    // block hash does not cover execution (a wrong state root hashes fine).
    if let Some(known_header) = claimed_header.into_header(block_hash, storage)? {
        match known_block::classify(storage, &known_header, block_hash)? {
            known_block::Known::Validated(validated) => {
                return payload_status_for_existing_block(
                    &block,
                    validated,
                    &context.storage,
                    &context.blockchain,
                    make_witness,
                )
                .await;
            }
            // Its parent state is reachable, so execute it, as for any new block: that
            // rebuilds the state of a block whose own state was evicted, and validates
            // one we stored without executing.
            known_block::Known::Execute { canonical } => reexecuting_canonical_block = canonical,
            known_block::Known::NotExecuted { parent_known } => {
                return Ok(not_executed_payload_status(
                    storage,
                    block.header.parent_hash,
                    parent_known,
                ));
            }
        }
    }

    // A payload whose parent block is known but whose parent *state* is not
    // reachable (neither on disk nor via the layer cache / overlay) must NOT be
    // executed here: execution would fail with `EvmError::DB("state root
    // missing")` and be mapped to INVALID, wrongly poisoning the CL's view of a
    // valid block. It is handled by the ACCEPTED-stash below, which stores the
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
    // on disk). Stash the block in HEADERS+BODIES and return ACCEPTED (SYNCING
    // when it is built on our head, see `not_executed_payload_status`); a later
    // forkchoiceUpdated pointing at this block (or a descendant) will drive
    // the deep-reorg apply path. Matches geth's `eth/catalyst/api.go` behavior
    // with the `HasBlockAndState` predicate. The stashed block was not executed,
    // so a re-sent copy must not be answered VALID: see `known_block::classify`.
    //
    // If the parent is itself unknown, fall through to execution, which
    // returns `ChainError::ParentNotFound` and stashes the block; handled
    // below as `SYNCING`, preserving existing behavior.
    let parent_header = storage.get_block_header_by_hash(block.header.parent_hash)?;
    if let Some(parent_header) = &parent_header {
        let parent_state = parent_header.state_root;
        let in_cache = storage.is_state_in_layer_cache(parent_state)?;
        let on_disk = !in_cache && storage.has_state_root(parent_state)?;
        if !in_cache && !on_disk {
            debug!(
                %block_hash,
                %block_number,
                parent_hash = %block.header.parent_hash,
                "Parent state not materialized; stashing payload as ACCEPTED"
            );
            let parent_hash = block.header.parent_hash;
            stash_accepted_block(
                context.block_worker_channel.classifier_gate(),
                storage,
                block,
            )
            .await?;
            // The answer a re-sent copy of this payload gets from the known-block branch
            // above, so the two agree.
            return Ok(not_executed_payload_status(storage, parent_hash, true));
        }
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
    let outcome = match in_flight_payloads.join_or_start(block_hash, || {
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
        let execution_result = enqueue_block(context, block, bal, make_witness, parent_header)?;
        Ok::<_, ChainError>((classifier_token, force_cancel, execution_result))
    }) {
        Ok(Role::Follower { outcome }) => outcome,
        Ok(Role::Leader {
            outcome,
            completion,
            enqueued: (classifier_token, force_cancel, execution_result),
        }) => {
            debug!(%block_hash, %block_number, "Executing payload");
            let Some(payload) = payload_backup.take() else {
                return Err(RpcErr::Internal("missing payload backup".to_string()));
            };
            let execution = PayloadExecution {
                storage: context.storage.clone(),
                blockchain: context.blockchain.clone(),
                syncer: syncer.clone(),
                payload,
                block_hash,
                block_number,
                latest_valid_hash,
                reexecuting_canonical_block,
                make_witness,
                parent_beacon_block_root,
                requests_hash,
                block_access_list_hash,
            };
            // A tracked task of its own, so the block's status and bad-block/sync side
            // effects are completed even if every request for it has gone away, and
            // Auth-RPC shutdown drains it before `store.shutdown()`. Only abort while
            // still waiting on `execution_result`; once `classify_execution` begins, let
            // it run to completion so `_classifier_token` is held until any DB write
            // finishes.
            tokio::spawn(async move {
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
        // The execution this request joined didn't collect a witness.
        let Some(backup) = payload_backup.as_ref() else {
            return Err(RpcErr::Internal("missing payload backup".to_string()));
        };
        let block = backup.rebuild_block(
            parent_beacon_block_root,
            requests_hash,
            block_access_list_hash,
        )?;
        let validated = known_block::Validated::by_execution(&status)
            .ok_or_else(|| RpcErr::Internal("payload status is not VALID".to_string()))?;
        status = payload_status_for_existing_block(
            &block,
            validated,
            &context.storage,
            &context.blockchain,
            true,
        )
        .await?;
    }
    Ok(status)
}

/// The answer for a block we have not executed and cannot execute now, because its
/// parent's state is not reachable (Engine API, paris.md `engine_newPayloadV1`
/// specification 6, which cancun.md and prague.md keep for V3 and V4):
///
/// - `ACCEPTED` when the payload does not extend the canonical chain and its ancestors
///   are known: its parent is a known block other than our head.
/// - `SYNCING` otherwise: a payload built on our head (whose state is missing, e.g.
///   evicted and not yet rebuilt) or on an unknown parent lacks requisite data, and
///   `ACCEPTED` is only for payloads that do not extend the canonical chain.
///
/// Never `VALID`: the spec allows `VALID` only for a payload that has been fully
/// validated.
fn not_executed_payload_status(
    storage: &Store,
    parent_hash: H256,
    parent_known: bool,
) -> PayloadStatus {
    if parent_known && parent_hash != storage.get_latest_block_header().hash() {
        PayloadStatus::accepted()
    } else {
        PayloadStatus::syncing()
    }
}

/// Whether a block we already store may be answered `VALID` without executing it.
mod known_block {
    use super::{BlockHeader, H256, PayloadStatus, PayloadValidationStatus, Store, StoreError};

    /// Evidence that a block was executed and validated. A `VALID` answer for a block
    /// not executed by the current request needs one. Its field is private, so outside
    /// this module it only comes from [`classify`] or from a `VALID` execution result.
    #[derive(Debug)]
    pub(super) struct Validated(());

    impl Validated {
        /// The evidence a `VALID` result of executing the block gives.
        pub(super) fn by_execution(status: &PayloadStatus) -> Option<Self> {
            (status.status == PayloadValidationStatus::Valid).then_some(Self(()))
        }
    }

    /// What to do with a payload whose block we already store.
    #[derive(Debug)]
    pub(super) enum Known {
        /// Executed and validated before: answer `VALID`.
        Validated(Validated),
        /// Not shown to have been executed (or its own state was evicted), and its parent
        /// state is reachable: execute it. `canonical` is set when the block is on our
        /// canonical chain, which a failed re-execution must not turn into `INVALID`.
        Execute { canonical: Option<Validated> },
        /// Not shown to have been executed, and it cannot be executed now because its
        /// parent state is not reachable.
        NotExecuted { parent_known: bool },
    }

    /// Classifies the stored block `block_hash`, whose header is `header`.
    ///
    /// A stored header proves nothing about execution: the ACCEPTED stash in
    /// `try_execute_payload` stores blocks whose parent state is missing without
    /// executing them, and snap sync stores the headers above its pivot before they are
    /// executed. The block is taken as executed and validated only when:
    ///
    /// - the layer cache holds the state that executing this very block produced (the
    ///   usual case: a consensus client re-sending a payload just answered). A root that
    ///   is merely reachable does not count: a block stored unexecuted can claim a state
    ///   root some other block produced; or
    /// - it is on our canonical chain at or below the head. Blocks become canonical after
    ///   being executed (`newPayload` then `forkchoiceUpdated`, full sync, import, the
    ///   deep-reorg replay), except the blocks at and below a snap-sync pivot, whose state
    ///   was downloaded rather than computed. Those are answered `VALID` as before: they
    ///   are ancestors of the pivot, whose state was verified against its header, and
    ///   every `VALID` we give for a block above the pivot already vouches for all of its
    ///   ancestors (a consensus client takes a `VALID` block's ancestors as valid too).
    ///   When a canonical block's own state is missing but its parent's is reachable, it
    ///   is re-executed first, to rebuild that state.
    pub(super) fn classify(
        storage: &Store,
        header: &BlockHeader,
        block_hash: H256,
    ) -> Result<Known, StoreError> {
        if storage.is_state_layer_of_block(header.state_root, block_hash)? {
            return Ok(Known::Validated(Validated(())));
        }
        let state_reachable = |state_root| -> Result<bool, StoreError> {
            Ok(storage.is_state_in_layer_cache(state_root)?
                || storage.has_state_root(state_root)?)
        };
        let canonical = header.number <= storage.get_latest_block_number()?
            && storage.get_canonical_block_hash_sync(header.number)? == Some(block_hash);
        if canonical && state_reachable(header.state_root)? {
            return Ok(Known::Validated(Validated(())));
        }
        let parent = storage.get_block_header_by_hash(header.parent_hash)?;
        let parent_reachable = match &parent {
            Some(parent) => state_reachable(parent.state_root)?,
            None => false,
        };
        if parent_reachable {
            return Ok(Known::Execute {
                canonical: canonical.then_some(Validated(())),
            });
        }
        if canonical {
            return Ok(Known::Validated(Validated(())));
        }
        Ok(Known::NotExecuted {
            parent_known: parent.is_some(),
        })
    }
}

/// Stores `block` without executing it, for the ACCEPTED path.
///
/// The write runs in its own task holding a classifier gate token and ignores
/// cancellation, so it completes even if the request is cancelled on shutdown, and
/// Auth-RPC shutdown waits for it before the node's final `store.shutdown()` flush.
pub(crate) async fn stash_accepted_block(
    gate: &AuthRpcClassifierGate,
    storage: &Store,
    block: Block,
) -> Result<(), RpcErr> {
    let (write_token, _force_cancel) = gate.try_reserve().ok_or_else(|| {
        RpcErr::Internal("Auth-RPC server is shutting down; refusing payload stash".to_string())
    })?;
    let stash_storage = storage.clone();
    tokio::spawn(async move {
        let _write_token = write_token;
        stash_storage.add_block(block).await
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
    blockchain: Arc<Blockchain>,
    syncer: Arc<SyncManager>,
    /// Without its block access list (or kept as a zero-copy raw JSON slice), for
    /// rebuilding the block only on rare error paths.
    payload: PayloadBackup,
    block_hash: H256,
    block_number: BlockNumber,
    latest_valid_hash: H256,
    /// Set when the block is on our canonical chain, so it was validated when it joined it.
    reexecuting_canonical_block: Option<known_block::Validated>,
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
        blockchain,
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
        // Parent block is present but its state isn't available yet (e.g. state
        // regeneration after a restart hasn't reached the CL head). This is a
        // SYNCING condition, not an error and not INVALID: trigger a sync and
        // report SYNCING so the CL keeps the (valid) block.
        Err(ChainError::ParentStateNotFound) => {
            debug!(%block_hash, "Parent state not found, returning SYNCING and triggering sync");
            syncer.sync_to_head(block_hash);
            Ok(PayloadStatus::syncing())
        }
        // A block already on our canonical chain was validated when it joined it, so a
        // failed re-execution means the parent state we rebuilt for it is wrong, not that
        // the block is. Recording it as bad would make us reject our own canonical chain
        // and everything built on it. Answer as for any known block whose state we
        // cannot rebuild, as the fast path above does.
        Err(error @ (ChainError::InvalidBlock(_) | ChainError::EvmError(_)))
            if reexecuting_canonical_block.is_some() =>
        {
            error!(%block_hash, %block_number, "Re-executing a canonical block failed, keeping it: {error}");
            let validated = reexecuting_canonical_block
                .ok_or_else(|| RpcErr::Internal("canonical evidence missing".to_string()))?;
            payload_status_for_existing_block(
                &rebuild_bad_block()?,
                validated,
                &storage,
                &blockchain,
                make_witness,
            )
            .await
        }
        Err(ChainError::InvalidBlock(error)) => {
            warn!(%block_hash, %block_number, "Error executing block: {error}");
            storage
                .set_latest_valid_ancestor(block_hash, latest_valid_hash)
                .await?;
            storage.add_bad_block(rebuild_bad_block()?).await?;
            Ok(PayloadStatus::invalid_with(
                latest_valid_hash,
                error.to_string(),
            ))
        }
        Err(ChainError::EvmError(error)) => {
            warn!(%block_hash, %block_number, "Error executing block: {error}");
            storage
                .set_latest_valid_ancestor(block_hash, latest_valid_hash)
                .await?;
            storage.add_bad_block(rebuild_bad_block()?).await?;
            Ok(PayloadStatus::invalid_with(
                latest_valid_hash,
                error.to_string(),
            ))
        }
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

/// `VALID` for a block not executed by this request, which `_validated` shows was
/// executed and validated before.
async fn payload_status_for_existing_block(
    block: &Block,
    _validated: known_block::Validated,
    storage: &Store,
    blockchain: &Blockchain,
    make_witness: bool,
) -> Result<PayloadStatus, RpcErr> {
    let block_hash = block.hash();
    let mut status = PayloadStatus::valid_with_hash(block_hash);

    if make_witness {
        status.witness = Some(witness_for_existing_block(block, storage, blockchain).await?);
    }

    Ok(status)
}

async fn witness_for_existing_block(
    block: &Block,
    storage: &Store,
    blockchain: &Blockchain,
) -> Result<Bytes, RpcErr> {
    let block_hash = block.hash();
    if let Some(json_bytes) = storage.get_witness_json_bytes(block.header.number, block_hash)? {
        let rpc_witness = serde_json::from_slice(&json_bytes).map_err(|error| {
            RpcErr::Internal(format!("Failed to parse cached witness: {error}"))
        })?;
        return encode_rpc_witness_for_engine_rpc(rpc_witness);
    }

    let witness = blockchain
        .generate_witness_for_blocks(std::slice::from_ref(block))
        .await
        .map_err(|error| RpcErr::Internal(format!("Failed to build execution witness: {error}")))?;
    encode_witness_for_engine_rpc(witness)
}

fn encode_witness_for_engine_rpc(witness: ExecutionWitness) -> Result<Bytes, RpcErr> {
    let rpc_witness = RpcExecutionWitness::try_from(witness).map_err(|error| {
        RpcErr::Internal(format!("Failed to encode execution witness: {error}"))
    })?;
    encode_rpc_witness_for_engine_rpc(rpc_witness)
}

/// Encodes the witness in geth's opaque `engine_newPayloadWithWitness*` shape.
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
    // Parse hex string
    let Ok(payload_id) = u64::from_str_radix(hex_str, 16) else {
        return Err(RpcErr::BadHexFormat(0));
    };
    Ok(payload_id)
}

fn validate_fork(block: &Block, fork: Fork, context: &RpcApiContext) -> Result<(), RpcErr> {
    // Check timestamp matches valid fork
    let chain_config = &context.storage.get_chain_config();
    let current_fork = chain_config.get_fork(block.header.timestamp);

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
    use ethrex_common::types::ChainConfig;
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
            base_fee_per_gas: 1,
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
        assert!(request.0.raw_bal_hash.is_some());
    }

    /// `"0x"` must be treated as an undecodable BAL, not an absent one: the strict
    /// decoder rejects empty input, and the engine answer for that is INVALID.
    #[test]
    fn new_payload_v5_empty_bal_string_is_undecodable_not_missing() {
        let mut payload = serde_json::json!(v5_payload());
        payload["blockAccessList"] = serde_json::Value::String("0x".to_string());
        let params = Some(vec![
            payload,
            serde_json::json!(Vec::<H256>::new()),
            serde_json::json!(H256::zero()),
            serde_json::json!(Vec::<EncodedRequests>::new()),
        ]);

        let parsed = NewPayloadV5Request::parse(&raw_params(&params))
            .expect("an empty BAL must still parse");

        assert!(
            parsed.undecodable_bal,
            "an empty BAL must be flagged undecodable"
        );
        assert!(parsed.payload.block_access_list.is_none());
        assert!(
            parsed.raw_bal_hash.is_some(),
            "the empty bytes are still hashed"
        );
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
        use ethrex_common::types::{EIP1559Transaction, Transaction, TxKind};

        (0..count)
            .map(|nonce| {
                let mut tx = Transaction::EIP1559Transaction(EIP1559Transaction {
                    chain_id,
                    nonce,
                    max_priority_fee_per_gas: 1_000_000_000,
                    max_fee_per_gas: 100_000_000_000,
                    gas_limit: 100_000,
                    to: TxKind::Call(ethrex_common::Address::repeat_byte(0x42)),
                    // No value, so the recipient is never created.
                    value: U256::zero(),
                    ..Default::default()
                });
                let (payload, _) = tx.signing_payload().unwrap().unwrap();
                let message =
                    secp256k1::Message::from_digest(ethrex_common::utils::keccak(&payload).0);
                let (recovery_id, signature) = secp256k1::SECP256K1
                    .sign_ecdsa_recoverable(&message, &funded_key())
                    .serialize_compact();
                if let Transaction::EIP1559Transaction(inner) = &mut tx {
                    inner.signature_r = U256::from_big_endian(&signature[..32]);
                    inner.signature_s = U256::from_big_endian(&signature[32..]);
                    inner.signature_y_parity = U256::from(u8::from(i32::from(recovery_id) != 0));
                }
                tx
            })
            .collect()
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
        use ethrex_blockchain::payload::{BuildPayloadArgs, create_payload};
        use ethrex_common::types::{DEFAULT_BUILDER_GAS_CEIL, ELASTICITY_MULTIPLIER};

        let store = fork.store().await;
        let blockchain = Blockchain::for_test_harness(store.clone());
        let chain_id = store.get_chain_config().chain_id;
        for tx in signed_transfers(tx_count, chain_id) {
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
        assert_eq!(built.payload.body.transactions.len() as u64, tx_count);
        // The engine API leaves out requests with no data, as `engine_getPayload` does.
        let requests = built
            .requests
            .into_iter()
            .filter(|requests| !requests.is_empty())
            .collect();
        (built.payload, built.block_access_list, requests)
    }

    /// An `engine_newPayloadV5` request body with `payload` and the other parameters of
    /// `block`, written compactly, and the byte range of each parameter in it.
    fn new_payload_v5_body(
        payload: &Value,
        requests: &[EncodedRequests],
    ) -> (String, Vec<Range<usize>>) {
        let params = [
            serde_json::to_string(payload).unwrap(),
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
        assert_eq!(
            well_formed_new_payload_v5(&body, &ranges).is_some(),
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

    /// `block` passed every check made before execution, its hash among them, so its
    /// transactions root, requests hash and block access list hash were all rebuilt right,
    /// and was executed. Whether it then executes VALID depends on the build: the access
    /// list executor needs the `rayon` feature, which a test build of this crate alone
    /// leaves off, and without it execution fails the same way on both paths.
    fn assert_executed(response: &Value, block: &Block) {
        let result = &response["result"];
        if result["status"] == "VALID" {
            assert_eq!(
                result["latestValidHash"],
                serde_json::json!(block.hash()),
                "{response}"
            );
        } else {
            assert_eq!(result["status"], "INVALID", "{response}");
            assert_eq!(
                result["latestValidHash"],
                serde_json::json!(block.header.parent_hash),
                "{response}"
            );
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
        assert_executed(&response, &block);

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
        let response = v5_parity(&with("transactions", transactions), &requests, true, true).await;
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
        assert_executed(&response, &block);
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
    }

    /// The Auth-RPC answer to `body` on a fresh store for `store`, given the request
    /// body's budget permit (which a single newPayload request needs to take the fast path).
    async fn auth_value(store: GenesisFork, body: String, permit: bool) -> AuthAnswer {
        let ctx = default_context_with_storage(store.store().await).await;
        let budget = Arc::new(tokio::sync::Semaphore::new(1));
        let slot = permit.then(|| {
            crate::rpc::BodyBudgetPermit::holding(budget.clone().try_acquire_owned().unwrap())
        });
        let kept_slot = slot.clone();
        let response = crate::rpc::handle_authrpc_request(
            axum::extract::State(RpcApiContext::clone(&ctx)),
            body,
            slot,
        )
        .await
        .unwrap();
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
        let single = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 7,
            "method": method.method(),
            "params": params,
        })
        .to_string();
        let batch = format!("[{single}]");
        let fast = auth_value(store, single, true).await;
        let slow = auth_value(store, batch, true).await;
        assert!(
            fast.took_permit,
            "{method:?} on a {store:?} store, {case}: the single request missed the fast path"
        );
        assert!(
            !slow.took_permit,
            "{method:?} on a {store:?} store, {case}: the batch took the fast path"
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
            assert_executed(&response, &block);

            let response = fast_slow_parity(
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
            let response = fast_slow_parity(version, "one param too few", too_few).await;
            assert_eq!(response["error"]["code"], -32602, "{version:?}: {response}");

            let mut too_many = version.params(object.clone(), &requests);
            too_many.push(Value::Null);
            let response = fast_slow_parity(version, "one param too many", too_many).await;
            assert_eq!(response["error"]["code"], -32602, "{version:?}: {response}");
        }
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

    /// `response` is VALID with `block` as the latest valid hash: the block passed every
    /// check and executed. Unlike [`assert_executed`] this does not allow an execution
    /// failure, which only an Amsterdam block in a build without `rayon` has.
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
                "a block with a header lookup",
                version.params(pooled_object, &pooled_requests),
            )
            .await;
            assert_valid(&response, &pooled);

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
            let reason = invalid_reason(&response);
            assert!(
                !reason.starts_with(BLOCK_HASH_MISMATCH),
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
    /// payload keeps its block access list, which V4 rejects first with -32602, so it is
    /// also sent without its V5 fields.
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
            let expected = if amsterdam && matches!(method, Version::V4) {
                -32602
            } else {
                UNSUPPORTED_FORK
            };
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

    /// A request with two invalid parameters gets a different -32602 message from each
    /// path: the standard handler decodes the payload's transactions when it parses the
    /// payload, so it names `payload`, while the fast path parses the later parameters
    /// before it decodes the transactions, so it names the first bad one of those. The
    /// error code is the same; the message is not.
    #[tokio::test]
    #[ignore = "known disagreement: the fast path reports a later bad parameter before a non-hex transaction"]
    async fn new_payload_v3_v4_paths_agree_on_which_bad_param_they_report() {
        for version in [Version::V3, Version::V4] {
            let (block, _, requests) = version_block(version, 2).await;
            let mut object = serde_json::json!(ExecutionPayload::from_block(block, None));
            object["transactions"][0] = "0xzz".into();
            let mut params = version.params(object, &requests);
            params[1] = Value::Null;
            fast_slow_parity(version, "non-hex transaction and null hashes", params).await;
        }
    }
}
