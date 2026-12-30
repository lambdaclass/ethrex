use std::{fs::File, io::BufReader, path::PathBuf};

use bytes::Bytes;
use ethrex_blockchain::{
    Blockchain,
    fork_choice::apply_fork_choice,
    payload::{BuildPayloadArgs, create_payload},
};
use ethrex_common::{
    H160, H256,
    types::{Block, BlockHeader, DEFAULT_BUILDER_GAS_CEIL, ELASTICITY_MULTIPLIER, Genesis},
};
use ethrex_rpc::engine::fork_choice::{
    ForkChoiceUpdatedV1, ForkChoiceUpdatedV2, ForkChoiceUpdatedV3, ForkChoiceUpdatedV4,
};
use ethrex_rpc::engine::payload::GetPayloadV5Request;
use ethrex_rpc::rpc::{RpcApiContext, RpcHandler, WebSocketConfig};
use ethrex_rpc::subscription_manager::{
    SUBSCRIBER_CHANNEL_CAPACITY, SubscriptionManager, SubscriptionManagerProtocol,
};
use ethrex_rpc::test_utils::default_context_with_storage;
use ethrex_rpc::types::fork_choice::{ForkChoiceState, PayloadAttributesV3, PayloadAttributesV4};
use ethrex_rpc::types::payload::ExecutionPayloadResponse;
use ethrex_rpc::utils::{RpcErr, RpcErrorMetadata, RpcRequest};
use ethrex_storage::{EngineType, Store};

fn workspace_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("..")
}

use ethrex_rpc::test_utils::TestContext;

async fn test_store() -> Store {
    let file = File::open(workspace_root().join("fixtures/genesis/execution-api.json"))
        .expect("Failed to open genesis file");
    let reader = BufReader::new(file);
    let genesis = serde_json::from_reader(reader).expect("Failed to deserialize genesis file");
    let mut store =
        Store::new("store.db", EngineType::InMemory).expect("Failed to build DB for testing");
    store
        .add_initial_state(genesis)
        .await
        .expect("Failed to add genesis state");
    store
}

async fn new_block(store: &Store, parent: &BlockHeader) -> Block {
    let args = BuildPayloadArgs {
        parent: parent.hash(),
        timestamp: parent.timestamp + 12,
        fee_recipient: H160::random(),
        random: H256::random(),
        withdrawals: Some(Vec::new()),
        beacon_root: Some(H256::random()),
        slot_number: None,
        version: 1,
        elasticity_multiplier: ELASTICITY_MULTIPLIER,
        gas_ceil: DEFAULT_BUILDER_GAS_CEIL,
    };
    let blockchain = Blockchain::default_with_store(store.clone());
    let block = create_payload(&args, store, Bytes::new()).unwrap();
    blockchain.build_payload(block).unwrap().payload
}

async fn context_with_built_payload_at(timestamp: u64, payload_id: u64) -> TestContext {
    let mut storage = test_store().await;
    let mut chain_config = storage.get_chain_config();
    chain_config.osaka_time = Some(0);
    chain_config.amsterdam_time = Some(10);
    storage.set_chain_config(&chain_config).await.unwrap();

    let genesis_header = storage.get_block_header(0).unwrap().unwrap();
    let args = BuildPayloadArgs {
        parent: genesis_header.hash(),
        timestamp,
        fee_recipient: H160::random(),
        random: H256::random(),
        withdrawals: Some(Vec::new()),
        beacon_root: Some(H256::random()),
        slot_number: None,
        version: 1,
        elasticity_multiplier: ELASTICITY_MULTIPLIER,
        gas_ceil: DEFAULT_BUILDER_GAS_CEIL,
    };
    let payload = create_payload(&args, &storage, Bytes::new()).unwrap();
    let context = default_context_with_storage(storage).await;
    context
        .blockchain
        .clone()
        .initiate_payload_build(payload, payload_id)
        .await
        .expect("initiate_payload_build");

    context
}

#[tokio::test]
async fn get_payload_v5_accepts_osaka_payload_before_amsterdam() {
    let payload_id = 1;
    let context = context_with_built_payload_at(9, payload_id).await;

    let response = GetPayloadV5Request { payload_id }
        .handle(context.clone())
        .await
        .unwrap();
    let response: ExecutionPayloadResponse = serde_json::from_value(response).unwrap();

    assert_eq!(response.execution_payload.timestamp, 9);
}

#[tokio::test]
async fn get_payload_v5_rejects_amsterdam_payload() {
    let payload_id = 1;
    let context = context_with_built_payload_at(10, payload_id).await;

    let err = GetPayloadV5Request { payload_id }
        .handle(context.clone())
        .await
        .unwrap_err();

    assert!(matches!(err, RpcErr::UnsupportedFork(_)));
}

// Regression test for execution-apis PR #786: when engine_forkchoiceUpdatedV3
// receives a head that is a VALID canonical ancestor of the latest known
// finalized block, the response MUST be {payloadStatus: VALID, payloadId: null}
// and the client MUST NOT begin a payload build process — even when
// payloadAttributes is non-null.
#[tokio::test]
async fn test_fcu_v3_finalized_ancestor_returns_valid_with_null_payload_id() {
    let store = test_store().await;
    let genesis_header = store.get_block_header(0).unwrap().unwrap();
    let blockchain = Blockchain::default_with_store(store.clone());

    let block_1 = new_block(&store, &genesis_header).await;
    let hash_1 = block_1.hash();
    blockchain.add_block(block_1.clone()).unwrap();

    let block_2 = new_block(&store, &block_1.header).await;
    let hash_2 = block_2.hash();
    blockchain.add_block(block_2.clone()).unwrap();

    // head = block_2 (latest tip), safe = finalized = block_1.
    // After this, block_1 is canonical, finalized number == 1, latest == 2.
    apply_fork_choice(&store, hash_2, hash_1, hash_1, None)
        .await
        .expect("apply_fork_choice failed");

    // Now drive engine_forkchoiceUpdatedV3 with head = block_1 (finalized ancestor)
    // and non-null payloadAttributes. The guard in apply_fork_choice should
    // return InvalidForkChoice::NewHeadAlreadyCanonical, which the RPC layer
    // must translate into VALID + null payloadId without calling build_payload.
    let attrs_timestamp = block_1.header.timestamp + 12;
    let body = format!(
        r#"{{
            "jsonrpc": "2.0",
            "method": "engine_forkchoiceUpdatedV3",
            "params": [
                {{
                    "headBlockHash": "{hash_1:#x}",
                    "safeBlockHash": "{hash_1:#x}",
                    "finalizedBlockHash": "{hash_1:#x}"
                }},
                {{
                    "timestamp": "{attrs_timestamp:#x}",
                    "prevRandao": "0x0000000000000000000000000000000000000000000000000000000000000001",
                    "suggestedFeeRecipient": "0x0000000000000000000000000000000000000000",
                    "withdrawals": [],
                    "parentBeaconBlockRoot": "0x0000000000000000000000000000000000000000000000000000000000000002"
                }}
            ],
            "id": 1
        }}"#
    );
    let request: RpcRequest = serde_json::from_str(&body).expect("valid FCU request");

    let context = default_context_with_storage(store).await;
    let response = ForkChoiceUpdatedV3::call(&request, context.clone())
        .await
        .expect("FCU V3 call should succeed");

    assert_eq!(
        response["payloadStatus"]["status"], "VALID",
        "payloadStatus.status must be VALID per execution-apis PR #786"
    );
    assert_eq!(
        response["payloadStatus"]["latestValidHash"],
        format!("{hash_1:#x}"),
        "latestValidHash must echo the head hash"
    );
    assert!(
        response["payloadId"].is_null(),
        "payloadId must be null when head is a finalized ancestor; got {:?}",
        response["payloadId"]
    );
}

/// `engine_forkchoiceUpdatedV3` with `head`, `safe` and `finalized`, and no payload
/// attributes.
fn fcu_v3_request(head: H256, safe: H256, finalized: H256) -> RpcRequest {
    serde_json::from_value(serde_json::json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "engine_forkchoiceUpdatedV3",
        "params": [
            {
                "headBlockHash": format!("{head:#x}"),
                "safeBlockHash": format!("{safe:#x}"),
                "finalizedBlockHash": format!("{finalized:#x}"),
            },
            null,
        ],
    }))
    .expect("valid FCU request")
}

/// A forkchoice update SHALL notify `newHeads` subscribers of the head it makes canonical
/// once: an update that advances the chain and a reorg to a sibling at the same height
/// are notified, and an update that keeps the head, whether it moves only the safe and
/// finalized blocks or repeats the last update, is not.
#[tokio::test]
async fn forkchoice_updates_notify_each_new_head_once() {
    let store = test_store().await;
    let genesis_header = store.get_block_header(0).unwrap().unwrap();
    let blockchain = Blockchain::default_with_store(store.clone());
    let block_1 = new_block(&store, &genesis_header).await;
    blockchain.add_block(block_1.clone()).unwrap();
    let block_2 = new_block(&store, &block_1.header).await;
    blockchain.add_block(block_2.clone()).unwrap();
    let sibling_2 = new_block(&store, &block_1.header).await;
    blockchain.add_block(sibling_2.clone()).unwrap();
    assert_ne!(block_2.hash(), sibling_2.hash());

    let mut context = default_context_with_storage(store.clone()).await;
    let manager = SubscriptionManager::spawn(store.clone());
    context.ws = Some(WebSocketConfig {
        addr: "127.0.0.1:0".parse().unwrap(),
        subscription_manager: manager.clone(),
    });
    let (heads_tx, mut heads_rx) = tokio::sync::mpsc::channel(SUBSCRIBER_CHANNEL_CAPACITY);
    manager.subscribe(heads_tx).await.unwrap().unwrap();

    // Runs a forkchoice update, then a request round trip to the manager, after which it
    // has handled any head the update sent it. Returns the heads notified, by hash.
    let mut update = async |head: H256, safe: H256, finalized: H256| -> Vec<String> {
        let response =
            ForkChoiceUpdatedV3::call(&fcu_v3_request(head, safe, finalized), context.clone())
                .await
                .expect("FCU V3 call should succeed");
        assert_eq!(response["payloadStatus"]["status"], "VALID", "{response}");
        manager.pending_transaction_subscribers().await.unwrap();
        let mut notified = Vec::new();
        while let Ok(notification) = heads_rx.try_recv() {
            let notification: serde_json::Value = serde_json::from_str(&notification).unwrap();
            notified.push(
                notification["params"]["result"]["hash"]
                    .as_str()
                    .unwrap()
                    .to_string(),
            );
        }
        notified
    };
    let hash = |block: &Block| format!("{:#x}", block.hash());
    let (zero, hash_1) = (H256::zero(), block_1.hash());

    assert_eq!(update(hash_1, zero, zero).await, [hash(&block_1)]);
    assert!(update(hash_1, hash_1, hash_1).await.is_empty());
    assert!(update(hash_1, hash_1, hash_1).await.is_empty());
    assert_eq!(
        update(block_2.hash(), hash_1, hash_1).await,
        [hash(&block_2)]
    );
    assert_eq!(
        update(sibling_2.hash(), hash_1, hash_1).await,
        [hash(&sibling_2)]
    );
    assert!(update(sibling_2.hash(), hash_1, hash_1).await.is_empty());
}

// execution-apis#796: PayloadAttributesV4 carries a required CL-supplied
// targetGasLimit. An absent or null value fails deserialization, so the FCUv4
// request is rejected (see parse_v4); the e2e tests below exercise that path.
#[test]
fn payload_attributes_v4_parses_target_gas_limit_when_present() {
    let json = serde_json::json!({
        "timestamp": "0x65",
        "prevRandao": "0x0000000000000000000000000000000000000000000000000000000000000001",
        "suggestedFeeRecipient": "0x0000000000000000000000000000000000000002",
        "withdrawals": [],
        "parentBeaconBlockRoot": "0x0000000000000000000000000000000000000000000000000000000000000003",
        "slotNumber": "0x10",
        "targetGasLimit": "0x2faf080",
    });
    let attrs: PayloadAttributesV4 = serde_json::from_value(json).unwrap();
    assert_eq!(attrs.target_gas_limit, 50_000_000);
    assert_eq!(attrs.slot_number, 0x10);
}

#[test]
fn payload_attributes_v4_rejects_missing_target_gas_limit() {
    let json = serde_json::json!({
        "timestamp": "0x65",
        "prevRandao": "0x0000000000000000000000000000000000000000000000000000000000000001",
        "suggestedFeeRecipient": "0x0000000000000000000000000000000000000002",
        "withdrawals": [],
        "parentBeaconBlockRoot": "0x0000000000000000000000000000000000000000000000000000000000000003",
        "slotNumber": "0x10",
    });
    assert!(serde_json::from_value::<PayloadAttributesV4>(json).is_err());
}

#[test]
fn payload_attributes_v4_rejects_null_target_gas_limit() {
    let json = serde_json::json!({
        "timestamp": "0x65",
        "prevRandao": "0x0000000000000000000000000000000000000000000000000000000000000001",
        "suggestedFeeRecipient": "0x0000000000000000000000000000000000000002",
        "withdrawals": [],
        "parentBeaconBlockRoot": "0x0000000000000000000000000000000000000000000000000000000000000003",
        "slotNumber": "0x10",
        "targetGasLimit": null,
    });
    assert!(serde_json::from_value::<PayloadAttributesV4>(json).is_err());
}

// Builds an in-memory store from execution-api.json (which includes the
// Amsterdam system contracts such as EIP-7843 slot-number contract) with
// Amsterdam (= upstream "Glamsterdam") activated at t=0 so the V4 validator
// and baseline-finalization paths added by execution-apis#796 are reachable.
async fn amsterdam_test_store() -> Store {
    let file = File::open(workspace_root().join("fixtures/genesis/execution-api.json"))
        .expect("Failed to open genesis file");
    let reader = BufReader::new(file);
    let mut genesis: Genesis =
        serde_json::from_reader(reader).expect("Failed to deserialize genesis file");
    genesis.config.amsterdam_time = Some(0);
    genesis.slot_number = Some(0);
    let mut store = Store::new("amsterdam-store.db", EngineType::InMemory)
        .expect("Failed to build DB for testing");
    store
        .add_initial_state(genesis)
        .await
        .expect("Failed to add genesis state");
    store
}

fn fcu_v4_request(head: H256, timestamp: u64, target_gas_limit: Option<&str>) -> RpcRequest {
    let target_field = match target_gas_limit {
        Some(hex) => format!(",\n                    \"targetGasLimit\": \"{hex}\""),
        None => String::new(),
    };
    let body = format!(
        r#"{{
            "jsonrpc": "2.0",
            "method": "engine_forkchoiceUpdatedV4",
            "params": [
                {{
                    "headBlockHash": "{head:#x}",
                    "safeBlockHash": "{head:#x}",
                    "finalizedBlockHash": "{head:#x}"
                }},
                {{
                    "timestamp": "{timestamp:#x}",
                    "prevRandao": "0x0000000000000000000000000000000000000000000000000000000000000001",
                    "suggestedFeeRecipient": "0x0000000000000000000000000000000000000000",
                    "withdrawals": [],
                    "parentBeaconBlockRoot": "0x0000000000000000000000000000000000000000000000000000000000000002",
                    "slotNumber": "0x1"{target_field}
                }}
            ],
            "id": 1
        }}"#
    );
    serde_json::from_str(&body).expect("valid FCU request")
}

// execution-apis#796: a CL-supplied targetGasLimit on an Amsterdam chain is
// accepted and the client begins a payload build.
#[tokio::test]
async fn fcu_v4_accepts_target_gas_limit_present() {
    let store = amsterdam_test_store().await;
    let genesis = store.get_block_header(0).unwrap().unwrap();
    let request = fcu_v4_request(genesis.hash(), genesis.timestamp + 12, Some("0x2faf080"));

    let context = default_context_with_storage(store).await;
    let response = ForkChoiceUpdatedV4::call(&request, context.clone())
        .await
        .expect("FCU V4 call should succeed");

    assert!(
        !response["payloadId"].is_null(),
        "payloadId must be set when V4 attributes are valid; got {:?}",
        response["payloadId"]
    );
}

// Regression test: representable V4 `u64::MAX` timestamp must not panic during
// slot-deadline derivation and must return a normal JSON-RPC response with a valid payloadId.
#[tokio::test]
async fn fcu_v4_accepts_max_u64_timestamp_without_panicking() {
    let store = amsterdam_test_store().await;
    let genesis = store.get_block_header(0).unwrap().unwrap();
    let request = fcu_v4_request(genesis.hash(), u64::MAX, Some("0x2faf080"));

    let context = default_context_with_storage(store).await;
    let response = ForkChoiceUpdatedV4::call(&request, context.clone())
        .await
        .expect("FCU V4 with u64::MAX timestamp must return a normal JSON-RPC response");

    assert_eq!(response["payloadStatus"]["status"], "VALID");
    assert!(
        !response["payloadId"].is_null(),
        "payloadId must be set for valid u64::MAX V4 attributes; got {:?}",
        response["payloadId"]
    );
}

// Regression test: when baseline payload registration fails (e.g. Amsterdam system
// contract missing from genesis state so `build_empty_payload_cancellable` fails),
// FCU must return an RPC error instead of emitting an unusable `payloadId` that
// would fail `getPayload` with `-38001`.
#[tokio::test]
async fn fcu_v4_returns_rpc_error_when_baseline_build_fails() {
    // `l1.json` lacks the EIP-7843 Amsterdam slot-number system contract, so enabling
    // Amsterdam at t=0 deterministically causes empty baseline finalization to fail.
    let file = File::open(workspace_root().join("fixtures/genesis/l1.json"))
        .expect("Failed to open genesis file");
    let reader = BufReader::new(file);
    let mut genesis: Genesis =
        serde_json::from_reader(reader).expect("Failed to deserialize genesis file");
    genesis.config.amsterdam_time = Some(0);
    let mut store =
        Store::new("broken-amsterdam-store.db", EngineType::InMemory).expect("create store");
    store
        .add_initial_state(genesis)
        .await
        .expect("add genesis state");
    let genesis_header = store.get_block_header(0).unwrap().unwrap();

    let request = fcu_v4_request(
        genesis_header.hash(),
        genesis_header.timestamp + 12,
        Some("0x2faf080"),
    );
    let context = default_context_with_storage(store).await;
    let err = ForkChoiceUpdatedV4::call(&request, context.clone())
        .await
        .expect_err("FCU V4 must return an RPC error instead of an unusable payloadId");
    assert!(
        matches!(err, RpcErr::Internal(_) | RpcErr::Vm(_)),
        "expected internal/VM error, got {err:?}"
    );
}

// Regression test: releasing `fcu_lock` before awaiting baseline finalization ensures
// a concurrent or queued attribute-free FCU answers `VALID` promptly instead of timing
// out behind earlier baseline builds with `SYNCING`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn queued_attribute_free_fcu_returns_valid_promptly_alongside_attributed_fcu() {
    let store = amsterdam_test_store().await;
    let genesis = store.get_block_header(0).unwrap().unwrap();
    let context = default_context_with_storage(store).await;

    let with_attrs = fcu_v4_request(genesis.hash(), genesis.timestamp + 12, Some("0x2faf080"));
    let without_attrs: RpcRequest = serde_json::from_str(&format!(
        r#"{{
            "jsonrpc": "2.0",
            "method": "engine_forkchoiceUpdatedV4",
            "params": [
                {{
                    "headBlockHash": "{:#x}",
                    "safeBlockHash": "{:#x}",
                    "finalizedBlockHash": "{:#x}"
                }},
                null
            ],
            "id": 2
        }}"#,
        genesis.hash(),
        genesis.hash(),
        genesis.hash()
    ))
    .expect("valid attribute-free FCU");

    let (res_attrs, res_no_attrs) =
        tokio::time::timeout(std::time::Duration::from_secs(3), async {
            tokio::join!(
                ForkChoiceUpdatedV4::call(&with_attrs, context.clone()),
                ForkChoiceUpdatedV4::call(&without_attrs, context.clone()),
            )
        })
        .await
        .expect("both FCUs must finish well under the 7s wait timeout");

    let res_attrs = res_attrs.expect("attributed FCU succeeds");
    let res_no_attrs = res_no_attrs.expect("attribute-free FCU succeeds");
    assert_eq!(res_attrs["payloadStatus"]["status"], "VALID");
    assert!(!res_attrs["payloadId"].is_null());
    assert_eq!(res_no_attrs["payloadStatus"]["status"], "VALID");
    assert!(res_no_attrs["payloadId"].is_null());
}

// execution-apis#796: targetGasLimit is required on V4; an absent field is
// rejected at deserialization, so the FCUv4 request fails to parse.
#[tokio::test]
async fn fcu_v4_rejects_target_gas_limit_absent() {
    let store = amsterdam_test_store().await;
    let genesis = store.get_block_header(0).unwrap().unwrap();
    let request = fcu_v4_request(genesis.hash(), genesis.timestamp + 12, None);

    let context = default_context_with_storage(store).await;
    let err = ForkChoiceUpdatedV4::call(&request, context.clone())
        .await
        .expect_err("FCU V4 must reject attributes without targetGasLimit");

    assert!(
        matches!(err, RpcErr::InvalidPayloadAttributes(_)),
        "got: {err:?}"
    );
}

// V4 attributes for a pre-Amsterdam timestamp are answered with `-38005: Unsupported
// fork` (execution-apis amsterdam.md, engine_forkchoiceUpdatedV4, check 1.2).
#[tokio::test]
async fn fcu_v4_rejects_pre_amsterdam_timestamp() {
    // execution-api.json has no amsterdamTime, so the chain is pre-Amsterdam.
    let store = test_store().await;
    let genesis = store.get_block_header(0).unwrap().unwrap();
    let request = fcu_v4_request(genesis.hash(), genesis.timestamp + 12, Some("0x2faf080"));

    let context = default_context_with_storage(store).await;
    let err = ForkChoiceUpdatedV4::call(&request, context.clone())
        .await
        .expect_err("FCU V4 must reject pre-Amsterdam attributes");

    assert!(matches!(err, RpcErr::UnsupportedFork(_)), "got: {err:?}");
    assert_eq!(RpcErrorMetadata::from(err).code, -38005);
}

// At the Amsterdam activation timestamp, engine_forkchoiceUpdatedV3 must reject
// otherwise-valid V3 payload attributes with UnsupportedFork; payload building
// from that timestamp onward requires engine_forkchoiceUpdatedV4.
#[tokio::test]
async fn forkchoice_updated_v3_rejects_amsterdam_payload_attributes() {
    let mut store = test_store().await;
    let mut chain_config = store.get_chain_config();
    let amsterdam_time = 24;
    chain_config.amsterdam_time = Some(amsterdam_time);
    store.set_chain_config(&chain_config).await.unwrap();

    let genesis_header = store.get_block_header(0).unwrap().unwrap();
    let genesis_hash = genesis_header.hash();
    let block = new_block(&store, &genesis_header).await;
    let block_hash = block.hash();
    Blockchain::default_with_store(store.clone())
        .add_block(block)
        .unwrap();

    let body = format!(
        r#"{{
            "jsonrpc": "2.0",
            "method": "engine_forkchoiceUpdatedV3",
            "params": [
                {{
                    "headBlockHash": "{block_hash:#x}",
                    "safeBlockHash": "{genesis_hash:#x}",
                    "finalizedBlockHash": "{genesis_hash:#x}"
                }},
                {{
                    "timestamp": "{amsterdam_time:#x}",
                    "prevRandao": "0x0000000000000000000000000000000000000000000000000000000000000001",
                    "suggestedFeeRecipient": "0x0000000000000000000000000000000000000000",
                    "withdrawals": [],
                    "parentBeaconBlockRoot": "0x0000000000000000000000000000000000000000000000000000000000000002"
                }}
            ],
            "id": 1
        }}"#
    );
    let request: RpcRequest = serde_json::from_str(&body).expect("valid FCU request");
    let context = default_context_with_storage(store).await;

    let err = ForkChoiceUpdatedV3::call(&request, context.clone())
        .await
        .unwrap_err();

    assert!(matches!(err, ethrex_rpc::utils::RpcErr::UnsupportedFork(_)));
}

/// `method` with `forkchoiceState` = (`head`, zero safe, zero finalized) and
/// `payload_attributes` as the second parameter, verbatim.
fn fcu_request_with_attributes(
    method: &str,
    head: H256,
    payload_attributes: serde_json::Value,
) -> RpcRequest {
    serde_json::from_value(serde_json::json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": method,
        "params": [
            {
                "headBlockHash": format!("{head:#x}"),
                "safeBlockHash": format!("{:#x}", H256::zero()),
                "finalizedBlockHash": format!("{:#x}", H256::zero()),
            },
            payload_attributes,
        ],
    }))
    .expect("valid FCU request")
}

/// A store holding the genesis block and a block 1 built on it that is not canonical yet.
async fn store_with_unapplied_block_1() -> (Store, Block) {
    let store = test_store().await;
    let genesis_header = store.get_block_header(0).unwrap().unwrap();
    let block_1 = new_block(&store, &genesis_header).await;
    Blockchain::default_with_store(store.clone())
        .add_block(block_1.clone())
        .unwrap();
    (store, block_1)
}

// An unknown finalized block cannot belong to the chain of a VALID head, whether or not
// the safe block hash is zero: `-38002: Invalid forkchoice state` (execution-apis
// paris.md, engine_forkchoiceUpdatedV1, point 5).
#[tokio::test]
async fn fcu_with_unknown_finalized_block_and_zero_safe_block_is_invalid_forkchoice_state() {
    let (store, block_1) = store_with_unapplied_block_1().await;
    let context = default_context_with_storage(store.clone()).await;

    let err = ForkChoiceUpdatedV3::call(
        &fcu_v3_request(block_1.hash(), H256::zero(), H256::random()),
        context.clone(),
    )
    .await
    .expect_err("an unknown finalized block must be rejected");

    assert!(
        matches!(err, RpcErr::InvalidForkChoiceState(_)),
        "got: {err:?}"
    );
    assert_eq!(RpcErrorMetadata::from(err).code, -38002);
    assert_eq!(
        store.get_latest_block_number().unwrap(),
        0,
        "an invalid forkchoice state must not be applied"
    );
}

// Payload attributes are processed only after the forkchoice state is applied, and a
// failure there does not roll it back (execution-apis paris.md,
// engine_forkchoiceUpdatedV1, point 8). Attributes that do not match the structure
// are answered with `-38003: Invalid payload attributes` (cancun.md,
// engine_forkchoiceUpdatedV3, check 2.1), not ignored.
#[tokio::test]
async fn fcu_v3_with_malformed_payload_attributes_applies_the_head_then_answers_invalid_payload_attributes()
 {
    let (store, block_1) = store_with_unapplied_block_1().await;
    let context = default_context_with_storage(store.clone()).await;
    let request = fcu_request_with_attributes(
        "engine_forkchoiceUpdatedV3",
        block_1.hash(),
        serde_json::json!({ "timestamp": "not a quantity" }),
    );

    let err = ForkChoiceUpdatedV3::call(&request, context.clone())
        .await
        .expect_err("malformed payload attributes must be rejected");

    assert!(
        matches!(err, RpcErr::InvalidPayloadAttributes(_)),
        "got: {err:?}"
    );
    assert_eq!(RpcErrorMetadata::from(err).code, -38003);
    assert_eq!(
        store.get_latest_block_header().hash(),
        block_1.hash(),
        "the forkchoice state must be applied before the attributes are checked"
    );
}

// Attributes are not checked at all unless the head is VALID: an unknown head answers
// SYNCING whatever the attributes hold (execution-apis paris.md,
// engine_forkchoiceUpdatedV1, point 8).
#[tokio::test]
async fn fcu_v4_with_malformed_payload_attributes_on_an_unknown_head_answers_syncing() {
    let store = amsterdam_test_store().await;
    let context = default_context_with_storage(store).await;
    let request = fcu_request_with_attributes(
        "engine_forkchoiceUpdatedV4",
        H256::random(),
        serde_json::json!({ "timestamp": "not a quantity" }),
    );

    let response = ForkChoiceUpdatedV4::call(&request, context.clone())
        .await
        .expect("an unknown head answers SYNCING");

    assert_eq!(response["payloadStatus"]["status"], "SYNCING", "{response}");
    assert!(response["payloadId"].is_null(), "{response}");
}

// `parentBeaconBlockRoot` does not belong to the attributes `engine_forkchoiceUpdatedV2`
// takes, so it is answered with `-38003: Invalid payload attributes` (execution-apis
// shanghai.md, engine_forkchoiceUpdatedV2), after the forkchoice state is applied
// (paris.md, engine_forkchoiceUpdatedV1, point 8).
#[tokio::test]
async fn fcu_v2_with_parent_beacon_block_root_applies_the_head_then_answers_invalid_payload_attributes()
 {
    let (store, block_1) = store_with_unapplied_block_1().await;
    let context = default_context_with_storage(store.clone()).await;
    let request = fcu_request_with_attributes(
        "engine_forkchoiceUpdatedV2",
        block_1.hash(),
        serde_json::json!({
            "timestamp": format!("{:#x}", block_1.header.timestamp + 12),
            "prevRandao": format!("{:#x}", H256::zero()),
            "suggestedFeeRecipient": format!("{:#x}", H160::zero()),
            "withdrawals": [],
            "parentBeaconBlockRoot": format!("{:#x}", H256::zero()),
        }),
    );

    let err = ForkChoiceUpdatedV2::call(&request, context.clone())
        .await
        .expect_err("a parent beacon block root must be rejected");

    assert!(
        matches!(err, RpcErr::InvalidPayloadAttributes(_)),
        "got: {err:?}"
    );
    assert_eq!(RpcErrorMetadata::from(err).code, -38003);
    assert_eq!(
        store.get_latest_block_header().hash(),
        block_1.hash(),
        "the forkchoice state must be applied before the attributes are checked"
    );
}

/// `payloadAttributes` values of a JSON type other than the object or null the parameter
/// takes (execution-apis openrpc schema, `engine_forkchoiceUpdatedV1` to `V4`).
fn payload_attributes_of_a_wrong_type() -> [serde_json::Value; 4] {
    [
        serde_json::json!(42),
        serde_json::json!("foo"),
        serde_json::json!(true),
        serde_json::json!([]),
    ]
}

/// Calls `engine_forkchoiceUpdatedV{version}` with `request`.
async fn call_forkchoice_updated(
    version: u8,
    request: &RpcRequest,
    context: RpcApiContext,
) -> Result<serde_json::Value, RpcErr> {
    match version {
        1 => ForkChoiceUpdatedV1::call(request, context).await,
        2 => ForkChoiceUpdatedV2::call(request, context).await,
        3 => ForkChoiceUpdatedV3::call(request, context).await,
        _ => ForkChoiceUpdatedV4::call(request, context).await,
    }
}

// A `payloadAttributes` parameter that is neither an object nor null does not match the
// parameter's type, so the request is `-32602: Invalid params` before the forkchoice state
// is applied (execution-apis common.md, errors).
#[tokio::test]
async fn fcu_v3_with_payload_attributes_of_a_wrong_type_is_invalid_params_and_does_not_apply_the_head()
 {
    let (store, block_1) = store_with_unapplied_block_1().await;
    let context = default_context_with_storage(store.clone()).await;
    // Serde reads a struct from a JSON array by position, so this array decodes as valid
    // attributes when the parameter's type is not checked first.
    let positional_attributes = serde_json::json!([
        format!("{:#x}", block_1.header.timestamp + 12),
        format!("{:#x}", H256::zero()),
        format!("{:#x}", H160::zero()),
        [],
        format!("{:#x}", H256::zero()),
    ]);
    assert!(
        serde_json::from_value::<PayloadAttributesV3>(positional_attributes.clone()).is_ok(),
        "the array must be shaped as the attributes"
    );

    for attributes in payload_attributes_of_a_wrong_type()
        .into_iter()
        .chain([positional_attributes])
    {
        let request = fcu_request_with_attributes(
            "engine_forkchoiceUpdatedV3",
            block_1.hash(),
            attributes.clone(),
        );

        let err = ForkChoiceUpdatedV3::call(&request, context.clone())
            .await
            .expect_err("payload attributes of a wrong type must be rejected");

        assert!(matches!(err, RpcErr::BadParams(_)), "{attributes}: {err:?}");
        assert_eq!(RpcErrorMetadata::from(err).code, -32602, "{attributes}");
        assert_eq!(
            store.get_latest_block_number().unwrap(),
            0,
            "{attributes}: the forkchoice state must not be applied"
        );
    }
}

// The parameter's type is checked when the request is parsed, by every version, so an
// unknown head does not turn the request into SYNCING.
#[tokio::test]
async fn fcu_with_payload_attributes_of_a_wrong_type_on_an_unknown_head_is_invalid_params() {
    let context = default_context_with_storage(amsterdam_test_store().await).await;

    for version in 1..=4 {
        for attributes in payload_attributes_of_a_wrong_type() {
            let request = fcu_request_with_attributes(
                &format!("engine_forkchoiceUpdatedV{version}"),
                H256::random(),
                attributes.clone(),
            );

            let err = call_forkchoice_updated(version, &request, context.clone())
                .await
                .expect_err("payload attributes of a wrong type must be rejected");

            assert!(
                matches!(err, RpcErr::BadParams(_)),
                "V{version} {attributes}: {err:?}"
            );
            assert_eq!(
                RpcErrorMetadata::from(err).code,
                -32602,
                "V{version} {attributes}"
            );
        }
    }
}

/// `payloadAttributes` objects nested past the depth `serde_json` reads into a `Value`, none
/// of which decodes as the attributes of any version: one nested in a field the attributes
/// have, and one in a field they do not have, which is skipped and leaves the required ones
/// missing.
fn deeply_nested_payload_attributes() -> [String; 2] {
    const DEPTH: usize = 200;
    let objects = format!("{}{{}}{}", r#"{"nested":"#.repeat(DEPTH), "}".repeat(DEPTH));
    let arrays = format!("{}{}", "[".repeat(DEPTH), "]".repeat(DEPTH));
    let attributes = [format!(r#"{{"withdrawals":{arrays}}}"#), objects];
    for attributes in &attributes {
        let error = serde_json::from_str::<serde_json::Value>(attributes)
            .expect_err("the object must be nested past the limit of a `Value`");
        assert!(
            error.to_string().contains("recursion limit exceeded"),
            "{error}"
        );
        assert!(serde_json::from_str::<PayloadAttributesV3>(attributes).is_err());
        assert!(serde_json::from_str::<PayloadAttributesV4>(attributes).is_err());
    }
    attributes
}

/// [`fcu_request_with_attributes`] with the attributes as JSON text, for the ones a `Value`
/// cannot hold.
fn fcu_request_with_raw_attributes(
    method: &str,
    head: H256,
    payload_attributes: &str,
) -> RpcRequest {
    let zero = H256::zero();
    let body = format!(
        r#"{{
            "jsonrpc": "2.0",
            "id": 1,
            "method": "{method}",
            "params": [
                {{
                    "headBlockHash": "{head:#x}",
                    "safeBlockHash": "{zero:#x}",
                    "finalizedBlockHash": "{zero:#x}"
                }},
                {payload_attributes}
            ]
        }}"#
    );
    serde_json::from_str(&body).expect("valid FCU request")
}

// An object is the parameter's type however deep it is nested, so one that does not decode
// is `-38003: Invalid payload attributes` once the forkchoice state is applied, not
// `-32602: Invalid params` before it (execution-apis paris.md, engine_forkchoiceUpdatedV1,
// point 8).
#[tokio::test]
async fn fcu_with_deeply_nested_payload_attributes_applies_the_head_then_answers_invalid_payload_attributes()
 {
    for version in 1..=4 {
        for attributes in deeply_nested_payload_attributes() {
            let (store, block_1) = store_with_unapplied_block_1().await;
            let context = default_context_with_storage(store.clone()).await;
            let request = fcu_request_with_raw_attributes(
                &format!("engine_forkchoiceUpdatedV{version}"),
                block_1.hash(),
                &attributes,
            );

            let err = call_forkchoice_updated(version, &request, context.clone())
                .await
                .expect_err("payload attributes that do not decode must be rejected");

            assert!(
                matches!(err, RpcErr::InvalidPayloadAttributes(_)),
                "V{version}: {err:?}"
            );
            assert_eq!(RpcErrorMetadata::from(err).code, -38003, "V{version}");
            assert_eq!(
                store.get_latest_block_header().hash(),
                block_1.hash(),
                "V{version}: the forkchoice state must be applied before the attributes are checked"
            );
        }
    }
}

// Nor does the depth of the attributes turn the answer for an unknown head from SYNCING into
// an error, since they are not checked at all unless the head is VALID.
#[tokio::test]
async fn fcu_with_deeply_nested_payload_attributes_on_an_unknown_head_answers_syncing() {
    let context = default_context_with_storage(amsterdam_test_store().await).await;

    for version in 1..=4 {
        for attributes in deeply_nested_payload_attributes() {
            let request = fcu_request_with_raw_attributes(
                &format!("engine_forkchoiceUpdatedV{version}"),
                H256::random(),
                &attributes,
            );

            let response = call_forkchoice_updated(version, &request, context.clone())
                .await
                .expect("an unknown head answers SYNCING");

            assert_eq!(
                response["payloadStatus"]["status"], "SYNCING",
                "V{version}: {response}"
            );
            assert!(response["payloadId"].is_null(), "V{version}: {response}");
        }
    }
}

// `forkchoiceState` is an object (execution-apis openrpc schema), so any other JSON type is
// `-32602: Invalid params` for every version, and nothing the request carries is applied.
#[tokio::test]
async fn fcu_with_a_forkchoice_state_that_is_not_an_object_is_invalid_params() {
    let (store, block_1) = store_with_unapplied_block_1().await;
    let context = default_context_with_storage(store.clone()).await;
    context
        .blockchain
        .mempool
        .set_custody_columns(0b1010)
        .unwrap();
    // Serde reads a struct from a JSON array by position, so this array decodes as a valid
    // state when the parameter's type is not checked first.
    let positional_state = serde_json::json!([block_1.hash(), H256::zero(), H256::zero()]);
    assert!(
        serde_json::from_value::<ForkChoiceState>(positional_state.clone()).is_ok(),
        "the array must be shaped as the state"
    );

    for version in 1..=4 {
        for state in [
            positional_state.clone(),
            serde_json::json!([]),
            serde_json::json!(null),
            serde_json::json!("foo"),
            serde_json::json!(42),
        ] {
            let mut params = vec![state.clone(), serde_json::json!(null)];
            if version == 4 {
                params.push(serde_json::json!("0xff000000000000000000000000000000"));
            }
            let request = serde_json::from_value(serde_json::json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": format!("engine_forkchoiceUpdatedV{version}"),
                "params": params,
            }))
            .expect("valid request");

            let err = call_forkchoice_updated(version, &request, context.clone())
                .await
                .expect_err("a forkchoice state that is not an object must be rejected");

            assert!(
                matches!(err, RpcErr::BadParams(_)),
                "V{version} {state}: {err:?}"
            );
            assert_eq!(
                RpcErrorMetadata::from(err).code,
                -32602,
                "V{version} {state}"
            );
            assert_eq!(
                store.get_latest_block_number().unwrap(),
                0,
                "V{version} {state}: the head must not be applied"
            );
            assert_eq!(
                context.blockchain.mempool.get_custody_columns().unwrap(),
                0b1010,
                "V{version} {state}: the custody columns must not be applied"
            );
        }
    }
}

/// Values that are not a `QUANTITY` (execution-apis common.md, encoding) but that a lenient
/// reader takes for one, or for a number.
fn not_quantities() -> [serde_json::Value; 10] {
    [
        serde_json::json!("65"),
        serde_json::json!("0X65"),
        serde_json::json!("0x"),
        serde_json::json!(""),
        serde_json::json!("0x00"),
        serde_json::json!("0x065"),
        serde_json::json!("0x0x65"),
        serde_json::json!("0x+65"),
        serde_json::json!("0x10000000000000000"),
        serde_json::json!(101),
    ]
}

/// Attributes that `engine_forkchoiceUpdatedV{version}` takes, for a payload on `parent`.
fn payload_attributes(version: u8, parent: &BlockHeader) -> serde_json::Value {
    let mut attributes = serde_json::json!({
        "timestamp": format!("{:#x}", parent.timestamp + 12),
        "prevRandao": H256::zero(),
        "suggestedFeeRecipient": H160::zero(),
        "withdrawals": [],
    });
    if version >= 3 {
        attributes["parentBeaconBlockRoot"] = serde_json::json!(H256::zero());
    }
    if version >= 4 {
        attributes["slotNumber"] = serde_json::json!("0x1");
        attributes["targetGasLimit"] = serde_json::json!("0x2faf080");
    }
    attributes
}

// The numbers of the payload attributes are quantities. One that is not makes the
// attributes invalid, which is `-38003: Invalid payload attributes` once the forkchoice
// state is applied (execution-apis paris.md, engine_forkchoiceUpdatedV1, point 8), like any
// other field that does not decode.
#[tokio::test]
async fn fcu_with_an_attribute_that_is_not_a_quantity_applies_the_head_then_answers_invalid_payload_attributes()
 {
    for version in 1..=4 {
        let fields: &[&str] = if version == 4 {
            &["timestamp", "slotNumber", "targetGasLimit"]
        } else {
            &["timestamp"]
        };
        for field in fields {
            for value in not_quantities() {
                let (store, block_1) = store_with_unapplied_block_1().await;
                let context = default_context_with_storage(store.clone()).await;
                let mut attributes = payload_attributes(version, &block_1.header);
                attributes[*field] = value.clone();
                let request = fcu_request_with_attributes(
                    &format!("engine_forkchoiceUpdatedV{version}"),
                    block_1.hash(),
                    attributes,
                );

                let err = call_forkchoice_updated(version, &request, context.clone())
                    .await
                    .expect_err("an attribute that is not a quantity must be rejected");

                // The reason names the decoding: the attributes are not refused for what
                // they ask for (their fork or their timestamp).
                assert!(
                    matches!(&err, RpcErr::InvalidPayloadAttributes(reason)
                        if reason.starts_with("invalid payload attributes: ")),
                    "V{version} {field} {value}: {err:?}"
                );
                assert_eq!(
                    RpcErrorMetadata::from(err).code,
                    -38003,
                    "V{version} {field} {value}"
                );
                assert_eq!(
                    store.get_latest_block_header().hash(),
                    block_1.hash(),
                    "V{version} {field} {value}: the forkchoice state must be applied first"
                );
            }
        }
    }
}

#[test]
fn payload_attributes_take_every_quantity() {
    let parent = BlockHeader::default();
    for (text, value) in [
        ("0x0", 0),
        ("0x1", 1),
        ("0x65", 0x65),
        ("0x100", 0x100),
        ("0xffffffffffffffff", u64::MAX),
    ] {
        let mut attributes = payload_attributes(4, &parent);
        for field in ["timestamp", "slotNumber", "targetGasLimit"] {
            attributes[field] = serde_json::json!(text);
        }
        let v3: PayloadAttributesV3 = serde_json::from_value(attributes.clone()).unwrap();
        let v4: PayloadAttributesV4 = serde_json::from_value(attributes).unwrap();
        assert_eq!(
            [
                v3.timestamp,
                v4.timestamp,
                v4.slot_number,
                v4.target_gas_limit
            ],
            [value; 4],
            "{text}"
        );
        // What is written is read back.
        let written = serde_json::to_value(&v4).unwrap();
        assert_eq!(written["timestamp"], text);
    }
}

// ── eth/72 (EIP-8070) custodyColumns: parse_v4 / parse_custody_columns /
// apply_custody_update ───────────────────────────────────────────────────────
//
// Moved from crates/networking/rpc/engine/fork_choice.rs. These exercise the
// crate-private parse/apply internals through `test_utils` feature-gated shims.
use ethrex_rpc::test_utils::{apply_custody_update, parse_custody_columns, parse_v4};
use serde_json::json;

fn minimal_fcs_json() -> serde_json::Value {
    json!({
        "headBlockHash": H256::zero(),
        "safeBlockHash": H256::zero(),
        "finalizedBlockHash": H256::zero(),
    })
}

#[test]
fn parse_v4_custody_absent() {
    // 1 param — no custodyColumns
    let params = Some(vec![minimal_fcs_json()]);
    let (_, _, cc) = parse_v4(&params).unwrap();
    assert_eq!(cc, None);
}

#[test]
fn parse_v4_custody_null() {
    // 3 params, third is JSON null
    let params = Some(vec![minimal_fcs_json(), json!(null), json!(null)]);
    let (_, _, cc) = parse_v4(&params).unwrap();
    assert_eq!(cc, None);
}

#[test]
fn parse_v4_custody_valid_16_bytes() {
    // Little-endian: column 0 (bit 0) => byte[0] = 0x01 => u128 = 1.
    let params = Some(vec![
        minimal_fcs_json(),
        json!(null),
        json!("0x01000000000000000000000000000000"),
    ]);
    let (_, _, cc) = parse_v4(&params).unwrap();
    assert_eq!(cc, Some(1u128));
}

#[test]
fn parse_v4_custody_wrong_length_rejected() {
    // Only 8 bytes — must reject
    let params = Some(vec![
        minimal_fcs_json(),
        json!(null),
        json!("0x0000000000000001"),
    ]);
    let err = parse_v4(&params).unwrap_err();
    assert_eq!(RpcErrorMetadata::from(err).code, -32602);
}

#[test]
fn parse_custody_columns_null_returns_none() {
    assert_eq!(parse_custody_columns(&json!(null)).unwrap(), None);
}

#[test]
fn parse_custody_columns_16_byte_roundtrip() {
    let mask: u128 = 0xDEAD_BEEF_1234_5678_9ABC_DEF0_1234_5678;
    let hex = format!("0x{}", hex::encode(mask.to_le_bytes()));
    let result = parse_custody_columns(&json!(hex)).unwrap();
    assert_eq!(result, Some(mask));
}

#[test]
fn parse_custody_columns_wrong_length() {
    let err = parse_custody_columns(&json!("0xdeadbeef")).unwrap_err();
    assert_eq!(RpcErrorMetadata::from(err).code, -32602);
}

// `custodyColumns` is `DATA` of 16 bytes: a `0x` prefix, then exactly 32 hex digits.
#[test]
fn parse_custody_columns_takes_only_16_bytes_of_prefixed_data() {
    let digits = "0f".repeat(16);
    assert_eq!(
        parse_custody_columns(&json!(format!("0x{digits}"))).unwrap(),
        Some(u128::from_le_bytes([0x0f; 16]))
    );
    for value in [
        json!(digits),
        json!(format!("0X{digits}")),
        json!(format!("0x0x{digits}")),
        json!(format!("0x{}", &digits[1..])),
        json!(format!("0x{}", &digits[2..])),
        json!(format!("0x{digits}0f")),
        json!(format!("0x{}zz", &digits[2..])),
        json!("0x"),
        json!(""),
        json!(1),
        json!([digits]),
    ] {
        let err = parse_custody_columns(&value).unwrap_err();
        assert_eq!(RpcErrorMetadata::from(err).code, -32602, "{value}");
    }
}

async fn fresh_context() -> TestContext {
    let storage = Store::new("test", EngineType::InMemory).expect("store");
    default_context_with_storage(storage).await
}

#[tokio::test]
async fn apply_custody_update_null_is_noop() {
    let ctx = fresh_context().await;
    ctx.blockchain.mempool.set_custody_columns(0xFF).unwrap();
    apply_custody_update(&ctx, None);
    assert_eq!(ctx.blockchain.mempool.get_custody_columns().unwrap(), 0xFF);
}

#[tokio::test]
async fn apply_custody_update_identical_is_noop() {
    let ctx = fresh_context().await;
    ctx.blockchain.mempool.set_custody_columns(0b1010).unwrap();
    apply_custody_update(&ctx, Some(0b1010));
    assert_eq!(
        ctx.blockchain.mempool.get_custody_columns().unwrap(),
        0b1010
    );
}

#[tokio::test]
async fn apply_custody_update_expansion_sets_columns() {
    let ctx = fresh_context().await;
    ctx.blockchain.mempool.set_custody_columns(0b0001).unwrap();
    apply_custody_update(&ctx, Some(0b0011)); // add column 1
    assert_eq!(
        ctx.blockchain.mempool.get_custody_columns().unwrap(),
        0b0011
    );
}

#[tokio::test]
async fn apply_custody_update_contraction_sets_and_retains_cells() {
    let ctx = fresh_context().await;
    ctx.blockchain.mempool.set_custody_columns(0b1111).unwrap();
    let tx_hash = H256::from_low_u64_be(42);
    ctx.blockchain
        .mempool
        .store_cells(tx_hash, 1, vec![])
        .unwrap();
    let before = ctx.blockchain.mempool.get_cells_mask(tx_hash).unwrap();

    apply_custody_update(&ctx, Some(0b0011)); // remove columns 2,3

    assert_eq!(
        ctx.blockchain.mempool.get_custody_columns().unwrap(),
        0b0011
    );
    // Pruning dropped columns is optional (execution-apis amsterdam.md,
    // engine_forkchoiceUpdatedV4 §3.3.2); cells are retained so peers that
    // already sampled us can still be served.
    assert_eq!(
        ctx.blockchain.mempool.get_cells_mask(tx_hash).unwrap(),
        before
    );
}

/// An unknown finalized hash against a known head is an invalid forkchoice state
/// (`-38002`, paris.md engine_forkchoiceUpdatedV1) also when the safe hash is zero: it is
/// checked against the head instead of being dropped, and the head is not published.
#[tokio::test]
async fn an_unknown_finalized_hash_with_no_safe_block_is_an_invalid_forkchoice_state() {
    let store = test_store().await;
    let genesis_header = store.get_block_header(0).unwrap().unwrap();
    let block_1 = new_block(&store, &genesis_header).await;
    Blockchain::default_with_store(store.clone())
        .add_block(block_1.clone())
        .unwrap();
    let context = default_context_with_storage(store.clone()).await;

    let err = ForkChoiceUpdatedV3::call(
        &fcu_v3_request(block_1.hash(), H256::zero(), H256::repeat_byte(0x5a)),
        context.clone(),
    )
    .await
    .unwrap_err();
    assert!(
        matches!(err, RpcErr::InvalidForkChoiceState(_)),
        "unexpected error: {err:?}"
    );
    assert_ne!(
        store.get_canonical_block_hash_sync(1).unwrap(),
        Some(block_1.hash()),
        "the head must not be published"
    );

    // A known finalized block above the head is off the head's chain: still `-38002`.
    let block_2 = new_block(&store, &block_1.header).await;
    Blockchain::default_with_store(store.clone())
        .add_block(block_2.clone())
        .unwrap();
    let err = ForkChoiceUpdatedV3::call(
        &fcu_v3_request(block_1.hash(), H256::zero(), block_2.hash()),
        context.clone(),
    )
    .await
    .unwrap_err();
    assert!(
        matches!(err, RpcErr::InvalidForkChoiceState(_)),
        "unexpected error: {err:?}"
    );
}
