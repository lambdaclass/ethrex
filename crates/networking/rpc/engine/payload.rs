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
use std::sync::Arc;
use tokio::sync::oneshot;
use tracing::{debug, error, info, warn};

use crate::engine::in_flight::{self, Role};
use crate::rpc::{RpcApiContext, RpcHandler};
use crate::types::payload::{
    ExecutionPayload, ExecutionPayloadBody, ExecutionPayloadBodyV2, ExecutionPayloadResponse,
    MIN_TRANSACTIONS_FOR_PAYLOAD_POOL, PayloadStatus, PayloadValidationStatus,
};
use crate::utils::RpcErr;
use crate::utils::{RpcRequest, RpcRequestId, parse_json_hex};

// The Engine API (Shanghai) only mandates supporting request sizes of at least 32 blocks.
// Cap at MAX_REQUEST_BLOCKS = 1024, the largest request a conforming consensus client makes.
// -> https://github.com/ethereum/consensus-specs/blob/a84880a47a88700d8dfa451c2a7cd4b3f309bd0d/specs/phase0/p2p-interface.md#configuration
const GET_PAYLOAD_BODIES_REQUEST_MAX_SIZE: u64 = 1024;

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
        let payload_status =
            handle_new_payload_v1_v2(&self.payload, block, claimed_header, context, None, false)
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
        let payload_status =
            handle_new_payload_v1_v2(&self.payload, block, claimed_header, context, None, false)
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
            &self.payload,
            context,
            block,
            claimed_header,
            self.expected_blob_versioned_hashes.clone(),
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
            &self.payload,
            context,
            block,
            claimed_header,
            self.expected_blob_versioned_hashes.clone(),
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

/// Parses an `engine_newPayloadV4` request body in a single pass, deserializing its params
/// straight into a [`NewPayloadV4Request`].
///
/// The usual path reads the request envelope first, capturing each param as raw JSON text,
/// and then parses that text again into the param's type: for a payload that is a second
/// pass over hundreds of kilobytes. Parsing the params inside the envelope needs the method
/// first, so only a single request object whose `method` comes before its `params` (the
/// order Lighthouse, for one, serializes its requests in) is parsed here. Any other body,
/// every malformed one included, returns `None`, and the caller parses it the usual way,
/// so the answer to it, and every error code, stays what it was.
pub(crate) fn parse_new_payload_v4_in_one_pass(
    body: &str,
) -> Option<(RpcRequestId, NewPayloadV4Request)> {
    serde_json::from_str::<OnePassNewPayloadV4>(body)
        .ok()
        .map(|parsed| (parsed.id, parsed.request))
}

const NEW_PAYLOAD_V4: &str = "engine_newPayloadV4";

/// An `engine_newPayloadV4` request object, accepted by [`parse_new_payload_v4_in_one_pass`]
/// only where the usual parse would accept it too: the same required fields, each at most
/// once, `jsonrpc` and `method` strings, unknown fields ignored, and exactly four params.
struct OnePassNewPayloadV4 {
    id: RpcRequestId,
    request: NewPayloadV4Request,
}

impl<'de> Deserialize<'de> for OnePassNewPayloadV4 {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer.deserialize_map(OnePassEnvelopeVisitor)
    }
}

struct OnePassEnvelopeVisitor;

impl<'de> serde::de::Visitor<'de> for OnePassEnvelopeVisitor {
    type Value = OnePassNewPayloadV4;

    fn expecting(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
        formatter
            .write_str("an engine_newPayloadV4 request object with its method before its params")
    }

    fn visit_map<A: serde::de::MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
        use serde::de::{Error, IgnoredAny};

        let mut id = None;
        let mut jsonrpc = false;
        let mut method = false;
        let mut request = None;
        while let Some(key) = map.next_key::<String>()? {
            match key.as_str() {
                "id" if id.is_none() => id = Some(map.next_value::<RpcRequestId>()?),
                "jsonrpc" if !jsonrpc => {
                    map.next_value::<String>()?;
                    jsonrpc = true;
                }
                "method" if !method => {
                    if map.next_value::<String>()? != NEW_PAYLOAD_V4 {
                        return Err(A::Error::custom("not an engine_newPayloadV4 request"));
                    }
                    method = true;
                }
                "params" if method && request.is_none() => {
                    request = Some(map.next_value_seed(NewPayloadV4Params)?);
                }
                "id" | "jsonrpc" | "method" | "params" => {
                    return Err(A::Error::custom(
                        "repeated field, or params before the method",
                    ));
                }
                _ => {
                    map.next_value::<IgnoredAny>()?;
                }
            }
        }
        match (id, jsonrpc, request) {
            (Some(id), true, Some(request)) => Ok(OnePassNewPayloadV4 { id, request }),
            _ => Err(A::Error::custom("missing field")),
        }
    }
}

/// The four `engine_newPayloadV4` params, deserialized in place.
struct NewPayloadV4Params;

impl<'de> serde::de::DeserializeSeed<'de> for NewPayloadV4Params {
    type Value = NewPayloadV4Request;

    fn deserialize<D: serde::Deserializer<'de>>(
        self,
        deserializer: D,
    ) -> Result<Self::Value, D::Error> {
        deserializer.deserialize_seq(self)
    }
}

impl<'de> serde::de::Visitor<'de> for NewPayloadV4Params {
    type Value = NewPayloadV4Request;

    fn expecting(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
        formatter.write_str("the four engine_newPayloadV4 params")
    }

    fn visit_seq<A: serde::de::SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
        use serde::de::{Error, IgnoredAny};

        let wrong_count = || A::Error::custom("expected 4 params");
        let request = NewPayloadV4Request {
            payload: seq.next_element()?.ok_or_else(wrong_count)?,
            expected_blob_versioned_hashes: seq.next_element()?.ok_or_else(wrong_count)?,
            parent_beacon_block_root: seq.next_element()?.ok_or_else(wrong_count)?,
            execution_requests: seq.next_element()?.ok_or_else(wrong_count)?,
        };
        if seq.next_element::<IgnoredAny>()?.is_some() {
            return Err(wrong_count());
        }
        Ok(request)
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

        // The header's `block_access_list_hash` commits to the BAL exactly as it came
        // over the wire, so it is hashed from the raw bytes rather than from a
        // re-encoding of the decoded list.
        // A payload that is not even an object is left for the full deserialization below
        // to reject.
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

        let chain_config = context.storage.get_chain_config();

        // Pre-Amsterdam timestamps must use V4, not V5. Per engine-API spec
        // (amsterdam.md): "Client software MUST return -38005: Unsupported fork
        // if the timestamp of the payload does not fall within the time frame of
        // the Amsterdam activation." Symmetric with the V4+Amsterdam case above.
        if !chain_config.is_amsterdam_activated(block.header.timestamp) {
            return Err(RpcErr::UnsupportedFork(format!(
                "{:?}",
                chain_config.get_fork(block.header.timestamp)
            )));
        }

        // EIP-7928 fork-boundary detector: V5 requires block_access_list_hash in
        // the header. If the payload's block_hash matches what a V4-style header
        // (without the field) would produce, the sender used the wrong API
        // version; reject with -32602 (InvalidParams) to match the EELS fixture
        // test_invalid_post_fork_block_without_bal_hash_field
        // [fork_BPO2ToAmsterdamAtTime15k-blockchain_test_engine]. Real
        // value-mismatch tests don't match this alternate and fall through to
        // PayloadStatus.INVALID.
        if block.hash() != self.payload.block_hash {
            let mut alt_header = block.header.clone();
            alt_header.block_access_list_hash = None;
            let alt_hash = alt_header.compute_block_hash(&ethrex_crypto::NativeCrypto);
            if alt_hash == self.payload.block_hash {
                return Err(RpcErr::WrongParam(
                    "engine_newPayloadV5 received header missing block_access_list_hash field"
                        .to_string(),
                ));
            }
        }

        let bal = self.payload.block_access_list.clone();
        let payload_status = handle_new_payload_v4(
            &self.payload,
            context,
            block,
            claimed_header,
            self.expected_blob_versioned_hashes.clone(),
            bal,
            make_witness,
        )
        .await?;
        serde_json::to_value(payload_status).map_err(|error| RpcErr::Internal(error.to_string()))
    }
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
    claimed_header: &mut ClaimedBlockHeader,
    context: &RpcApiContext,
) -> Result<Option<PayloadStatus>, RpcErr> {
    let (block_record, parent_record) = claimed_header
        .invalid_records(block, &context.storage)
        .await;

    // Check if the block has already been invalidated
    if let Some(latest_valid_hash) = block_record? {
        return Ok(Some(PayloadStatus::invalid_with(
            latest_valid_hash,
            "Header has been previously invalidated.".into(),
        )));
    }

    // Check if the parent block has already been invalidated
    if let Some(latest_valid_hash) = parent_record? {
        // Invalidate child too
        context
            .storage
            .set_latest_valid_ancestor(block.header.hash(), latest_valid_hash)
            .await?;
        return Ok(Some(PayloadStatus::invalid_with(
            latest_valid_hash,
            "Parent header has been previously invalidated.".into(),
        )));
    }

    Ok(None)
}

async fn handle_new_payload_v1_v2(
    payload: &ExecutionPayload,
    block: Block,
    mut claimed_header: ClaimedBlockHeader,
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
    if let Err(RpcErr::Internal(error_msg)) = validate_block_hash(payload, &block) {
        return Ok(PayloadStatus::invalid_with_err(&error_msg));
    }

    // Check for invalid ancestors
    if let Some(status) = validate_ancestors(&block, &mut claimed_header, &context).await? {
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
        payload,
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

async fn handle_new_payload_v3(
    payload: &ExecutionPayload,
    context: RpcApiContext,
    block: Block,
    claimed_header: ClaimedBlockHeader,
    expected_blob_versioned_hashes: Vec<H256>,
    bal: Option<BlockAccessList>,
    make_witness: bool,
) -> Result<PayloadStatus, RpcErr> {
    // V3 specific: validate blob hashes
    let blob_versioned_hashes: Vec<H256> = block
        .body
        .transactions
        .iter()
        .flat_map(|tx| tx.blob_versioned_hashes())
        .collect();

    if expected_blob_versioned_hashes != blob_versioned_hashes {
        return Ok(PayloadStatus::invalid_with_err(
            "Invalid blob_versioned_hashes",
        ));
    }

    handle_new_payload_v1_v2(payload, block, claimed_header, context, bal, make_witness).await
}

async fn handle_new_payload_v4(
    payload: &ExecutionPayload,
    context: RpcApiContext,
    block: Block,
    claimed_header: ClaimedBlockHeader,
    expected_blob_versioned_hashes: Vec<H256>,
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
        payload,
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

    payload.clone().into_block(
        parent_beacon_block_root,
        requests_hash,
        block_access_list_hash,
    )
}

/// What the store holds about the block a payload claims to be, looked up by the
/// payload's claimed hashes before they have been checked: the block's stored header,
/// and whether it or its parent is recorded as invalid.
struct ClaimedBlockHeader {
    claimed_hash: H256,
    /// The parent the payload names.
    parent_hash: H256,
    /// `None` when the lookup was left for when the header is needed.
    lookup: Option<Result<Option<BlockHeader>, StoreError>>,
    /// The invalid-chain records of the claimed block and of its parent, looked up
    /// while the block is decoded. `None` once read.
    invalid_records: Option<tokio::task::JoinHandle<InvalidRecords>>,
}

/// The invalid-chain records (`Store::get_latest_valid_ancestor`) of a block and of its
/// parent, in that order: the latest valid ancestor of each one recorded as invalid.
type InvalidRecords = (
    Result<Option<H256>, StoreError>,
    Result<Option<H256>, StoreError>,
);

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

    /// The invalid-chain records of `block` and of its parent: the lookups made while the
    /// block was decoded, for each hash they were made with, and new lookups otherwise.
    async fn invalid_records(&mut self, block: &Block, storage: &Store) -> InvalidRecords {
        let (block_record, parent_record) = match self.invalid_records.take() {
            Some(lookups) => match lookups.await {
                Ok((block_record, parent_record)) => (Some(block_record), Some(parent_record)),
                Err(error) => {
                    let error = format!(
                        "Failed to look up the invalid-chain records of block {:#x}: {error}",
                        self.claimed_hash
                    );
                    (
                        Some(Err(StoreError::Custom(error.clone()))),
                        Some(Err(StoreError::Custom(error))),
                    )
                }
            },
            None => (None, None),
        };
        let block_hash = block.hash();
        let block_record = match block_record {
            Some(record) if self.claimed_hash == block_hash => record,
            _ => storage.get_latest_valid_ancestor(block_hash).await,
        };
        let parent_hash = block.header.parent_hash;
        let parent_record = match parent_record {
            Some(record) if self.parent_hash == parent_hash => record,
            _ => storage.get_latest_valid_ancestor(parent_hash).await,
        };
        (block_record, parent_record)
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
///
/// Whether the claimed block or its parent is recorded as invalid is looked up the same
/// way, for every payload: each of those reads goes to a blocking thread anyway, so
/// starting both at once, before the block is decoded, costs one task spawn and takes
/// them off the path that validates the block.
async fn get_block_and_claimed_header_from_payload(
    payload: &ExecutionPayload,
    parent_beacon_block_root: Option<H256>,
    requests_hash: Option<H256>,
    block_access_list_hash: Option<H256>,
    storage: &Store,
) -> Result<(Block, ClaimedBlockHeader), RLPDecodeError> {
    let claimed_hash = payload.block_hash;
    let parent_hash = payload.parent_hash;
    let invalid_records = {
        let storage = storage.clone();
        tokio::spawn(async move {
            tokio::join!(
                storage.get_latest_valid_ancestor(claimed_hash),
                storage.get_latest_valid_ancestor(parent_hash),
            )
        })
    };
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
            parent_hash,
            lookup,
            invalid_records: Some(invalid_records),
        },
    ))
}

fn validate_block_hash(payload: &ExecutionPayload, block: &Block) -> Result<(), RpcErr> {
    let block_hash = payload.block_hash;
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
    payload: &ExecutionPayload,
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
    let mut reexecuting_canonical_block = false;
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
        let state_materialized = storage.is_state_in_layer_cache(known_header.state_root)?
            || storage.has_state_root(known_header.state_root)?;
        if state_materialized {
            return payload_status_for_existing_block(
                &block,
                &context.storage,
                &context.blockchain,
                make_witness,
            )
            .await;
        }
        // Header known but our state was evicted. Only re-execute when we can:
        // the parent state must be reachable (cache, disk, or overlay-backed)
        // for execution to make progress. Otherwise preserve the legacy
        // snap-sync fast-path and reply VALID without re-execution.
        let parent_reachable = match storage.get_block_header_by_hash(block.header.parent_hash)? {
            Some(parent) => {
                storage.is_state_in_layer_cache(parent.state_root)?
                    || storage.has_state_root(parent.state_root)?
            }
            None => false,
        };
        if !parent_reachable {
            return payload_status_for_existing_block(
                &block,
                &context.storage,
                &context.blockchain,
                make_witness,
            )
            .await;
        }
        reexecuting_canonical_block = block_number <= storage.get_latest_block_number()?
            && storage.get_canonical_block_hash_sync(block_number)? == Some(block_hash);
        // Fall through ; execution below will rebuild the layer.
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
    // on disk). Stash the block in HEADERS+BODIES and return ACCEPTED; a later
    // forkchoiceUpdated pointing at this block (or a descendant) will drive
    // the deep-reorg apply path. Matches geth's `eth/catalyst/api.go` behavior
    // with the `HasBlockAndState` predicate.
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
            storage.add_block(block).await?;
            return Ok(PayloadStatus::accepted());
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
    let outcome = match in_flight_payloads.join_or_start(block_hash, || {
        enqueue_block(context, block, bal, make_witness, parent_header)
    }) {
        Ok(Role::Follower { outcome }) => outcome,
        Ok(Role::Leader {
            outcome,
            completion,
            enqueued: execution_result,
        }) => {
            debug!(%block_hash, %block_number, "Executing payload");
            let execution = PayloadExecution {
                storage: context.storage.clone(),
                blockchain: context.blockchain.clone(),
                syncer: syncer.clone(),
                payload: payload.clone_without_block_access_list(),
                block_hash,
                block_number,
                latest_valid_hash,
                reexecuting_canonical_block,
                make_witness,
                parent_beacon_block_root,
                requests_hash,
                block_access_list_hash,
            };
            // A task of its own, so the block's status, and its bad-block record, is
            // completed even if every request for it has gone away.
            tokio::spawn(async move {
                let result = match execution_result.await {
                    Ok(result) => result,
                    Err(e) => Err(ChainError::Custom(format!(
                        "failed to receive block execution result: {e}"
                    ))),
                };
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
        let block = rebuild_block(
            payload,
            parent_beacon_block_root,
            requests_hash,
            block_access_list_hash,
        )?;
        status =
            payload_status_for_existing_block(&block, &context.storage, &context.blockchain, true)
                .await?;
    }
    Ok(status)
}

/// What classifying a block's execution needs, owned so it can outlive the requests for
/// the block. Not an `RpcApiContext`: a clone of one holds the block executor's channel
/// open, which would keep the executor alive while a cancelled request's block runs.
struct PayloadExecution {
    storage: Store,
    blockchain: Arc<Blockchain>,
    syncer: Arc<SyncManager>,
    /// Without its block access list, which rebuilding the block doesn't need.
    payload: ExecutionPayload,
    block_hash: H256,
    block_number: BlockNumber,
    latest_valid_hash: H256,
    reexecuting_canonical_block: bool,
    make_witness: bool,
    parent_beacon_block_root: Option<H256>,
    requests_hash: Option<H256>,
    block_access_list_hash: Option<H256>,
}

fn rebuild_block(
    payload: &ExecutionPayload,
    parent_beacon_block_root: Option<H256>,
    requests_hash: Option<H256>,
    block_access_list_hash: Option<H256>,
) -> Result<Block, RpcErr> {
    get_block_from_payload(
        payload,
        parent_beacon_block_root,
        requests_hash,
        block_access_list_hash,
    )
    .map_err(|e| RpcErr::Internal(format!("failed to rebuild the block from its payload: {e}")))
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
        rebuild_block(
            &payload,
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
            if reexecuting_canonical_block =>
        {
            error!(%block_hash, %block_number, "Re-executing a canonical block failed, keeping it: {error}");
            payload_status_for_existing_block(
                &rebuild_bad_block()?,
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

async fn payload_status_for_existing_block(
    block: &Block,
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
            parent_hash: block.header.parent_hash,
            lookup,
            invalid_records: None,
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

    /// The invalid-chain records looked up while the block decodes stand only for the
    /// hashes they were looked up with; for any other hash the store is asked again.
    #[tokio::test]
    async fn invalid_records_are_used_only_for_the_hashes_looked_up() {
        let store = genesis_store().await;
        let block = Block::default();
        let (recorded_for_block, recorded_for_parent) =
            (H256::repeat_byte(0x11), H256::repeat_byte(0x22));
        let claimed = |claimed_hash, parent_hash| ClaimedBlockHeader {
            claimed_hash,
            parent_hash,
            lookup: None,
            invalid_records: Some(tokio::spawn(async move {
                (Ok(Some(recorded_for_block)), Ok(Some(recorded_for_parent)))
            })),
        };

        let (block_record, parent_record) = claimed(block.hash(), block.header.parent_hash)
            .invalid_records(&block, &store)
            .await;
        assert_eq!(block_record.unwrap(), Some(recorded_for_block));
        assert_eq!(parent_record.unwrap(), Some(recorded_for_parent));

        // Looked up for other hashes: the store, which records nothing, answers.
        let other = H256::repeat_byte(0x33);
        let (block_record, parent_record) =
            claimed(other, other).invalid_records(&block, &store).await;
        assert_eq!(block_record.unwrap(), None);
        assert_eq!(parent_record.unwrap(), None);
    }

    /// A payload whose parent is recorded as invalid is INVALID with the parent's latest
    /// valid ancestor, and is itself recorded as invalid, so the same payload sent again
    /// is answered from its own record.
    #[tokio::test]
    async fn new_payload_answers_from_the_invalid_chain_records() {
        let (block, store) = prague_block_and_store().await;
        let ctx = default_context_with_storage(store).await;
        let payload = ExecutionPayload::from_block(block.clone(), None);
        let latest_valid = H256::repeat_byte(0x44);
        ctx.storage
            .set_latest_valid_ancestor(block.header.parent_hash, latest_valid)
            .await
            .unwrap();

        let response = new_payload_v4(&ctx, &payload).await;
        assert_eq!(response["status"], "INVALID", "{response:?}");
        assert_eq!(response["latestValidHash"], serde_json::json!(latest_valid));
        assert_eq!(
            response["validationError"],
            "Parent header has been previously invalidated."
        );
        assert_eq!(
            ctx.storage
                .get_latest_valid_ancestor(block.hash())
                .await
                .unwrap(),
            Some(latest_valid)
        );

        let response = new_payload_v4(&ctx, &payload).await;
        assert_eq!(response["status"], "INVALID", "{response:?}");
        assert_eq!(response["latestValidHash"], serde_json::json!(latest_valid));
        assert_eq!(
            response["validationError"],
            "Header has been previously invalidated."
        );
    }

    /// The params of an `engine_newPayloadV4` request for `payload`, as JSON text.
    fn new_payload_v4_params_text(payload: &ExecutionPayload) -> String {
        serde_json::json!([
            payload,
            vec![H256::repeat_byte(3)],
            H256::repeat_byte(4),
            vec![EncodedRequests(Bytes::from_static(&[0x00, 0x01]))],
        ])
        .to_string()
    }

    /// An `engine_newPayloadV4` request body for `payload`, with `method` before or after
    /// `params`.
    fn new_payload_v4_body(payload: &ExecutionPayload, method_first: bool) -> String {
        let params = new_payload_v4_params_text(payload);
        if method_first {
            format!(
                r#"{{"jsonrpc":"2.0","id":7,"method":"engine_newPayloadV4","params":{params}}}"#
            )
        } else {
            format!(
                r#"{{"jsonrpc":"2.0","id":7,"params":{params},"method":"engine_newPayloadV4"}}"#
            )
        }
    }

    #[test]
    fn one_pass_parse_matches_the_two_pass_parse() {
        use crate::rpc::RpcRequestWrapper;

        let payload = ExecutionPayload {
            transactions: encoded_transactions(3),
            ..v4_payload()
        };
        let body = new_payload_v4_body(&payload, true);

        let (id, one_pass) = parse_new_payload_v4_in_one_pass(&body).expect("one-pass parse");
        let Ok(RpcRequestWrapper::Single(request)) = serde_json::from_str(&body) else {
            panic!("a single request")
        };
        let two_pass = NewPayloadV4Request::parse(&request.params).expect("two-pass parse");

        assert_eq!(serde_json::json!(id), serde_json::json!(request.id));
        assert_eq!(
            serde_json::json!(one_pass.payload),
            serde_json::json!(two_pass.payload)
        );
        assert_eq!(
            one_pass.expected_blob_versioned_hashes,
            two_pass.expected_blob_versioned_hashes
        );
        assert_eq!(
            one_pass.parent_beacon_block_root,
            two_pass.parent_beacon_block_root
        );
        assert_eq!(
            serde_json::json!(one_pass.execution_requests),
            serde_json::json!(two_pass.execution_requests)
        );
    }

    /// Every body the single pass cannot answer exactly as the usual parse would is left
    /// to the usual parse.
    #[test]
    fn one_pass_parse_declines_what_the_usual_parse_must_answer() {
        let params = new_payload_v4_params_text(&v4_payload());
        let three = serde_json::json!([v4_payload(), Vec::<H256>::new(), H256::zero()]).to_string();
        let five = serde_json::json!([
            v4_payload(),
            Vec::<H256>::new(),
            H256::zero(),
            Vec::<EncodedRequests>::new(),
            1
        ])
        .to_string();
        let declined = [
            (
                "params before method",
                new_payload_v4_body(&v4_payload(), false),
            ),
            (
                "another method",
                format!(r#"{{"jsonrpc":"2.0","id":1,"method":"engine_newPayloadV3","params":{params}}}"#),
            ),
            (
                "three params",
                format!(r#"{{"jsonrpc":"2.0","id":1,"method":"engine_newPayloadV4","params":{three}}}"#),
            ),
            (
                "five params",
                format!(r#"{{"jsonrpc":"2.0","id":1,"method":"engine_newPayloadV4","params":{five}}}"#),
            ),
            (
                "null params",
                r#"{"jsonrpc":"2.0","id":1,"method":"engine_newPayloadV4","params":null}"#.to_string(),
            ),
            (
                "malformed payload",
                r#"{"jsonrpc":"2.0","id":1,"method":"engine_newPayloadV4","params":[{"transactions":"0x"},[],"0x00",[]]}"#.to_string(),
            ),
            (
                "repeated method",
                format!(r#"{{"jsonrpc":"2.0","id":1,"method":"engine_newPayloadV4","method":"engine_newPayloadV4","params":{params}}}"#),
            ),
            (
                "missing id",
                format!(r#"{{"jsonrpc":"2.0","method":"engine_newPayloadV4","params":{params}}}"#),
            ),
            (
                "missing jsonrpc",
                format!(r#"{{"id":1,"method":"engine_newPayloadV4","params":{params}}}"#),
            ),
            (
                "jsonrpc not a string",
                format!(r#"{{"jsonrpc":2,"id":1,"method":"engine_newPayloadV4","params":{params}}}"#),
            ),
            (
                "batch",
                format!(r#"[{{"jsonrpc":"2.0","id":1,"method":"engine_newPayloadV4","params":{params}}}]"#),
            ),
            (
                "trailing characters",
                format!("{}x", new_payload_v4_body(&v4_payload(), true)),
            ),
        ];
        for (case, body) in declined {
            assert!(
                parse_new_payload_v4_in_one_pass(&body).is_none(),
                "{case} must take the usual path"
            );
        }

        // Unknown members are skipped, as the usual parse skips them, and the id may
        // be a string.
        let accepted = format!(
            r#"{{"jsonrpc":"2.0","extra":{{"nested":[1,2]}},"id":"a","method":"engine_newPayloadV4","params":{params}}}"#
        );
        let (id, _) = parse_new_payload_v4_in_one_pass(&accepted).expect("accepted");
        assert_eq!(serde_json::json!(id), serde_json::json!("a"));
    }

    /// The Auth-RPC port answers an `engine_newPayloadV4` request the single pass parses
    /// exactly as it answers the same request in an order only the usual parse takes,
    /// errors included.
    #[tokio::test]
    async fn authrpc_answers_new_payload_v4_alike_in_either_member_order() {
        use crate::rpc::handle_authrpc_request;
        use axum::extract::State;

        let ctx = default_context_with_storage(genesis_store().await).await;
        let answer = |body: String| {
            let ctx = ctx.clone();
            async move {
                Box::pin(handle_authrpc_request(State(ctx), body))
                    .await
                    .expect("a JSON-RPC response")
                    .0
            }
        };

        // Decodes, but claims a block hash that is not its header's: INVALID.
        let payload = ExecutionPayload {
            transactions: encoded_transactions(2),
            ..v4_payload()
        };
        let fast = answer(new_payload_v4_body(&payload, true)).await;
        let usual = answer(new_payload_v4_body(&payload, false)).await;
        assert_eq!(fast, usual);
        assert_eq!(fast["id"], 7, "{fast}");
        assert_eq!(fast["result"]["status"], "INVALID", "{fast}");

        // A payload that does not deserialize: -32602 with the request's id.
        let malformed = |method_first: bool| {
            let params = r#"[{"transactions":"0x"},[],"0x00",[]]"#;
            if method_first {
                format!(
                    r#"{{"jsonrpc":"2.0","id":7,"method":"engine_newPayloadV4","params":{params}}}"#
                )
            } else {
                format!(
                    r#"{{"jsonrpc":"2.0","id":7,"params":{params},"method":"engine_newPayloadV4"}}"#
                )
            }
        };
        let fast = answer(malformed(true)).await;
        assert_eq!(fast, answer(malformed(false)).await);
        assert_eq!(fast["error"]["code"], -32602, "{fast}");
        assert_eq!(fast["id"], 7, "{fast}");

        // Three params instead of four: -32602.
        let three = serde_json::json!([payload, Vec::<H256>::new(), H256::zero()]).to_string();
        let fast = answer(format!(
            r#"{{"jsonrpc":"2.0","id":7,"method":"engine_newPayloadV4","params":{three}}}"#
        ))
        .await;
        assert_eq!(fast["error"]["code"], -32602, "{fast}");

        // A body that is not a request at all: -32600 with a null id.
        let broken = answer(r#"{"jsonrpc":"2.0","id":7,"method":"#.to_string()).await;
        assert_eq!(broken["error"]["code"], -32600, "{broken}");
        assert_eq!(broken["id"], Value::Null, "{broken}");
    }
}
