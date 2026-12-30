use ethrex_common::{
    H256,
    types::{Block, BlockBody, BlockHeader, block_access_list::BlockAccessList},
};
use ethrex_rlp::encode::RLPEncode;
use ethrex_rpc::test_utils::raw_params;
use ethrex_rpc::{
    engine::payload::NewPayloadV5Request, rpc::RpcHandler,
    test_utils::default_context_with_storage, utils::RpcErrorMetadata,
};
use ethrex_storage::{EngineType, Store};
use serde_json::{Value, json};

use ethrex_rpc::test_utils::TestContext;

/// A context on the `l1-bal.json` genesis, which activates Amsterdam at timestamp 0.
async fn amsterdam_context() -> TestContext {
    let genesis = ethrex_common::types::Genesis::try_from(std::path::Path::new(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../fixtures/genesis/l1-bal.json"
    )))
    .expect("load l1-bal genesis");
    let mut store = Store::new("test", EngineType::InMemory).expect("store");
    store
        .add_initial_state(genesis)
        .await
        .expect("add genesis state");
    default_context_with_storage(store).await
}

/// Build the 4-element engine_newPayloadV5 params with the given `blockAccessList`
/// JSON value spliced into an otherwise well-formed payload object.
fn v5_params(bal: Option<Value>) -> Option<Vec<Value>> {
    let payload = ethrex_rpc::types::payload::ExecutionPayload::from_block(
        Block::new(BlockHeader::default(), BlockBody::default()),
        None,
    );
    let mut payload_json = serde_json::to_value(payload).expect("payload to json");
    match bal {
        Some(v) => {
            payload_json["blockAccessList"] = v;
        }
        None => {
            payload_json
                .as_object_mut()
                .expect("payload object")
                .remove("blockAccessList");
        }
    }
    Some(vec![
        payload_json,
        json!([]),
        json!(H256::zero()),
        json!([]),
    ])
}

/// Fills in the payload fields Amsterdam requires besides the block access list.
fn complete_amsterdam_fields(params: &mut Option<Vec<Value>>) {
    let payload = &mut params.as_mut().expect("params")[0];
    payload["withdrawals"] = json!([]);
    payload["blobGasUsed"] = json!("0x0");
    payload["excessBlobGas"] = json!("0x0");
    payload["slotNumber"] = json!("0x0");
}

/// amsterdam.md newPayloadV5 spec 3: a `blockAccessList` that is well-formed DATA but
/// not a valid RLP encoding of the BAL MUST produce
/// `{status: INVALID, latestValidHash: null}` — a payload status, not -32602. The fork
/// (spec 1) and the other payload fields are checked first, so the payload is otherwise
/// a complete Amsterdam one.
#[tokio::test]
async fn undecodable_bal_returns_invalid_status_not_an_error() {
    // 0xde opens a 30-byte RLP list but only 3 bytes follow: valid DATA, invalid RLP.
    let mut params = v5_params(Some(json!("0xdeadbeef")));
    complete_amsterdam_fields(&mut params);

    let request = NewPayloadV5Request::parse(&raw_params(&params)).expect("parse must not fail");
    assert_eq!(
        request.raw_block_access_list.as_deref(),
        Some(&[0xde, 0xad, 0xbe, 0xef][..]),
        "the bytes of the BAL must be kept as received"
    );

    let ctx = amsterdam_context().await;
    let response = request
        .handle(ctx.clone())
        .await
        .expect("must be a result, not an error");
    assert_eq!(response["status"], "INVALID");
    assert_eq!(response["latestValidHash"], Value::Null);
    assert!(
        response["validationError"].is_string(),
        "validationError should carry the reason, got {response:?}"
    );
}

/// A valid RLP BAL (here the empty list) goes on into regular validation, with the bytes it
/// came as: the payload is INVALID for its block hash, and not for its BAL.
#[tokio::test]
async fn well_formed_bal_goes_on_to_block_validation() {
    let encoded = BlockAccessList::default().encode_to_vec();
    let mut params = v5_params(Some(json!(format!("0x{}", hex::encode(&encoded)))));
    complete_amsterdam_fields(&mut params);

    let request = NewPayloadV5Request::parse(&raw_params(&params)).expect("parse");
    assert_eq!(
        request.raw_block_access_list.as_deref(),
        Some(encoded.as_slice())
    );

    let ctx = amsterdam_context().await;
    let response = request
        .handle(ctx.clone())
        .await
        .expect("must be a result, not an error");
    assert_eq!(response["status"], "INVALID");
    let reason = response["validationError"].as_str().expect("a reason");
    assert!(!reason.contains("BAL"), "{reason}");
}

/// amsterdam.md newPayloadV5 spec 2 (unchanged): a MISSING blockAccessList stays a
/// -32602 error — the INVALID-status rule is only for present-but-undecodable values.
/// A list given as `null` is a missing one. The payload is otherwise a complete Amsterdam
/// one, so only the list is missing.
#[tokio::test]
async fn missing_bal_still_returns_invalid_params() {
    for missing in [None, Some(Value::Null)] {
        let mut params = v5_params(missing);
        complete_amsterdam_fields(&mut params);
        let request = NewPayloadV5Request::parse(&raw_params(&params)).expect("parse");
        assert!(request.raw_block_access_list.is_none());

        let ctx = amsterdam_context().await;
        let err = request
            .handle(ctx.clone())
            .await
            .expect_err("must be an error");
        let metadata = RpcErrorMetadata::from(err);
        assert_eq!(metadata.code, -32602);
        assert!(
            metadata.message.contains("block_access_list"),
            "the missing list must be the reason, got {}",
            metadata.message
        );
    }
}

/// A schema-invalid value (missing the mandatory 0x prefix) is not "undecodable RLP";
/// it fails DATA validation and stays -32602 at parse time.
#[test]
fn schema_invalid_bal_still_fails_parse_with_invalid_params() {
    let params = v5_params(Some(json!("deadbeef")));
    let Err(err) = NewPayloadV5Request::parse(&raw_params(&params)) else {
        panic!("parse must fail for an unprefixed blockAccessList");
    };
    let metadata = RpcErrorMetadata::from(err);
    assert_eq!(metadata.code, -32602);
}
