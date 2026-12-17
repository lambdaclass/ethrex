//! `engine_forkchoiceUpdated` sent while the `engine_newPayload` of its head block is still
//! executing.
//!
//! A consensus client may send the forkchoice update for a block right after the block's
//! `newPayload`, over another connection. The update must wait for that execution and
//! answer from its result, instead of answering `SYNCING` and starting a sync, and updates
//! must still be applied, and register the payload builds they start, in the order they
//! arrive. Waiting is bounded, and an update that arrives during a deep reorg answers
//! without queueing.
//!
//! The update also waits when it arrives before the block starts executing, while its
//! `newPayload` is still decoding and checking the payload. Those tests stand in for that
//! request with a registration they hold and then hand to an execution, since a real
//! request passes through that stage without yielding.
//!
//! The tests run on a single-threaded runtime and poll the requests by hand. The task that
//! publishes a block's outcome runs on that runtime, so it cannot run until the test
//! yields: an update polled right after its head's `newPayload` registered the block finds
//! the block still executing, every time.

use std::{
    fs::File, future::Future, io::BufReader, path::PathBuf, pin::Pin, pin::pin, time::Duration,
};

use bytes::Bytes;
use ethrex_blockchain::{
    Blockchain, BlockchainOptions,
    payload::{BuildPayloadArgs, PayloadBuildResult, create_payload},
};
use ethrex_common::{
    H160, H256,
    types::{Block, BlockHeader, DEFAULT_BUILDER_GAS_CEIL, ELASTICITY_MULTIPLIER, Genesis},
};
use ethrex_rpc::{
    engine::{
        fork_choice::ForkChoiceUpdatedV4,
        payload::{NewPayloadV4Request, NewPayloadV5Request},
    },
    rpc::{RpcApiContext, RpcHandler},
    test_utils::{
        call_authrpc, default_context_with_storage, forkchoice_updated_with_wait_timeout,
        hold_payload_in_flight, hold_payload_receiving, is_payload_in_flight, is_payload_receiving,
        jwt_auth_header_for, raw_params,
    },
    types::{fork_choice::ForkChoiceState, payload::ExecutionPayload},
    utils::{RpcErr, RpcRequest},
};
use ethrex_storage::{EngineType, Store};
use serde_json::{Value, json};
use tokio::{
    task::unconstrained,
    time::{Instant, advance, timeout},
};

/// Well below the 7 s an update may wait before it applies, so an update that answers
/// within it did not wait that timeout out.
const PROMPTLY: Duration = Duration::from_secs(3);

fn workspace_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("..")
}

async fn setup_store() -> Store {
    let file = File::open(workspace_root().join("fixtures/genesis/l1-bal.json"))
        .expect("open l1-bal genesis");
    let genesis: Genesis =
        serde_json::from_reader(BufReader::new(file)).expect("parse l1-bal genesis");
    let mut store = Store::new("store.db", EngineType::InMemory).expect("build in-memory store");
    store
        .add_initial_state(genesis)
        .await
        .expect("add genesis state");
    store
}

/// Builds a child of `parent`. Children built with different fee recipients are siblings
/// with different hashes.
fn build_on(store: &Store, parent: &BlockHeader, fee_recipient: H160) -> PayloadBuildResult {
    let blockchain = Blockchain::new(store.clone(), BlockchainOptions::default());
    let args = BuildPayloadArgs {
        parent: parent.hash(),
        timestamp: parent.timestamp + 12,
        fee_recipient,
        random: H256::zero(),
        withdrawals: Some(Vec::new()),
        beacon_root: Some(H256::zero()),
        slot_number: Some(1),
        version: 1,
        elasticity_multiplier: ELASTICITY_MULTIPLIER,
        gas_ceil: DEFAULT_BUILDER_GAS_CEIL,
    };
    let payload = create_payload(&args, store, Bytes::new()).unwrap();
    blockchain.build_payload(payload).unwrap()
}

/// The `engine_newPayloadV5` params for `block`.
fn new_payload_v5_params(block: Block, built: &PayloadBuildResult) -> Vec<Value> {
    let payload = ExecutionPayload::from_block(block, built.block_access_list.clone());
    // The engine API carries only requests with data: a bare type byte is dropped.
    let requests: Vec<Value> = built
        .requests
        .iter()
        .filter(|r| r.0.len() > 1)
        .map(|r| serde_json::to_value(r).expect("request to json"))
        .collect();
    vec![
        serde_json::to_value(payload).expect("payload to json"),
        json!([]),
        json!(H256::zero()),
        Value::Array(requests),
    ]
}

fn new_payload_v5(block: Block, built: &PayloadBuildResult) -> NewPayloadV5Request {
    let params = Some(new_payload_v5_params(block, built));
    NewPayloadV5Request::parse(&raw_params(&params)).expect("well-formed newPayloadV5 params")
}

/// `engine_newPayloadV5` params that claim `block`'s hash for a payload with other
/// contents, as a forged or corrupted request would.
fn forged_new_payload_v5_params(block: Block, built: &PayloadBuildResult) -> Vec<Value> {
    let mut params = new_payload_v5_params(block, built);
    params[0]["extraData"] = json!("0x01");
    params
}

/// A JSON-RPC request body.
fn request_body(method: &str, params: Vec<Value>) -> String {
    json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params}).to_string()
}

/// Stores the header of a block like `built`'s whose state is missing, and returns a child
/// of it with `built`'s contents and `state_root`, which `newPayload` can only stash, not
/// execute.
async fn child_of_a_parent_without_state(
    store: &Store,
    built: &PayloadBuildResult,
    state_root: H256,
) -> Block {
    let mut parent = built.payload.header.clone();
    parent.state_root = H256::repeat_byte(0x5a);
    parent.hash = Default::default();
    let parent_hash = parent.hash();
    store
        .add_block_header(parent_hash, parent.clone())
        .await
        .expect("store the parent's header");
    let mut child = built.payload.clone();
    child.header.parent_hash = parent_hash;
    child.header.number = parent.number + 1;
    child.header.timestamp = parent.timestamp + 12;
    child.header.state_root = state_root;
    child.header.hash = Default::default();
    child
}

/// Asserts that no `newPayload` request for `block_hash` is being received or executing.
fn assert_nothing_registered(context: &RpcApiContext, block_hash: H256) {
    assert!(
        !is_payload_receiving(context, block_hash),
        "a request still counts as receiving {block_hash:#x}"
    );
    assert!(
        !is_payload_in_flight(context, block_hash),
        "a request still counts as executing {block_hash:#x}"
    );
}

/// `engine_forkchoiceUpdatedV4` making `head` the head, with no safe or finalized block,
/// and with `attributes` if given.
fn forkchoice_update(head: H256, attributes: Option<Value>) -> RpcRequest {
    serde_json::from_value(json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "engine_forkchoiceUpdatedV4",
        "params": [
            {
                "headBlockHash": format!("{head:#x}"),
                "safeBlockHash": format!("{:#x}", H256::zero()),
                "finalizedBlockHash": format!("{:#x}", H256::zero()),
            },
            attributes,
        ],
    }))
    .expect("valid forkchoiceUpdated request")
}

/// Attributes for building a child of `parent`.
fn payload_attributes(parent: &BlockHeader) -> Value {
    json!({
        "timestamp": format!("{:#x}", parent.timestamp + 12),
        "prevRandao": format!("{:#x}", H256::zero()),
        "suggestedFeeRecipient": format!("{:#x}", H160::zero()),
        "withdrawals": [],
        "parentBeaconBlockRoot": format!("{:#x}", H256::zero()),
        "slotNumber": "0x2",
        "targetGasLimit": format!("{DEFAULT_BUILDER_GAS_CEIL:#x}"),
    })
}

/// Sends a forkchoice update. Opted out of the runtime's cooperative budget, so a poll
/// stops only where the update really waits: on the forkchoice lock or on its head's
/// execution.
fn send_update(
    context: &RpcApiContext,
    request: &RpcRequest,
) -> impl Future<Output = Result<Value, RpcErr>> {
    unconstrained(ForkChoiceUpdatedV4::call(request, context.clone()))
}

/// Polls `new_payload` until it has registered `block_hash` as executing. Until then
/// nothing can publish the block's outcome, so yielding between polls is harmless; from
/// then on the test must not yield until it has polled the updates under test.
async fn start_executing(
    context: &RpcApiContext,
    block_hash: H256,
    mut new_payload: Pin<&mut impl Future<Output = Result<Value, RpcErr>>>,
) {
    loop {
        assert!(
            futures::poll!(new_payload.as_mut()).is_pending(),
            "newPayload answered before its block executed"
        );
        if is_payload_in_flight(context, block_hash) {
            return;
        }
        tokio::task::yield_now().await;
    }
}

/// Polls `update` until it answers or `done` holds, and returns whether it answered.
///
/// While its head is being received, an update reads the store on the blocking pool, so it
/// may take several polls to get past those reads. Between polls the thread yields to the
/// OS, not to the runtime, so no task on the runtime runs meanwhile: in particular not the
/// one that publishes a block's outcome.
async fn poll_until<F: Future>(
    mut update: Pin<&mut F>,
    what: &str,
    mut done: impl FnMut() -> bool,
) -> bool {
    let started = std::time::Instant::now();
    loop {
        if futures::poll!(unconstrained(update.as_mut())).is_ready() {
            return true;
        }
        if done() {
            return false;
        }
        assert!(started.elapsed() < PROMPTLY, "{what}");
        std::thread::yield_now();
    }
}

fn latest_valid_hash(status: &Value) -> H256 {
    serde_json::from_value(status["latestValidHash"].clone()).expect("a latestValidHash")
}

fn payload_id(update: &Value) -> u64 {
    let id = update["payloadId"]
        .as_str()
        .unwrap_or_else(|| panic!("a payloadId; got {update}"));
    u64::from_str_radix(id.trim_start_matches("0x"), 16).expect("a hex payloadId")
}

/// The head of the last sync the node was asked to start, or zero if none was.
fn sync_head(context: &RpcApiContext) -> H256 {
    context
        .syncer
        .as_ref()
        .expect("a sync manager")
        .get_last_fcu_head()
}

/// Records a block as invalid, with `latest_valid` as its latest valid ancestor, and stores
/// the header of a child of it. Returns the child's hash.
async fn store_head_with_invalid_parent(store: &Store, latest_valid: &BlockHeader) -> H256 {
    let invalid_parent = H256::repeat_byte(0x13);
    store
        .set_latest_valid_ancestor(invalid_parent, latest_valid.hash())
        .await
        .expect("record the invalid block");
    let head = BlockHeader {
        parent_hash: invalid_parent,
        number: latest_valid.number + 2,
        timestamp: latest_valid.timestamp + 24,
        ..Default::default()
    };
    let head_hash = head.hash();
    store
        .add_block_header(head_hash, head)
        .await
        .expect("store the head's header");
    head_hash
}

/// Sends an update for `head` while an earlier update holds the forkchoice lock, waiting
/// for its own head to execute, with a wait short enough to run out in the queue. Returns
/// the queued update's response.
async fn send_update_that_gives_up_in_the_queue(context: &RpcApiContext, head: H256) -> Value {
    let executing = H256::repeat_byte(0x42);
    let _execution = hold_payload_in_flight(context, executing);
    let first_request = forkchoice_update(executing, None);
    let mut first = pin!(send_update(context, &first_request));
    assert!(
        futures::poll!(first.as_mut()).is_pending(),
        "the first update must wait for its head to execute"
    );
    let state = ForkChoiceState {
        head_block_hash: head,
        safe_block_hash: H256::zero(),
        finalized_block_hash: H256::zero(),
    };
    let wait_timeout = Duration::from_millis(50);
    let started = Instant::now();

    let update = timeout(
        PROMPTLY,
        unconstrained(forkchoice_updated_with_wait_timeout(
            context,
            &state,
            wait_timeout,
        )),
    )
    .await
    .expect("a queued update must give up once its wait runs out")
    .expect("forkchoiceUpdated returns a response");

    assert!(started.elapsed() >= wait_timeout);
    assert!(
        futures::poll!(first.as_mut()).is_pending(),
        "the earlier update must still be waiting for its head"
    );
    update
}

#[tokio::test]
async fn update_waits_for_its_head_to_execute_and_makes_it_the_head() {
    let store = setup_store().await;
    let genesis = store.get_block_header(0).unwrap().unwrap();
    let built = build_on(&store, &genesis, H160::zero());
    let block = built.payload.clone();
    let context = default_context_with_storage(store.clone()).await;
    let new_payload_request = new_payload_v5(block.clone(), &built);
    let update_request = forkchoice_update(block.hash(), None);

    let mut new_payload = pin!(new_payload_request.handle(context.clone()));
    let mut update = pin!(send_update(&context, &update_request));
    start_executing(&context, block.hash(), new_payload.as_mut()).await;
    assert!(
        futures::poll!(update.as_mut()).is_pending(),
        "the update must wait for its head to execute"
    );
    let (new_payload, update) = tokio::join!(new_payload, update);

    let new_payload = new_payload.expect("newPayload returns a payload status");
    assert_eq!(new_payload["status"], "VALID", "got {new_payload}");
    let update = update.expect("forkchoiceUpdated returns a response");
    assert_eq!(update["payloadStatus"]["status"], "VALID", "got {update}");
    assert_eq!(latest_valid_hash(&update["payloadStatus"]), block.hash());
    assert!(update["payloadId"].is_null(), "got {update}");
    assert_eq!(store.get_latest_block_header().hash(), block.hash());
    assert_eq!(sync_head(&context), H256::zero(), "no sync must start");
}

#[tokio::test]
async fn update_with_attributes_waits_for_its_head_and_starts_a_build() {
    let store = setup_store().await;
    let genesis = store.get_block_header(0).unwrap().unwrap();
    let built = build_on(&store, &genesis, H160::zero());
    let block = built.payload.clone();
    let context = default_context_with_storage(store.clone()).await;
    let new_payload_request = new_payload_v5(block.clone(), &built);
    let update_request = forkchoice_update(block.hash(), Some(payload_attributes(&block.header)));

    let mut new_payload = pin!(new_payload_request.handle(context.clone()));
    let mut update = pin!(send_update(&context, &update_request));
    start_executing(&context, block.hash(), new_payload.as_mut()).await;
    assert!(
        futures::poll!(update.as_mut()).is_pending(),
        "the update must wait for its head to execute"
    );
    let (new_payload, update) = tokio::join!(new_payload, update);

    let new_payload = new_payload.expect("newPayload returns a payload status");
    assert_eq!(new_payload["status"], "VALID", "got {new_payload}");
    let update = update.expect("forkchoiceUpdated returns a response");
    assert_eq!(update["payloadStatus"]["status"], "VALID", "got {update}");
    assert_eq!(latest_valid_hash(&update["payloadStatus"]), block.hash());
    assert!(
        update["payloadId"].is_string(),
        "a build must start on the new head; got {update}"
    );
    assert_eq!(store.get_latest_block_header().hash(), block.hash());
    assert_eq!(sync_head(&context), H256::zero(), "no sync must start");
}

#[tokio::test]
async fn update_waits_for_its_head_to_execute_and_reports_it_invalid() {
    let store = setup_store().await;
    let genesis = store.get_block_header(0).unwrap().unwrap();
    let built = build_on(&store, &genesis, H160::zero());
    // A state root execution cannot produce.
    let mut block = built.payload.clone();
    block.header.state_root = H256::repeat_byte(0xab);
    block.header.hash = Default::default();
    let context = default_context_with_storage(store.clone()).await;
    let new_payload_request = new_payload_v5(block.clone(), &built);
    let update_request = forkchoice_update(block.hash(), Some(payload_attributes(&block.header)));

    let mut new_payload = pin!(new_payload_request.handle(context.clone()));
    let mut update = pin!(send_update(&context, &update_request));
    start_executing(&context, block.hash(), new_payload.as_mut()).await;
    assert!(
        futures::poll!(update.as_mut()).is_pending(),
        "the update must wait for its head to execute"
    );
    let (new_payload, update) = tokio::join!(new_payload, update);

    let new_payload = new_payload.expect("newPayload returns a payload status");
    assert_eq!(new_payload["status"], "INVALID", "got {new_payload}");
    let update = update.expect("forkchoiceUpdated returns a response");
    assert_eq!(update["payloadStatus"]["status"], "INVALID", "got {update}");
    assert_eq!(latest_valid_hash(&update["payloadStatus"]), genesis.hash());
    assert!(update["payloadId"].is_null(), "got {update}");
    assert_eq!(store.get_latest_block_header().hash(), genesis.hash());
    assert_eq!(sync_head(&context), H256::zero(), "no sync must start");
}

#[tokio::test]
async fn updates_apply_in_arrival_order_while_the_first_waits_for_its_head() {
    let store = setup_store().await;
    let genesis = store.get_block_header(0).unwrap().unwrap();
    let built_a = build_on(&store, &genesis, H160::repeat_byte(0xa));
    let built_b = build_on(&store, &genesis, H160::repeat_byte(0xb));
    let (block_a, block_b) = (built_a.payload.clone(), built_b.payload.clone());
    assert_ne!(block_a.hash(), block_b.hash());
    let context = default_context_with_storage(store.clone()).await;
    // Block B is already known; block A, its sibling, is still executing when both
    // updates arrive, first the one for A and then the one for B.
    let known = new_payload_v5(block_b.clone(), &built_b)
        .handle(context.clone())
        .await
        .expect("newPayload returns a payload status");
    assert_eq!(known["status"], "VALID", "got {known}");
    let new_payload_request = new_payload_v5(block_a.clone(), &built_a);
    let first_request = forkchoice_update(block_a.hash(), None);
    let second_request = forkchoice_update(block_b.hash(), None);

    let mut new_payload = pin!(new_payload_request.handle(context.clone()));
    let mut first = pin!(send_update(&context, &first_request));
    let mut second = pin!(send_update(&context, &second_request));
    start_executing(&context, block_a.hash(), new_payload.as_mut()).await;
    assert!(
        futures::poll!(first.as_mut()).is_pending(),
        "the first update must wait for its head to execute"
    );
    assert!(
        futures::poll!(second.as_mut()).is_pending(),
        "the second update must wait for the first, even though its head is known"
    );
    let (new_payload, first, second) = tokio::join!(new_payload, first, second);

    let new_payload = new_payload.expect("newPayload returns a payload status");
    assert_eq!(new_payload["status"], "VALID", "got {new_payload}");
    let first = first.expect("forkchoiceUpdated returns a response");
    assert_eq!(first["payloadStatus"]["status"], "VALID", "got {first}");
    assert_eq!(latest_valid_hash(&first["payloadStatus"]), block_a.hash());
    let second = second.expect("forkchoiceUpdated returns a response");
    assert_eq!(second["payloadStatus"]["status"], "VALID", "got {second}");
    assert_eq!(latest_valid_hash(&second["payloadStatus"]), block_b.hash());
    assert_eq!(
        store.get_latest_block_header().hash(),
        block_b.hash(),
        "the head the later update set must stay the head"
    );
}

#[tokio::test]
async fn update_for_an_unknown_head_not_executing_answers_syncing_at_once() {
    let store = setup_store().await;
    let genesis = store.get_block_header(0).unwrap().unwrap();
    let context = default_context_with_storage(store.clone()).await;
    let unknown = H256::repeat_byte(0x42);
    let request = forkchoice_update(unknown, Some(payload_attributes(&genesis)));

    let update = timeout(PROMPTLY, send_update(&context, &request))
        .await
        .expect("an update whose head is not executing must not wait")
        .expect("forkchoiceUpdated returns a response");

    assert_eq!(update["payloadStatus"]["status"], "SYNCING", "got {update}");
    assert!(update["payloadId"].is_null(), "got {update}");
    assert_eq!(store.get_latest_block_header().hash(), genesis.hash());
    assert_eq!(
        sync_head(&context),
        unknown,
        "a sync to the head must start"
    );
}

#[tokio::test]
async fn update_whose_head_execution_is_abandoned_answers_syncing() {
    let store = setup_store().await;
    let genesis = store.get_block_header(0).unwrap().unwrap();
    let context = default_context_with_storage(store.clone()).await;
    let head = H256::repeat_byte(0x42);
    let execution = hold_payload_in_flight(&context, head);
    let request = forkchoice_update(head, None);

    let mut update = pin!(send_update(&context, &request));
    assert!(
        futures::poll!(update.as_mut()).is_pending(),
        "the update must wait for its head to execute"
    );
    // The execution's task panicked or was cancelled before publishing an outcome.
    drop(execution);
    let update = timeout(PROMPTLY, update)
        .await
        .expect("the update must stop waiting once the execution is abandoned")
        .expect("forkchoiceUpdated returns a response");

    assert_eq!(update["payloadStatus"]["status"], "SYNCING", "got {update}");
    assert!(update["payloadId"].is_null(), "got {update}");
    assert_eq!(store.get_latest_block_header().hash(), genesis.hash());
    assert_eq!(sync_head(&context), head, "a sync to the head must start");
}

#[tokio::test]
async fn a_dropped_update_lets_the_next_one_run() {
    let store = setup_store().await;
    let genesis = store.get_block_header(0).unwrap().unwrap();
    let built = build_on(&store, &genesis, H160::zero());
    let block = built.payload.clone();
    let context = default_context_with_storage(store.clone()).await;
    let known = new_payload_v5(block.clone(), &built)
        .handle(context.clone())
        .await
        .expect("newPayload returns a payload status");
    assert_eq!(known["status"], "VALID", "got {known}");
    let executing = H256::repeat_byte(0x42);
    let _execution = hold_payload_in_flight(&context, executing);
    let first_request = forkchoice_update(executing, None);
    let second_request = forkchoice_update(block.hash(), None);

    let mut first = Box::pin(send_update(&context, &first_request));
    let mut second = pin!(send_update(&context, &second_request));
    assert!(
        futures::poll!(first.as_mut()).is_pending(),
        "the first update must wait for its head to execute"
    );
    assert!(
        futures::poll!(second.as_mut()).is_pending(),
        "the second update must wait for the first"
    );
    // The consensus client that sent the first update went away.
    drop(first);
    let second = timeout(PROMPTLY, second)
        .await
        .expect("a dropped update must let the next one run")
        .expect("forkchoiceUpdated returns a response");

    assert_eq!(second["payloadStatus"]["status"], "VALID", "got {second}");
    assert_eq!(store.get_latest_block_header().hash(), block.hash());
}

#[tokio::test]
async fn update_during_a_deep_reorg_answers_syncing_without_queueing() {
    let store = setup_store().await;
    let genesis = store.get_block_header(0).unwrap().unwrap();
    let built = build_on(&store, &genesis, H160::zero());
    let block = built.payload.clone();
    let context = default_context_with_storage(store.clone()).await;
    let known = new_payload_v5(block.clone(), &built)
        .handle(context.clone())
        .await
        .expect("newPayload returns a payload status");
    assert_eq!(known["status"], "VALID", "got {known}");
    // An earlier update holds the forkchoice lock while it waits for its head.
    let executing = H256::repeat_byte(0x42);
    let _execution = hold_payload_in_flight(&context, executing);
    let first_request = forkchoice_update(executing, None);
    let mut first = pin!(send_update(&context, &first_request));
    assert!(
        futures::poll!(first.as_mut()).is_pending(),
        "the first update must wait for its head to execute"
    );
    let _reorg = context
        .blockchain
        .enter_reorg()
        .expect("no deep reorg is running yet");
    let request = forkchoice_update(block.hash(), None);

    let update = timeout(PROMPTLY, send_update(&context, &request))
        .await
        .expect("an update during a deep reorg must not queue for the forkchoice lock")
        .expect("forkchoiceUpdated returns a response");

    assert_eq!(update["payloadStatus"]["status"], "SYNCING", "got {update}");
    assert!(update["payloadId"].is_null(), "got {update}");
    assert_eq!(store.get_latest_block_header().hash(), genesis.hash());
    assert_eq!(
        sync_head(&context),
        H256::zero(),
        "no sync must start during a deep reorg"
    );
}

#[tokio::test]
async fn update_for_an_invalid_head_during_a_deep_reorg_answers_invalid_without_queueing() {
    let store = setup_store().await;
    let genesis = store.get_block_header(0).unwrap().unwrap();
    let context = default_context_with_storage(store.clone()).await;
    let invalid = H256::repeat_byte(0x13);
    store
        .set_latest_valid_ancestor(invalid, genesis.hash())
        .await
        .expect("record the invalid block");
    // An earlier update holds the forkchoice lock while it waits for its head.
    let executing = H256::repeat_byte(0x42);
    let _execution = hold_payload_in_flight(&context, executing);
    let first_request = forkchoice_update(executing, None);
    let mut first = pin!(send_update(&context, &first_request));
    assert!(
        futures::poll!(first.as_mut()).is_pending(),
        "the first update must wait for its head to execute"
    );
    let _reorg = context
        .blockchain
        .enter_reorg()
        .expect("no deep reorg is running yet");
    let request = forkchoice_update(invalid, None);

    let update = timeout(PROMPTLY, send_update(&context, &request))
        .await
        .expect("an update during a deep reorg must not queue for the forkchoice lock")
        .expect("forkchoiceUpdated returns a response");

    assert_eq!(update["payloadStatus"]["status"], "INVALID", "got {update}");
    assert_eq!(latest_valid_hash(&update["payloadStatus"]), genesis.hash());
    assert!(update["payloadId"].is_null(), "got {update}");
    assert_eq!(store.get_latest_block_header().hash(), genesis.hash());
    assert_eq!(
        sync_head(&context),
        H256::zero(),
        "no sync must start during a deep reorg"
    );
}

#[tokio::test]
async fn update_for_a_head_with_an_invalid_parent_during_a_deep_reorg_answers_invalid() {
    let store = setup_store().await;
    let genesis = store.get_block_header(0).unwrap().unwrap();
    let context = default_context_with_storage(store.clone()).await;
    let head_hash = store_head_with_invalid_parent(&store, &genesis).await;
    // An earlier update holds the forkchoice lock while it waits for its head.
    let executing = H256::repeat_byte(0x42);
    let _execution = hold_payload_in_flight(&context, executing);
    let first_request = forkchoice_update(executing, None);
    let mut first = pin!(send_update(&context, &first_request));
    assert!(
        futures::poll!(first.as_mut()).is_pending(),
        "the first update must wait for its head to execute"
    );
    let _reorg = context
        .blockchain
        .enter_reorg()
        .expect("no deep reorg is running yet");
    let request = forkchoice_update(head_hash, None);

    let update = timeout(PROMPTLY, send_update(&context, &request))
        .await
        .expect("an update during a deep reorg must not queue for the forkchoice lock")
        .expect("forkchoiceUpdated returns a response");

    assert_eq!(update["payloadStatus"]["status"], "INVALID", "got {update}");
    assert_eq!(latest_valid_hash(&update["payloadStatus"]), genesis.hash());
    assert!(update["payloadId"].is_null(), "got {update}");
    assert_eq!(
        store.get_latest_valid_ancestor(head_hash).await.unwrap(),
        Some(genesis.hash()),
        "the head must be recorded as invalid too"
    );
    assert_eq!(store.get_latest_block_header().hash(), genesis.hash());
    assert_eq!(
        sync_head(&context),
        H256::zero(),
        "no sync must start during a deep reorg"
    );
}

#[tokio::test]
async fn queued_update_gives_up_at_its_deadline_and_answers_syncing_without_a_sync() {
    let store = setup_store().await;
    let genesis = store.get_block_header(0).unwrap().unwrap();
    let context = default_context_with_storage(store.clone()).await;
    let unknown = H256::repeat_byte(0x43);

    let update = send_update_that_gives_up_in_the_queue(&context, unknown).await;

    assert_eq!(update["payloadStatus"]["status"], "SYNCING", "got {update}");
    assert!(update["payloadId"].is_null(), "got {update}");
    assert_eq!(store.get_latest_block_header().hash(), genesis.hash());
    assert_eq!(
        sync_head(&context),
        H256::zero(),
        "an update that never applied must not start a sync"
    );
}

#[tokio::test]
async fn queued_update_for_an_invalid_head_answers_invalid_at_its_deadline() {
    let store = setup_store().await;
    let genesis = store.get_block_header(0).unwrap().unwrap();
    let context = default_context_with_storage(store.clone()).await;
    let invalid = H256::repeat_byte(0x13);
    store
        .set_latest_valid_ancestor(invalid, genesis.hash())
        .await
        .expect("record the invalid block");

    let update = send_update_that_gives_up_in_the_queue(&context, invalid).await;

    assert_eq!(update["payloadStatus"]["status"], "INVALID", "got {update}");
    assert_eq!(latest_valid_hash(&update["payloadStatus"]), genesis.hash());
    assert!(update["payloadId"].is_null(), "got {update}");
    assert_eq!(store.get_latest_block_header().hash(), genesis.hash());
    assert_eq!(
        sync_head(&context),
        H256::zero(),
        "an update that never applied must not start a sync"
    );
}

#[tokio::test]
async fn queued_update_for_a_head_with_an_invalid_parent_answers_invalid_at_its_deadline() {
    let store = setup_store().await;
    let genesis = store.get_block_header(0).unwrap().unwrap();
    let context = default_context_with_storage(store.clone()).await;
    let head_hash = store_head_with_invalid_parent(&store, &genesis).await;

    let update = send_update_that_gives_up_in_the_queue(&context, head_hash).await;

    assert_eq!(update["payloadStatus"]["status"], "INVALID", "got {update}");
    assert_eq!(latest_valid_hash(&update["payloadStatus"]), genesis.hash());
    assert!(update["payloadId"].is_null(), "got {update}");
    assert_eq!(
        store.get_latest_valid_ancestor(head_hash).await.unwrap(),
        Some(genesis.hash()),
        "the head must be recorded as invalid too"
    );
    assert_eq!(store.get_latest_block_header().hash(), genesis.hash());
    assert_eq!(
        sync_head(&context),
        H256::zero(),
        "an update that never applied must not start a sync"
    );
}

#[tokio::test]
async fn updates_with_attributes_apply_and_register_builds_in_arrival_order() {
    let store = setup_store().await;
    let genesis = store.get_block_header(0).unwrap().unwrap();
    let built_a = build_on(&store, &genesis, H160::repeat_byte(0xa));
    let built_b = build_on(&store, &genesis, H160::repeat_byte(0xb));
    let (block_a, block_b) = (built_a.payload.clone(), built_b.payload.clone());
    let context = default_context_with_storage(store.clone()).await;
    // Block B is already known; block A, its sibling, is still executing when both
    // updates arrive, first the one for A and then the one for B, each asking for a build.
    let known = new_payload_v5(block_b.clone(), &built_b)
        .handle(context.clone())
        .await
        .expect("newPayload returns a payload status");
    assert_eq!(known["status"], "VALID", "got {known}");
    let new_payload_request = new_payload_v5(block_a.clone(), &built_a);
    let first_request =
        forkchoice_update(block_a.hash(), Some(payload_attributes(&block_a.header)));
    let second_request =
        forkchoice_update(block_b.hash(), Some(payload_attributes(&block_b.header)));

    let mut new_payload = pin!(new_payload_request.handle(context.clone()));
    let mut first = pin!(send_update(&context, &first_request));
    let mut second = pin!(send_update(&context, &second_request));
    start_executing(&context, block_a.hash(), new_payload.as_mut()).await;
    assert!(
        futures::poll!(first.as_mut()).is_pending(),
        "the first update must wait for its head to execute"
    );
    assert!(
        futures::poll!(second.as_mut()).is_pending(),
        "the second update must wait for the first"
    );
    let new_payload = new_payload
        .await
        .expect("newPayload returns a payload status");
    assert_eq!(new_payload["status"], "VALID", "got {new_payload}");

    // With the payload registry held, the first update stops right before it registers
    // its build, after it made A the head.
    let payloads = context.blockchain.payloads.lock().await;
    timeout(PROMPTLY, async {
        while store.get_latest_block_header().hash() != block_a.hash() {
            assert!(
                futures::poll!(first.as_mut()).is_pending(),
                "the first update cannot finish before it registers its build"
            );
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the first update must make its head the head");
    assert!(
        timeout(
            Duration::from_millis(200),
            futures::future::join(first.as_mut(), second.as_mut()),
        )
        .await
        .is_err(),
        "neither update can finish while the payload registry is held"
    );
    assert_eq!(
        store.get_latest_block_header().hash(),
        block_a.hash(),
        "the second update must not apply before the first registered its build"
    );
    assert!(payloads.is_empty());
    drop(payloads);
    let (first, second) = tokio::join!(first, second);

    let first = first.expect("forkchoiceUpdated returns a response");
    assert_eq!(first["payloadStatus"]["status"], "VALID", "got {first}");
    assert_eq!(latest_valid_hash(&first["payloadStatus"]), block_a.hash());
    let second = second.expect("forkchoiceUpdated returns a response");
    assert_eq!(second["payloadStatus"]["status"], "VALID", "got {second}");
    assert_eq!(latest_valid_hash(&second["payloadStatus"]), block_b.hash());
    assert_eq!(store.get_latest_block_header().hash(), block_b.hash());
    let (first_id, second_id) = (payload_id(&first), payload_id(&second));
    let registered: Vec<u64> = context
        .blockchain
        .payloads
        .lock()
        .await
        .iter()
        .map(|(id, _)| *id)
        .collect();
    assert_eq!(
        registered,
        vec![first_id, second_id],
        "builds must be registered in arrival order"
    );
    for (id, parent) in [(first_id, block_a.hash()), (second_id, block_b.hash())] {
        let built = context
            .blockchain
            .get_payload(id)
            .await
            .expect("each requested build must produce a payload");
        assert_eq!(built.payload.header.parent_hash, parent);
    }
}

#[tokio::test]
async fn update_waits_while_its_head_is_received_then_executes_and_starts_a_build() {
    let store = setup_store().await;
    let genesis = store.get_block_header(0).unwrap().unwrap();
    let built = build_on(&store, &genesis, H160::zero());
    let block = built.payload.clone();
    let context = default_context_with_storage(store.clone()).await;
    // The head's newPayload has read the block hash and is still decoding and checking the
    // payload when the update arrives.
    let receiving = hold_payload_receiving(&context, block.hash());
    let update_request = forkchoice_update(block.hash(), Some(payload_attributes(&block.header)));

    let mut update = pin!(send_update(&context, &update_request));
    assert!(
        futures::poll!(update.as_mut()).is_pending(),
        "the update must wait while its head's newPayload is received"
    );
    assert_eq!(receiving.waiter_count(), 1);

    // The request has checked the block and starts executing it.
    let execution = receiving.promote_to_executing(&context);
    assert!(!is_payload_receiving(&context, block.hash()));
    let receivers = execution.receiver_count();
    assert!(
        !poll_until(
            update.as_mut(),
            "the update must now wait for the execution's outcome",
            || execution.receiver_count() == receivers + 1
        )
        .await,
        "the update must keep waiting while its head executes"
    );

    // An execution stores the block before it publishes its outcome.
    context
        .blockchain
        .add_block(block.clone())
        .expect("execute and store the head");
    execution.publish_valid(block.hash());
    let update = timeout(PROMPTLY, update)
        .await
        .expect("the update must stop waiting once its head's outcome is published")
        .expect("forkchoiceUpdated returns a response");

    assert_eq!(update["payloadStatus"]["status"], "VALID", "got {update}");
    assert_eq!(latest_valid_hash(&update["payloadStatus"]), block.hash());
    assert!(
        update["payloadId"].is_string(),
        "a build must start on the new head; got {update}"
    );
    assert_eq!(store.get_latest_block_header().hash(), block.hash());
    assert_eq!(sync_head(&context), H256::zero(), "no sync must start");
}

#[tokio::test]
async fn update_follows_the_real_payload_into_execution_without_waiting_for_a_slow_duplicate() {
    let store = setup_store().await;
    let genesis = store.get_block_header(0).unwrap().unwrap();
    let built = build_on(&store, &genesis, H160::zero());
    let block = built.payload.clone();
    let context = default_context_with_storage(store.clone()).await;
    // A duplicate of the head's newPayload has read the block hash and is slow to decode
    // the payload.
    let slow_duplicate = hold_payload_receiving(&context, block.hash());
    let new_payload_request = new_payload_v5(block.clone(), &built);
    let update_request = forkchoice_update(block.hash(), None);

    let mut update = pin!(send_update(&context, &update_request));
    assert!(
        futures::poll!(update.as_mut()).is_pending(),
        "the update must wait while its head's newPayload is received"
    );
    assert_eq!(slow_duplicate.waiter_count(), 1);

    let mut new_payload = pin!(new_payload_request.handle(context.clone()));
    start_executing(&context, block.hash(), new_payload.as_mut()).await;
    assert!(
        is_payload_receiving(&context, block.hash()),
        "the duplicate is still being received"
    );
    assert!(
        !poll_until(
            update.as_mut(),
            "the update must wait for the execution, not for the duplicate",
            || slow_duplicate.waiter_count() == 0
        )
        .await,
        "the update must wait for its head to execute"
    );
    let (new_payload, update) = tokio::join!(new_payload, update);

    let new_payload = new_payload.expect("newPayload returns a payload status");
    assert_eq!(new_payload["status"], "VALID", "got {new_payload}");
    let update = update.expect("forkchoiceUpdated returns a response");
    assert_eq!(update["payloadStatus"]["status"], "VALID", "got {update}");
    assert_eq!(latest_valid_hash(&update["payloadStatus"]), block.hash());
    assert!(update["payloadId"].is_null(), "got {update}");
    assert_eq!(store.get_latest_block_header().hash(), block.hash());
    assert_eq!(sync_head(&context), H256::zero(), "no sync must start");
    assert!(
        is_payload_receiving(&context, block.hash()),
        "the update must have answered while the duplicate was still being received"
    );
    drop(slow_duplicate);
    assert_nothing_registered(&context, block.hash());
}

#[tokio::test]
async fn forged_payloads_claiming_the_head_hash_leave_nothing_that_holds_up_the_real_one() {
    let store = setup_store().await;
    let genesis = store.get_block_header(0).unwrap().unwrap();
    let built = build_on(&store, &genesis, H160::zero());
    let block = built.payload.clone();
    let head = block.hash();
    let context = default_context_with_storage(store.clone()).await;
    let auth = jwt_auth_header_for(&context);

    // Through the standard handler: the payload does not hash to the hash it claims.
    let forged = NewPayloadV5Request::parse(&raw_params(&Some(forged_new_payload_v5_params(
        block.clone(),
        &built,
    ))))
    .expect("well-formed newPayloadV5 params");
    let status = forged
        .handle(context.clone())
        .await
        .expect("newPayload returns a payload status");
    assert_eq!(status["status"], "INVALID", "got {status}");
    assert_nothing_registered(&context, head);

    // Through the raw-body fast path, likewise.
    let response = call_authrpc(
        &context,
        auth.clone(),
        request_body(
            "engine_newPayloadV5",
            forged_new_payload_v5_params(block.clone(), &built),
        ),
    )
    .await;
    assert_eq!(response["result"]["status"], "INVALID", "got {response}");
    assert_nothing_registered(&context, head);

    // Through the raw-body path, with a transaction that is not valid RLP.
    let mut params = new_payload_v5_params(block.clone(), &built);
    params[0]["transactions"] = json!(["0x01"]);
    let response = call_authrpc(
        &context,
        auth.clone(),
        request_body("engine_newPayloadV5", params),
    )
    .await;
    assert_eq!(response["result"]["status"], "INVALID", "got {response}");
    assert_nothing_registered(&context, head);

    // Through the raw-body V3 path, which rejects the block's fork before it decodes
    // the transaction that is not valid RLP. Without its slotNumber, which V3 checks
    // for before the fork, the payload has the fields V3 takes.
    let mut payload = serde_json::to_value(ExecutionPayload::from_block(block.clone(), None))
        .expect("payload to json");
    payload["transactions"] = json!(["0x01"]);
    payload
        .as_object_mut()
        .expect("payload object")
        .remove("slotNumber");
    let response = call_authrpc(
        &context,
        auth,
        request_body(
            "engine_newPayloadV3",
            vec![payload, json!([]), json!(H256::zero())],
        ),
    )
    .await;
    assert_eq!(response["error"]["code"], -38005, "got {response}");
    assert_nothing_registered(&context, head);

    // Through the V4 handler, which rejects the block's fork, again without the
    // slotNumber it checks for first.
    let mut payload = ExecutionPayload::from_block(block.clone(), None);
    payload.slot_number = None;
    let wrong_version = NewPayloadV4Request {
        payload,
        expected_blob_versioned_hashes: Vec::new(),
        parent_beacon_block_root: H256::zero(),
        execution_requests: Vec::new(),
    }
    .handle(context.clone())
    .await;
    assert!(
        matches!(wrong_version, Err(RpcErr::UnsupportedFork(_))),
        "got {wrong_version:?}"
    );
    assert_nothing_registered(&context, head);

    // The real payload still executes, and an update for it does not wait.
    let status = new_payload_v5(block.clone(), &built)
        .handle(context.clone())
        .await
        .expect("newPayload returns a payload status");
    assert_eq!(status["status"], "VALID", "got {status}");
    let request = forkchoice_update(head, None);
    let update = timeout(PROMPTLY, send_update(&context, &request))
        .await
        .expect("an update must not wait for requests that have answered")
        .expect("forkchoiceUpdated returns a response");
    assert_eq!(update["payloadStatus"]["status"], "VALID", "got {update}");
    assert_eq!(store.get_latest_block_header().hash(), head);
    assert_eq!(sync_head(&context), H256::zero(), "no sync must start");
}

#[tokio::test]
async fn a_forged_payload_sent_while_the_head_executes_does_not_join_its_execution() {
    let store = setup_store().await;
    let genesis = store.get_block_header(0).unwrap().unwrap();
    let built = build_on(&store, &genesis, H160::zero());
    let block = built.payload.clone();
    let context = default_context_with_storage(store.clone()).await;
    let new_payload_request = new_payload_v5(block.clone(), &built);
    let forged = NewPayloadV5Request::parse(&raw_params(&Some(forged_new_payload_v5_params(
        block.clone(),
        &built,
    ))))
    .expect("well-formed newPayloadV5 params");
    let update_request = forkchoice_update(block.hash(), None);

    let mut new_payload = pin!(new_payload_request.handle(context.clone()));
    let mut update = pin!(send_update(&context, &update_request));
    start_executing(&context, block.hash(), new_payload.as_mut()).await;
    assert!(
        futures::poll!(update.as_mut()).is_pending(),
        "the update must wait for its head to execute"
    );

    let forged = forged
        .handle(context.clone())
        .await
        .expect("newPayload returns a payload status");
    assert_eq!(
        forged["status"], "INVALID",
        "a forged payload must not get the real execution's outcome; got {forged}"
    );
    assert!(!is_payload_receiving(&context, block.hash()));
    let (new_payload, update) = tokio::join!(new_payload, update);

    let new_payload = new_payload.expect("newPayload returns a payload status");
    assert_eq!(new_payload["status"], "VALID", "got {new_payload}");
    let update = update.expect("forkchoiceUpdated returns a response");
    assert_eq!(update["payloadStatus"]["status"], "VALID", "got {update}");
    assert_eq!(store.get_latest_block_header().hash(), block.hash());
    assert_eq!(sync_head(&context), H256::zero(), "no sync must start");
    assert_nothing_registered(&context, block.hash());
}

#[tokio::test]
async fn a_dropped_update_waiting_on_a_received_head_lets_the_next_one_run() {
    let store = setup_store().await;
    let genesis = store.get_block_header(0).unwrap().unwrap();
    let built = build_on(&store, &genesis, H160::zero());
    let block = built.payload.clone();
    let context = default_context_with_storage(store.clone()).await;
    let known = new_payload_v5(block.clone(), &built)
        .handle(context.clone())
        .await
        .expect("newPayload returns a payload status");
    assert_eq!(known["status"], "VALID", "got {known}");
    let received = H256::repeat_byte(0x42);
    let receiving = hold_payload_receiving(&context, received);
    let first_request = forkchoice_update(received, None);
    let second_request = forkchoice_update(block.hash(), None);

    let mut first = Box::pin(send_update(&context, &first_request));
    let mut second = pin!(send_update(&context, &second_request));
    assert!(
        futures::poll!(first.as_mut()).is_pending(),
        "the first update must wait while its head's newPayload is received"
    );
    assert_eq!(receiving.waiter_count(), 1);
    assert!(
        futures::poll!(second.as_mut()).is_pending(),
        "the second update must wait for the first"
    );
    // The consensus client that sent the first update went away.
    drop(first);
    assert_eq!(
        receiving.waiter_count(),
        0,
        "a dropped update must stop waiting"
    );
    let second = timeout(PROMPTLY, second)
        .await
        .expect("a dropped update must let the next one run")
        .expect("forkchoiceUpdated returns a response");

    assert_eq!(second["payloadStatus"]["status"], "VALID", "got {second}");
    assert_eq!(store.get_latest_block_header().hash(), block.hash());
    assert!(
        is_payload_receiving(&context, received),
        "the first update's head is still being received"
    );
}

#[tokio::test(start_paused = true)]
async fn one_deadline_bounds_the_queue_the_received_head_and_its_execution_together() {
    let store = setup_store().await;
    let context = default_context_with_storage(store.clone()).await;
    // An earlier update holds the forkchoice lock while it waits for its own head.
    let earlier_head = H256::repeat_byte(0x42);
    let earlier_execution = hold_payload_in_flight(&context, earlier_head);
    let first_request = forkchoice_update(earlier_head, None);
    let mut first = pin!(send_update(&context, &first_request));
    assert!(
        futures::poll!(first.as_mut()).is_pending(),
        "the first update must wait for its head to execute"
    );
    let head = H256::repeat_byte(0x43);
    let receiving = hold_payload_receiving(&context, head);
    let state = ForkChoiceState {
        head_block_hash: head,
        safe_block_hash: H256::zero(),
        finalized_block_hash: H256::zero(),
    };
    let wait_timeout = Duration::from_secs(2);
    let part = Duration::from_millis(500);
    let just_before = Duration::from_millis(5);
    let started = Instant::now();
    let mut update = pin!(unconstrained(forkchoice_updated_with_wait_timeout(
        &context,
        &state,
        wait_timeout,
    )));

    // Part of the budget goes by in the queue.
    assert!(
        futures::poll!(update.as_mut()).is_pending(),
        "the update must wait for the earlier one"
    );
    advance(part).await;
    assert!(
        futures::poll!(update.as_mut()).is_pending(),
        "the update must wait for the earlier one"
    );
    assert_eq!(
        receiving.waiter_count(),
        0,
        "the update must still be queued"
    );
    drop(earlier_execution);
    first.await.expect("forkchoiceUpdated returns a response");
    assert_eq!(
        started.elapsed(),
        part,
        "the clock moves only when advanced"
    );

    // Part goes by while the head's newPayload is received.
    assert!(
        futures::poll!(update.as_mut()).is_pending(),
        "the update must wait while its head's newPayload is received"
    );
    assert_eq!(receiving.waiter_count(), 1);
    advance(part).await;
    assert!(
        futures::poll!(update.as_mut()).is_pending(),
        "the update must wait while its head's newPayload is received"
    );
    let execution = receiving.promote_to_executing(&context);
    let receivers = execution.receiver_count();
    assert!(
        !poll_until(
            update.as_mut(),
            "the update must now wait for the execution's outcome",
            || execution.receiver_count() == receivers + 1
        )
        .await,
        "the update must wait while its head executes"
    );

    // The rest goes by while the head executes: what is left of the budget, not a new one.
    advance(wait_timeout - 2 * part - just_before).await;
    assert!(
        futures::poll!(update.as_mut()).is_pending(),
        "the update must wait until its budget is spent"
    );
    advance(just_before).await;
    let update = timeout(PROMPTLY, update)
        .await
        .expect("the update must stop waiting once its budget is spent")
        .expect("forkchoiceUpdated returns a response");

    assert_eq!(started.elapsed(), wait_timeout);
    assert_eq!(update["payloadStatus"]["status"], "SYNCING", "got {update}");
    assert!(
        is_payload_in_flight(&context, head),
        "the wait ended on its deadline, not on an outcome"
    );
    drop(execution);
}

#[tokio::test]
async fn update_answers_once_its_head_executed_without_waiting_for_a_slow_duplicate() {
    let store = setup_store().await;
    let genesis = store.get_block_header(0).unwrap().unwrap();
    let built = build_on(&store, &genesis, H160::zero());
    let block = built.payload.clone();
    let context = default_context_with_storage(store.clone()).await;
    // A duplicate of the head's newPayload has read the block hash and is slow to decode
    // the payload.
    let slow_duplicate = hold_payload_receiving(&context, block.hash());
    let update_request = forkchoice_update(block.hash(), None);
    let mut update = pin!(send_update(&context, &update_request));
    assert!(
        futures::poll!(update.as_mut()).is_pending(),
        "the update must wait while its head's newPayload is received"
    );
    assert_eq!(slow_duplicate.waiter_count(), 1);

    // The real request executes the block and answers before the update looks again.
    let new_payload = new_payload_v5(block.clone(), &built)
        .handle(context.clone())
        .await
        .expect("newPayload returns a payload status");
    assert_eq!(new_payload["status"], "VALID", "got {new_payload}");
    let update = timeout(PROMPTLY, update)
        .await
        .expect("the update must not wait for the duplicate once its head executed")
        .expect("forkchoiceUpdated returns a response");

    assert_eq!(update["payloadStatus"]["status"], "VALID", "got {update}");
    assert_eq!(latest_valid_hash(&update["payloadStatus"]), block.hash());
    assert_eq!(store.get_latest_block_header().hash(), block.hash());
    assert_eq!(sync_head(&context), H256::zero(), "no sync must start");
    assert!(
        is_payload_receiving(&context, block.hash()),
        "the duplicate is still being received"
    );
}

#[tokio::test]
async fn update_for_a_stored_head_does_not_wait_for_a_request_receiving_it() {
    let store = setup_store().await;
    let genesis = store.get_block_header(0).unwrap().unwrap();
    let built = build_on(&store, &genesis, H160::zero());
    let block = built.payload.clone();
    let context = default_context_with_storage(store.clone()).await;
    let known = new_payload_v5(block.clone(), &built)
        .handle(context.clone())
        .await
        .expect("newPayload returns a payload status");
    assert_eq!(known["status"], "VALID", "got {known}");
    // A request claiming the stored head, a late duplicate or a forged payload, is still
    // being received.
    let receiving = hold_payload_receiving(&context, block.hash());
    let request = forkchoice_update(block.hash(), None);

    let update = timeout(PROMPTLY, send_update(&context, &request))
        .await
        .expect("an update for a stored head must not wait for a request receiving it")
        .expect("forkchoiceUpdated returns a response");

    assert_eq!(update["payloadStatus"]["status"], "VALID", "got {update}");
    assert_eq!(latest_valid_hash(&update["payloadStatus"]), block.hash());
    assert_eq!(store.get_latest_block_header().hash(), block.hash());
    assert_eq!(receiving.waiter_count(), 0);
    assert!(is_payload_receiving(&context, block.hash()));
}

#[tokio::test]
async fn update_for_an_invalid_head_does_not_wait_for_a_request_receiving_it() {
    let store = setup_store().await;
    let genesis = store.get_block_header(0).unwrap().unwrap();
    let context = default_context_with_storage(store.clone()).await;
    let invalid = H256::repeat_byte(0x13);
    store
        .set_latest_valid_ancestor(invalid, genesis.hash())
        .await
        .expect("record the invalid block");
    let receiving = hold_payload_receiving(&context, invalid);
    let request = forkchoice_update(invalid, None);

    let update = timeout(PROMPTLY, send_update(&context, &request))
        .await
        .expect("an update for an invalid head must not wait for a request receiving it")
        .expect("forkchoiceUpdated returns a response");

    assert_eq!(update["payloadStatus"]["status"], "INVALID", "got {update}");
    assert_eq!(latest_valid_hash(&update["payloadStatus"]), genesis.hash());
    assert_eq!(store.get_latest_block_header().hash(), genesis.hash());
    assert_eq!(receiving.waiter_count(), 0);
    assert!(is_payload_receiving(&context, invalid));
}

#[tokio::test]
async fn update_for_a_stashed_head_still_waits_for_a_request_receiving_it() {
    let store = setup_store().await;
    let genesis = store.get_block_header(0).unwrap().unwrap();
    let built = build_on(&store, &genesis, H160::zero());
    let context = default_context_with_storage(store.clone()).await;
    // A state root the store has, so only the head never having been executed keeps it
    // from being settled.
    let child = child_of_a_parent_without_state(&store, &built, genesis.state_root).await;
    assert!(store.has_state_root(child.header.state_root).unwrap());
    let stashed = new_payload_v5(child.clone(), &built)
        .handle(context.clone())
        .await
        .expect("newPayload returns a payload status");
    assert_eq!(stashed["status"], "ACCEPTED", "got {stashed}");
    // A request for the stashed block, which may yet execute it, is being received.
    let receiving = hold_payload_receiving(&context, child.hash());
    let request = forkchoice_update(child.hash(), None);

    let mut update = pin!(send_update(&context, &request));
    assert!(
        timeout(Duration::from_millis(200), update.as_mut())
            .await
            .is_err(),
        "an update for a head that was only stashed must wait for a request receiving it"
    );
    assert_eq!(receiving.waiter_count(), 1);
    drop(receiving);
    let update = timeout(PROMPTLY, update)
        .await
        .expect("the update must stop waiting once no request receives its head")
        .expect("forkchoiceUpdated returns a response");

    assert_eq!(update["payloadStatus"]["status"], "SYNCING", "got {update}");
}

#[tokio::test(start_paused = true)]
async fn update_answers_invalid_once_a_receiving_request_records_its_head_invalid() {
    let store = setup_store().await;
    let genesis = store.get_block_header(0).unwrap().unwrap();
    let context = default_context_with_storage(store.clone()).await;
    let head = H256::repeat_byte(0x13);
    let first = hold_payload_receiving(&context, head);
    let slow_duplicate = hold_payload_receiving(&context, head);
    let request = forkchoice_update(head, None);
    // The clock moves only while the runtime has nothing to do and no blocking-pool task is
    // running, so the update has read the store and waits on the requests receiving its
    // head alone once this much time has gone by.
    let a_while = Duration::from_millis(100);
    let started = Instant::now();
    let mut update = pin!(send_update(&context, &request));
    assert!(
        timeout(a_while, update.as_mut()).await.is_err(),
        "the update must wait while its head's newPayload is received"
    );
    assert_eq!(slow_duplicate.waiter_count(), 1);

    // The first request finds the block's parent invalid: it records the block as invalid
    // and answers without executing it.
    store
        .set_latest_valid_ancestor(head, genesis.hash())
        .await
        .expect("record the head as invalid");
    drop(first);
    let update = timeout(a_while, update)
        .await
        .expect("the update must look again once a request receiving its head stops")
        .expect("forkchoiceUpdated returns a response");

    assert_eq!(
        started.elapsed(),
        a_while,
        "the update must not wait for the slow duplicate"
    );
    assert_eq!(update["payloadStatus"]["status"], "INVALID", "got {update}");
    assert_eq!(latest_valid_hash(&update["payloadStatus"]), genesis.hash());
    assert_eq!(store.get_latest_block_header().hash(), genesis.hash());
    assert_eq!(sync_head(&context), H256::zero(), "no sync must start");
    assert!(
        is_payload_receiving(&context, head),
        "the duplicate is still being received"
    );
}

#[tokio::test]
async fn update_for_a_head_with_an_invalid_parent_does_not_wait_for_a_request_receiving_it() {
    let store = setup_store().await;
    let genesis = store.get_block_header(0).unwrap().unwrap();
    let context = default_context_with_storage(store.clone()).await;
    let head = store_head_with_invalid_parent(&store, &genesis).await;
    let receiving = hold_payload_receiving(&context, head);
    let request = forkchoice_update(head, None);

    let update = timeout(PROMPTLY, send_update(&context, &request))
        .await
        .expect(
            "an update for a head with an invalid parent must not wait for a request receiving it",
        )
        .expect("forkchoiceUpdated returns a response");

    assert_eq!(update["payloadStatus"]["status"], "INVALID", "got {update}");
    assert_eq!(latest_valid_hash(&update["payloadStatus"]), genesis.hash());
    assert_eq!(
        store.get_latest_valid_ancestor(head).await.unwrap(),
        Some(genesis.hash()),
        "the head must be recorded as invalid too"
    );
    assert_eq!(store.get_latest_block_header().hash(), genesis.hash());
    assert_eq!(sync_head(&context), H256::zero(), "no sync must start");
    assert_eq!(receiving.waiter_count(), 0);
    assert!(is_payload_receiving(&context, head));
}
