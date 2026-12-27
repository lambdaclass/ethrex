//! `engine_newPayload` for a block that is already on our canonical chain.
//!
//! When such a block's own state has been evicted but its parent's state is reachable,
//! `try_execute_payload` re-executes it to rebuild the evicted state. That block was
//! accepted when it first joined the canonical chain, so a failed re-execution says the
//! state we rebuilt for it is wrong, not that the block is invalid. Recording it as a bad
//! block would make the node reject its own canonical chain, and everything built on it,
//! until someone intervenes.
//!
//! The block used here is made to fail re-execution on purpose (its header claims a
//! state root execution cannot produce) and is installed as the canonical head without
//! being executed, which is the state a node is in when it re-executes an old block.

use ethrex_rpc::test_utils::raw_params;
use std::{fs::File, io::BufReader, path::PathBuf};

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
    engine::payload::NewPayloadV5Request,
    rpc::{RpcApiContext, RpcHandler},
    test_utils::default_context_with_storage,
    types::payload::ExecutionPayload,
};
use ethrex_storage::{EngineType, Store};
use serde_json::{Value, json};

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

fn build_on(store: &Store, parent: &BlockHeader, slot: u64) -> PayloadBuildResult {
    let blockchain = Blockchain::new(store.clone(), BlockchainOptions::default());
    let args = BuildPayloadArgs {
        parent: parent.hash(),
        timestamp: parent.timestamp + 12,
        fee_recipient: H160::zero(),
        random: H256::zero(),
        withdrawals: Some(Vec::new()),
        beacon_root: Some(H256::zero()),
        slot_number: Some(slot),
        version: 1,
        elasticity_multiplier: ELASTICITY_MULTIPLIER,
        gas_ceil: DEFAULT_BUILDER_GAS_CEIL,
    };
    let payload = create_payload(&args, store, Bytes::new()).unwrap();
    blockchain.build_payload(payload).unwrap()
}

fn new_payload_v5(block: Block, built: &PayloadBuildResult) -> NewPayloadV5Request {
    let payload = ExecutionPayload::from_block(block, built.block_access_list.clone());
    // The engine API carries only requests with data: a bare type byte is dropped.
    let requests: Vec<Value> = built
        .requests
        .iter()
        .filter(|r| r.0.len() > 1)
        .map(|r| serde_json::to_value(r).expect("request to json"))
        .collect();
    let params = Some(vec![
        serde_json::to_value(payload).expect("payload to json"),
        json!([]),
        json!(H256::zero()),
        Value::Array(requests),
    ]);
    NewPayloadV5Request::parse(&raw_params(&params)).expect("well-formed newPayloadV5 params")
}

/// Block 1 executed and canonical, then a block 2 whose header cannot be reproduced by
/// execution (wrong state root), stored without executing it. When `canonical` is set,
/// block 2 is installed as the canonical head, as it would be on a node that accepted it
/// earlier and has since lost its state.
async fn chain_with_unreproducible_block_2(
    store: &Store,
    canonical: bool,
) -> (Block, PayloadBuildResult) {
    let genesis_header = store.get_block_header(0).unwrap().unwrap();

    let built_1 = build_on(store, &genesis_header, 1);
    let block_1 = built_1.payload.clone();
    let importer = Blockchain::new(store.clone(), BlockchainOptions::default());
    importer
        .add_block_pipeline_bal(
            block_1.clone(),
            built_1.block_access_list.clone().map(std::sync::Arc::new),
        )
        .expect("block 1 imports");
    store
        .forkchoice_update(vec![(1, block_1.hash())], 1, block_1.hash(), None, None)
        .await
        .expect("block 1 becomes the head");

    let built_2 = build_on(store, &block_1.header, 2);
    let mut block_2 = built_2.payload.clone();
    block_2.header.state_root = H256::repeat_byte(0xab);
    block_2.header.hash = Default::default();

    store
        .add_block(block_2.clone())
        .await
        .expect("store block 2");
    if canonical {
        store
            .forkchoice_update(vec![(2, block_2.hash())], 2, block_2.hash(), None, None)
            .await
            .expect("block 2 becomes the head");
    }
    (block_2, built_2)
}

#[tokio::test]
async fn failed_reexecution_of_a_canonical_block_does_not_mark_it_bad() {
    let store = setup_store().await;
    let (block_2, built_2) = chain_with_unreproducible_block_2(&store, true).await;
    let ctx = default_context_with_storage(store.clone()).await;

    let response = new_payload_v5(block_2.clone(), &built_2)
        .handle(ctx.clone())
        .await
        .expect("newPayload returns a payload status");

    assert_eq!(
        response["status"], "VALID",
        "a block already on our canonical chain must not be reported INVALID because \
         re-executing it failed, got {response:?}"
    );
    let bad: Vec<H256> = store
        .get_bad_blocks()
        .await
        .unwrap()
        .iter()
        .map(Block::hash)
        .collect();
    assert!(
        !bad.contains(&block_2.hash()),
        "it must not be recorded as a bad block"
    );
    assert_eq!(
        store
            .get_latest_valid_ancestor(block_2.hash())
            .await
            .unwrap(),
        None,
        "it must not be recorded as invalid, or its descendants would be rejected too"
    );
}

/// Control: the same block when it is NOT on our canonical chain is still rejected and
/// recorded, so the guard only covers blocks we had already accepted.
#[tokio::test]
async fn failed_execution_of_a_non_canonical_block_still_marks_it_bad() {
    let store = setup_store().await;
    let (block_2, built_2) = chain_with_unreproducible_block_2(&store, false).await;
    let ctx = default_context_with_storage(store.clone()).await;

    let response = new_payload_v5(block_2.clone(), &built_2)
        .handle(ctx.clone())
        .await
        .expect("newPayload returns a payload status");

    assert_eq!(response["status"], "INVALID", "got {response:?}");
    let bad: Vec<H256> = store
        .get_bad_blocks()
        .await
        .unwrap()
        .iter()
        .map(Block::hash)
        .collect();
    assert!(
        bad.contains(&block_2.hash()),
        "it must be recorded as a bad block"
    );
}

/// Blocks 1 and 2, built and executed on a store of their own. Each test stores what it
/// needs of them on a fresh store, so block 1's state there is whatever the test makes it.
async fn blocks_1_and_2() -> (PayloadBuildResult, Block, PayloadBuildResult) {
    let builder = setup_store().await;
    let genesis_header = builder.get_block_header(0).unwrap().unwrap();
    let built_1 = build_on(&builder, &genesis_header, 1);
    let block_1 = built_1.payload.clone();
    Blockchain::new(builder.clone(), BlockchainOptions::default())
        .add_block_pipeline_bal(
            block_1.clone(),
            built_1.block_access_list.clone().map(std::sync::Arc::new),
        )
        .expect("block 1 imports");
    let built_2 = build_on(&builder, &block_1.header, 2);
    (built_1, built_2.payload.clone(), built_2)
}

/// `block` with its header's state root replaced by `state_root`, which execution cannot
/// produce, and its hash recomputed, so the payload passes the block hash check.
fn with_state_root(mut block: Block, state_root: H256) -> Block {
    block.header.state_root = state_root;
    block.header.hash = Default::default();
    block
}

/// A fresh store holding block 1 without having executed it: its header and body are
/// known, its state is not. With `as_head`, block 1 is also our canonical head, as on a
/// node whose head state was evicted and not yet rebuilt.
async fn store_with_unexecuted_block_1(block_1: &Block, as_head: bool) -> Store {
    let store = setup_store().await;
    store
        .add_block(block_1.clone())
        .await
        .expect("store block 1");
    if as_head {
        store
            .forkchoice_update(vec![(1, block_1.hash())], 1, block_1.hash(), None, None)
            .await
            .expect("block 1 becomes the head");
    }
    assert!(
        !store.has_state_root(block_1.header.state_root).unwrap(),
        "block 1's state must not be reachable"
    );
    store
}

/// Sends `block` with `engine_newPayloadV5` and returns the status.
async fn send(ctx: &RpcApiContext, block: &Block, built: &PayloadBuildResult) -> Value {
    new_payload_v5(block.clone(), built)
        .handle(RpcApiContext::clone(ctx))
        .await
        .expect("newPayload returns a payload status")
}

/// A payload whose parent state is not reachable is stored without being executed and
/// answered ACCEPTED. Sending it again must not turn that into VALID: it was never
/// executed, and this one is invalid (its state root is wrong). Before the fix the copy
/// hit the "known header" branch, which answered VALID because neither the block's state
/// nor its parent's was reachable.
#[tokio::test]
async fn resent_payload_stored_without_execution_is_not_valid() {
    let (built_1, block_2, built_2) = blocks_1_and_2().await;
    let block_1 = built_1.payload.clone();
    let block_2 = with_state_root(block_2, H256::repeat_byte(0xab));
    let store = store_with_unexecuted_block_1(&block_1, false).await;
    let ctx = default_context_with_storage(store.clone()).await;

    let first = send(&ctx, &block_2, &built_2).await;
    assert_eq!(first["status"], "ACCEPTED", "first answer, got {first:?}");
    assert!(
        store
            .get_block_header_by_hash(block_2.hash())
            .unwrap()
            .is_some(),
        "the ACCEPTED payload is stored"
    );

    let second = send(&ctx, &block_2, &built_2).await;
    assert_ne!(
        second["status"], "VALID",
        "a payload that was never executed must not be answered VALID, got {second:?}"
    );
    assert_eq!(second["status"], "ACCEPTED", "got {second:?}");
    assert_eq!(second["latestValidHash"], Value::Null, "got {second:?}");
}

/// The same, for a payload that claims a state root we do hold, one some other block
/// produced (here genesis). A reachable state root is not evidence that this block was
/// executed.
#[tokio::test]
async fn resent_payload_claiming_another_blocks_state_root_is_not_valid() {
    let (built_1, block_2, built_2) = blocks_1_and_2().await;
    let block_1 = built_1.payload.clone();
    let store = store_with_unexecuted_block_1(&block_1, false).await;
    let genesis_state_root = store.get_block_header(0).unwrap().unwrap().state_root;
    let block_2 = with_state_root(block_2, genesis_state_root);
    let ctx = default_context_with_storage(store.clone()).await;

    let first = send(&ctx, &block_2, &built_2).await;
    assert_eq!(first["status"], "ACCEPTED", "first answer, got {first:?}");
    let second = send(&ctx, &block_2, &built_2).await;
    assert_eq!(second["status"], "ACCEPTED", "got {second:?}");
}

/// A payload built on our head whose state is missing extends the canonical chain, so
/// it lacks requisite data: SYNCING, not ACCEPTED (paris.md `engine_newPayloadV1`
/// specification 6), the first time and when sent again.
#[tokio::test]
async fn payload_on_a_head_without_state_is_syncing_not_valid() {
    let (built_1, block_2, built_2) = blocks_1_and_2().await;
    let block_1 = built_1.payload.clone();
    let block_2 = with_state_root(block_2, H256::repeat_byte(0xab));
    let store = store_with_unexecuted_block_1(&block_1, true).await;
    let ctx = default_context_with_storage(store.clone()).await;

    let first = send(&ctx, &block_2, &built_2).await;
    assert_eq!(first["status"], "SYNCING", "first answer, got {first:?}");
    let second = send(&ctx, &block_2, &built_2).await;
    assert_eq!(second["status"], "SYNCING", "got {second:?}");
}

/// Once the parent's state is reachable, a payload stored without being executed is
/// executed when sent again, and an invalid one is answered INVALID and recorded.
#[tokio::test]
async fn stored_unexecuted_payload_is_executed_once_its_parent_state_is_reachable() {
    let (built_1, block_2, built_2) = blocks_1_and_2().await;
    let block_1 = built_1.payload.clone();
    let block_2 = with_state_root(block_2, H256::repeat_byte(0xab));
    let store = store_with_unexecuted_block_1(&block_1, false).await;
    let ctx = default_context_with_storage(store.clone()).await;

    let first = send(&ctx, &block_2, &built_2).await;
    assert_eq!(first["status"], "ACCEPTED", "first answer, got {first:?}");

    Blockchain::new(store.clone(), BlockchainOptions::default())
        .add_block_pipeline_bal(
            block_1.clone(),
            built_1.block_access_list.clone().map(std::sync::Arc::new),
        )
        .expect("block 1 executes");

    let second = send(&ctx, &block_2, &built_2).await;
    assert_eq!(second["status"], "INVALID", "got {second:?}");
    let bad: Vec<H256> = store
        .get_bad_blocks()
        .await
        .unwrap()
        .iter()
        .map(Block::hash)
        .collect();
    assert!(
        bad.contains(&block_2.hash()),
        "it is recorded as a bad block"
    );
}

/// A valid payload executed earlier is answered VALID again without being re-executed,
/// even off the canonical chain (no forkchoiceUpdated made it canonical): the layer cache
/// holds the state executing it produced.
#[tokio::test]
async fn resent_executed_payload_is_still_valid() {
    let store = setup_store().await;
    let genesis_header = store.get_block_header(0).unwrap().unwrap();
    let built_1 = build_on(&store, &genesis_header, 1);
    let block_1 = built_1.payload.clone();
    let ctx = default_context_with_storage(store.clone()).await;

    let first = send(&ctx, &block_1, &built_1).await;
    assert_eq!(first["status"], "VALID", "first answer, got {first:?}");
    assert!(
        store
            .is_block_state_in_layer_cache(block_1.header.state_root, block_1.hash())
            .unwrap(),
        "executing block 1 left its own state layer"
    );
    let second = send(&ctx, &block_1, &built_1).await;
    assert_eq!(second["status"], "VALID", "got {second:?}");
    assert_eq!(
        second["latestValidHash"],
        json!(block_1.hash()),
        "got {second:?}"
    );
}

/// A canonical block at or below the head whose state (and its parent's) is not held
/// locally is answered VALID, as before. Snap sync leaves blocks at and below its pivot
/// like this: headers and bodies made canonical by the sync, with only the pivot's state
/// downloaded and checked against its header. Such a block is an ancestor of the pivot,
/// and the VALID we give any block above the pivot already vouches for every one of its
/// ancestors.
///
/// This stores two canonical blocks and no state for either; it installs no pivot state,
/// so it pins only the "canonical, state missing" answer, not snap sync itself.
#[tokio::test]
async fn canonical_block_without_local_state_is_valid() {
    let (built_1, block_2, built_2) = blocks_1_and_2().await;
    let block_1 = built_1.payload.clone();
    let store = setup_store().await;
    store
        .add_block(block_1.clone())
        .await
        .expect("store block 1");
    store
        .add_block(block_2.clone())
        .await
        .expect("store block 2");
    store
        .forkchoice_update(
            vec![(1, block_1.hash()), (2, block_2.hash())],
            2,
            block_2.hash(),
            None,
            None,
        )
        .await
        .expect("blocks 1 and 2 become canonical");
    let ctx = default_context_with_storage(store.clone()).await;

    let response = send(&ctx, &block_2, &built_2).await;
    assert_eq!(response["status"], "VALID", "got {response:?}");
}

/// `engine_forkchoiceUpdatedV3` to `head`, with no safe or finalized block and no payload
/// attributes, and the payload status it answers.
async fn forkchoice_updated(ctx: &RpcApiContext, head: H256) -> Value {
    let request: ethrex_rpc::utils::RpcRequest = serde_json::from_value(json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "engine_forkchoiceUpdatedV3",
        "params": [
            {
                "headBlockHash": format!("{head:#x}"),
                "safeBlockHash": format!("{:#x}", H256::zero()),
                "finalizedBlockHash": format!("{:#x}", H256::zero()),
            },
            null,
        ],
    }))
    .expect("valid FCU request");
    let response = ethrex_rpc::engine::fork_choice::ForkChoiceUpdatedV3::call(
        &request,
        RpcApiContext::clone(ctx),
    )
    .await
    .expect("forkchoiceUpdated returns a response");
    response["payloadStatus"].clone()
}

fn is_canonical(store: &Store, block: &Block) -> bool {
    store
        .get_canonical_block_hash_sync(block.header.number)
        .unwrap()
        == Some(block.hash())
}

/// A payload whose parent state is missing is stored without being executed. If it claims
/// a state root we do hold (here genesis's) and a forkchoice update then points at it,
/// the update must not make it canonical or answer VALID: it was never executed. Before the
/// fix the update took the reachable root for the block's own state, made it canonical,
/// and answered VALID. Its parent's state is still missing, so it cannot be executed now:
/// SYNCING.
#[tokio::test]
async fn forkchoice_to_an_unexecuted_block_claiming_a_reachable_root_is_not_valid() {
    let (built_1, block_2, built_2) = blocks_1_and_2().await;
    let block_1 = built_1.payload.clone();
    let store = store_with_unexecuted_block_1(&block_1, true).await;
    let genesis_state_root = store.get_block_header(0).unwrap().unwrap().state_root;
    let block_2 = with_state_root(block_2, genesis_state_root);
    let ctx = default_context_with_storage(store.clone()).await;

    let stored = send(&ctx, &block_2, &built_2).await;
    assert_ne!(stored["status"], "VALID", "got {stored:?}");

    let status = forkchoice_updated(&ctx, block_2.hash()).await;
    assert_ne!(
        status["status"], "VALID",
        "a block that was never executed must not be made the head, got {status:?}"
    );
    assert_eq!(status["status"], "SYNCING", "got {status:?}");
    assert!(
        !is_canonical(&store, &block_2),
        "it must not become canonical"
    );
}

/// The same block stored unexecuted, once its parent has been executed: the forkchoice
/// update executes it before making it canonical, and an invalid one (wrong state root)
/// is answered INVALID, with the parent as the latest valid block.
#[tokio::test]
async fn forkchoice_executes_an_unexecuted_head_and_rejects_an_invalid_one() {
    let (built_1, block_2, built_2) = blocks_1_and_2().await;
    let block_1 = built_1.payload.clone();
    let block_2 = with_state_root(block_2, H256::repeat_byte(0xab));
    let store = store_with_unexecuted_block_1(&block_1, false).await;
    let ctx = default_context_with_storage(store.clone()).await;

    let stored = send(&ctx, &block_2, &built_2).await;
    assert_eq!(stored["status"], "ACCEPTED", "got {stored:?}");
    Blockchain::new(store.clone(), BlockchainOptions::default())
        .add_block_pipeline_bal(
            block_1.clone(),
            built_1.block_access_list.clone().map(std::sync::Arc::new),
        )
        .expect("block 1 executes");

    let status = forkchoice_updated(&ctx, block_2.hash()).await;
    assert_eq!(status["status"], "INVALID", "got {status:?}");
    assert_eq!(
        status["latestValidHash"],
        json!(block_1.hash()),
        "got {status:?}"
    );
    assert!(
        !is_canonical(&store, &block_2),
        "it must not become canonical"
    );
}

/// A valid block stored unexecuted is executed by the forkchoice update that makes it
/// the head, so its state is there afterwards. Before the fix it became canonical with
/// no state at all.
#[tokio::test]
async fn forkchoice_executes_a_valid_unexecuted_head() {
    let (built_1, block_2, built_2) = blocks_1_and_2().await;
    let block_1 = built_1.payload.clone();
    let store = store_with_unexecuted_block_1(&block_1, false).await;
    let ctx = default_context_with_storage(store.clone()).await;

    let stored = send(&ctx, &block_2, &built_2).await;
    assert_eq!(stored["status"], "ACCEPTED", "got {stored:?}");
    Blockchain::new(store.clone(), BlockchainOptions::default())
        .add_block_pipeline_bal(
            block_1.clone(),
            built_1.block_access_list.clone().map(std::sync::Arc::new),
        )
        .expect("block 1 executes");

    let status = forkchoice_updated(&ctx, block_2.hash()).await;
    assert_eq!(status["status"], "VALID", "got {status:?}");
    assert!(is_canonical(&store, &block_2));
    assert!(
        store
            .is_block_state_in_layer_cache(block_2.header.state_root, block_2.hash())
            .unwrap(),
        "the update executed block 2"
    );
}

/// A payload built on a parent that was stored without being executed must not be
/// executed on the state root that parent claims: here the parent claims genesis's root,
/// and the child is a valid transition from genesis's state. Executing it would answer
/// VALID for a chain whose parent was never validated.
#[tokio::test]
async fn payload_on_an_unexecuted_parent_claiming_a_reachable_root_is_not_executed() {
    let (built_1, block_2, _) = blocks_1_and_2().await;
    let block_1 = built_1.payload.clone();
    let store = store_with_unexecuted_block_1(&block_1, false).await;
    let genesis_state_root = store.get_block_header(0).unwrap().unwrap().state_root;
    let parent = with_state_root(block_2, genesis_state_root);
    // Stored without execution, as the stash would.
    store
        .add_block(parent.clone())
        .await
        .expect("store the parent");

    // A child that executes correctly on genesis's state, built where the parent's claimed
    // root is all there is to read.
    let builder = setup_store().await;
    builder.add_block(block_1.clone()).await.unwrap();
    builder.add_block(parent.clone()).await.unwrap();
    let built_3 = build_on(&builder, &parent.header, 3);
    let block_3 = built_3.payload.clone();

    let ctx = default_context_with_storage(store.clone()).await;
    let status = send(&ctx, &block_3, &built_3).await;
    assert_ne!(
        status["status"], "VALID",
        "a child of a block that was never executed must not be answered VALID, got {status:?}"
    );
    assert_eq!(status["status"], "ACCEPTED", "got {status:?}");
}

/// `debug_executionWitness` by hash executes the block on its parent's state and stores
/// the result as that block's state layer, which the engine API takes as evidence the
/// block was executed and validated. It must not do that for a block stored without
/// execution: here a child that would execute correctly on the genesis root its stashed
/// parent claims.
#[tokio::test]
async fn execution_witness_by_hash_refuses_a_block_that_was_not_executed() {
    let (built_1, block_2, _) = blocks_1_and_2().await;
    let block_1 = built_1.payload.clone();
    let store = store_with_unexecuted_block_1(&block_1, false).await;
    let genesis_state_root = store.get_block_header(0).unwrap().unwrap().state_root;
    let parent = with_state_root(block_2, genesis_state_root);
    store
        .add_block(parent.clone())
        .await
        .expect("store the parent");
    let builder = setup_store().await;
    builder.add_block(block_1.clone()).await.unwrap();
    builder.add_block(parent.clone()).await.unwrap();
    let block_3 = build_on(&builder, &parent.header, 3).payload;
    store
        .add_block(block_3.clone())
        .await
        .expect("store the child");

    let ctx = default_context_with_storage(store.clone()).await;
    let request =
        ethrex_rpc::debug::execution_witness_by_hash::ExecutionWitnessByBlockHashRequest {
            block_hash: block_3.hash(),
        };
    assert!(
        request.handle(RpcApiContext::clone(&ctx)).await.is_err(),
        "no witness for a block that was not executed"
    );
    assert!(
        !store
            .is_block_state_in_layer_cache(block_3.header.state_root, block_3.hash())
            .unwrap(),
        "and no state layer for it"
    );
}

/// `debug_executionWitness` by hash for a valid block this node holds but has no record
/// of executing, as after a restart drops the in-memory validation record of an executed
/// side block, on a parent that is canonical: the block is executed with full validation
/// first, then the witness is built, and the block is now known to be validated.
#[tokio::test]
async fn execution_witness_by_hash_executes_a_stored_block_on_a_validated_parent() {
    let (built_1, _, _) = blocks_1_and_2().await;
    let block_1 = built_1.payload.clone();
    let store = store_with_unexecuted_block_1(&block_1, false).await;

    let ctx = default_context_with_storage(store.clone()).await;
    let request =
        ethrex_rpc::debug::execution_witness_by_hash::ExecutionWitnessByBlockHashRequest {
            block_hash: block_1.hash(),
        };
    let witness = request
        .handle(RpcApiContext::clone(&ctx))
        .await
        .expect("a witness for a valid block on a canonical parent");
    assert!(witness.get("state").is_some(), "{witness}");
    assert!(
        store
            .is_block_validated_async(
                block_1.header.number,
                block_1.hash(),
                block_1.header.state_root
            )
            .await
            .unwrap(),
        "the block was executed and validated on the way"
    );
}

/// The same for a block that is invalid (its header claims a state root execution cannot
/// produce): no witness, and nothing of the block is recorded as executed.
#[tokio::test]
async fn execution_witness_by_hash_refuses_an_invalid_block_on_a_validated_parent() {
    let (built_1, _, _) = blocks_1_and_2().await;
    let invalid = with_state_root(built_1.payload.clone(), H256::repeat_byte(0x42));
    let store = store_with_unexecuted_block_1(&invalid, false).await;

    let ctx = default_context_with_storage(store.clone()).await;
    let request =
        ethrex_rpc::debug::execution_witness_by_hash::ExecutionWitnessByBlockHashRequest {
            block_hash: invalid.hash(),
        };
    assert!(
        request.handle(RpcApiContext::clone(&ctx)).await.is_err(),
        "no witness for an invalid block"
    );
    assert!(
        !store
            .is_block_state_in_layer_cache(invalid.header.state_root, invalid.hash())
            .unwrap(),
        "and no state layer for it"
    );
}

/// A forkchoice update to a head whose parent header this node does not hold cannot link
/// the head to the canonical chain. That is missing data, not an invalid branch: SYNCING,
/// not INVALID with our own head as the latest valid hash. No sync cycle is started for
/// it, since one could publish over a later forkchoice update.
#[tokio::test]
async fn forkchoice_to_a_head_with_a_missing_ancestor_is_syncing() {
    let (built_1, block_2, _) = blocks_1_and_2().await;
    let block_1 = built_1.payload.clone();
    let store = setup_store().await;
    store
        .add_block(block_2.clone())
        .await
        .expect("store block 2 without block 1");
    assert!(
        store
            .get_block_header_by_hash(block_1.hash())
            .unwrap()
            .is_none()
    );

    let ctx = default_context_with_storage(store.clone()).await;
    let status = forkchoice_updated(&ctx, block_2.hash()).await;
    assert_eq!(status["status"], "SYNCING", "{status}");
    assert!(!is_canonical(&store, &block_2));
    assert_eq!(
        ctx.syncer
            .as_ref()
            .expect("a sync manager")
            .get_last_fcu_head(),
        H256::zero(),
        "no sync is started for it"
    );

    // An unknown finalized hash (with no safe block) does not mask the missing data.
    let request: ethrex_rpc::utils::RpcRequest = serde_json::from_value(json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "engine_forkchoiceUpdatedV3",
        "params": [
            {
                "headBlockHash": format!("{:#x}", block_2.hash()),
                "safeBlockHash": format!("{:#x}", H256::zero()),
                "finalizedBlockHash": format!("{:#x}", H256::repeat_byte(0x5a)),
            },
            null,
        ],
    }))
    .expect("valid FCU request");
    let response =
        ethrex_rpc::engine::fork_choice::ForkChoiceUpdatedV3::call(&request, ctx.clone())
            .await
            .expect("forkchoiceUpdated answers, not -38002");
    assert_eq!(response["payloadStatus"]["status"], "SYNCING", "{response}");
}

/// The witness fallback validates the body against the header too: a block whose
/// execution is fine and whose state root is right, but whose header commits to other
/// transactions, is refused and never recorded as executed.
#[tokio::test]
async fn execution_witness_by_hash_refuses_a_block_with_a_wrong_transactions_root() {
    let (built_1, _, _) = blocks_1_and_2().await;
    let mut forged = built_1.payload.clone();
    forged.header.transactions_root = H256::repeat_byte(0x17);
    forged.header.hash = Default::default();
    let store = store_with_unexecuted_block_1(&forged, false).await;

    let ctx = default_context_with_storage(store.clone()).await;
    let request =
        ethrex_rpc::debug::execution_witness_by_hash::ExecutionWitnessByBlockHashRequest {
            block_hash: forged.hash(),
        };
    assert!(
        request.handle(RpcApiContext::clone(&ctx)).await.is_err(),
        "no witness for a block whose body does not match its header"
    );
    assert!(
        !store
            .is_block_validated_async(
                forged.header.number,
                forged.hash(),
                forged.header.state_root
            )
            .await
            .unwrap(),
        "and it is not recorded as executed"
    );
}

/// A block two levels above the nearest validated ancestor, with neither it nor its
/// parent recorded as executed (as after a restart on a side branch): the parent is
/// executed first, then the block, and the witness is built.
#[tokio::test]
async fn execution_witness_by_hash_executes_unrecorded_ancestors_first() {
    let (built_1, block_2, _) = blocks_1_and_2().await;
    let block_1 = built_1.payload.clone();
    let store = store_with_unexecuted_block_1(&block_1, false).await;
    store
        .add_block(block_2.clone())
        .await
        .expect("store block 2 without executing it");

    let ctx = default_context_with_storage(store.clone()).await;
    let request =
        ethrex_rpc::debug::execution_witness_by_hash::ExecutionWitnessByBlockHashRequest {
            block_hash: block_2.hash(),
        };
    request
        .handle(RpcApiContext::clone(&ctx))
        .await
        .expect("a witness for block 2 once block 1 is executed");
    for block in [&block_1, &block_2] {
        assert!(
            store
                .is_block_validated_async(
                    block.header.number,
                    block.hash(),
                    block.header.state_root
                )
                .await
                .unwrap(),
            "block {} was executed on the way",
            block.header.number
        );
    }
}

/// A forkchoice update to a stored block this node never executed, a header-only child of
/// our head claiming our head's state root (reachable, but not this block's), must not make
/// it canonical: it is answered SYNCING and our head stays. Here the block is genesis's
/// child, stored as a header only, as header sync from peers would leave it.
#[tokio::test]
async fn forkchoice_to_a_header_only_head_claiming_a_reachable_root_is_syncing() {
    let (built_1, _, _) = blocks_1_and_2().await;
    let store = setup_store().await;
    let genesis = store.get_block_header(0).unwrap().unwrap();
    let claimant = with_state_root(built_1.payload.clone(), genesis.state_root);
    store
        .add_block_header(claimant.hash(), claimant.header.clone())
        .await
        .expect("store the header only");
    assert!(store.has_state_root(claimant.header.state_root).unwrap());

    let ctx = default_context_with_storage(store.clone()).await;
    let status = forkchoice_updated(&ctx, claimant.hash()).await;
    assert_eq!(status["status"], "SYNCING", "{status}");
    assert!(!is_canonical(&store, &claimant));
    assert_eq!(
        store.get_latest_canonical_block_hash().await.unwrap(),
        Some(genesis.hash())
    );
}

/// The same for a block whose body is stored too, but which was never executed (and is
/// not a stashed payload): with its parent's state at hand, forkchoice executes it rather
/// than trust the root it claims, finds it invalid, and does not make it canonical.
#[tokio::test]
async fn forkchoice_executes_a_stored_unexecuted_head_claiming_a_reachable_root() {
    let (built_1, _, _) = blocks_1_and_2().await;
    let store = setup_store().await;
    let genesis = store.get_block_header(0).unwrap().unwrap();
    let claimant = with_state_root(built_1.payload.clone(), genesis.state_root);
    store
        .add_block(claimant.clone())
        .await
        .expect("store the block");

    let ctx = default_context_with_storage(store.clone()).await;
    let status = forkchoice_updated(&ctx, claimant.hash()).await;
    assert_eq!(status["status"], "INVALID", "{status}");
    // Genesis (difficulty 1) is a proof-of-work block: the zero hash.
    assert_eq!(status["latestValidHash"], json!(H256::zero()), "{status}");
    assert!(!is_canonical(&store, &claimant));
}

/// A valid block whose body is stored but which was never executed here, and is not a
/// stashed payload (a body synced from peers, or a block whose record of execution a
/// restart dropped), on a parent whose state is at hand: forkchoice executes it and makes
/// it canonical, instead of answering SYNCING and asking peers for what it already holds.
#[tokio::test]
async fn forkchoice_executes_a_valid_stored_unexecuted_head() {
    let (built_1, _, _) = blocks_1_and_2().await;
    let block_1 = built_1.payload.clone();
    let store = store_with_unexecuted_block_1(&block_1, false).await;

    let ctx = default_context_with_storage(store.clone()).await;
    let status = forkchoice_updated(&ctx, block_1.hash()).await;
    assert_eq!(status["status"], "VALID", "{status}");
    assert!(is_canonical(&store, &block_1));
    assert!(
        store
            .is_block_validated_async(
                block_1.header.number,
                block_1.hash(),
                block_1.header.state_root
            )
            .await
            .unwrap(),
        "the block was executed"
    );
}

/// The execution-witness RPC holds deep reorgs off while it executes (`try_hold_off_deep_reorgs`).
/// That hold must not make the Engine API short-circuit: with it live, a valid payload on
/// our head is still executed and answered VALID, and a forkchoice update to it still
/// makes it canonical.
#[tokio::test]
async fn the_witness_hold_on_deep_reorgs_leaves_the_engine_api_working() {
    let store = setup_store().await;
    let genesis_header = store.get_block_header(0).unwrap().unwrap();
    let built_1 = build_on(&store, &genesis_header, 1);
    let block_1 = built_1.payload.clone();
    let ctx = default_context_with_storage(store.clone()).await;

    let hold = ctx
        .blockchain
        .try_hold_off_deep_reorgs()
        .expect("no deep reorg is in flight");
    let status = send(&ctx, &block_1, &built_1).await;
    assert_eq!(status["status"], "VALID", "{status}");
    let status = forkchoice_updated(&ctx, block_1.hash()).await;
    assert_eq!(status["status"], "VALID", "{status}");
    assert!(is_canonical(&store, &block_1));
    drop(hold);
}

/// While a deep-reorg pass excludes holds (it is about to swap the layer cache), the
/// execution-witness RPC must not execute a block: it refuses, to be retried, and records
/// nothing. A pass that starts while a hold lives waits for it.
#[tokio::test]
async fn execution_witness_by_hash_waits_out_a_deep_reorg() {
    let (built_1, _, _) = blocks_1_and_2().await;
    let block_1 = built_1.payload.clone();
    let store = store_with_unexecuted_block_1(&block_1, false).await;
    let ctx = default_context_with_storage(store.clone()).await;
    let request =
        ethrex_rpc::debug::execution_witness_by_hash::ExecutionWitnessByBlockHashRequest {
            block_hash: block_1.hash(),
        };

    let exclusive = ctx.blockchain.exclude_deep_reorg_holds().await;
    assert!(
        request.handle(RpcApiContext::clone(&ctx)).await.is_err(),
        "no witness while a deep reorg is swapping the layer cache"
    );
    assert!(
        !store
            .is_block_validated_async(
                block_1.header.number,
                block_1.hash(),
                block_1.header.state_root
            )
            .await
            .unwrap(),
        "and the block was not executed"
    );
    drop(exclusive);

    let hold = ctx
        .blockchain
        .try_hold_off_deep_reorgs()
        .expect("the pass has ended");
    let blockchain = ctx.blockchain.clone();
    let pass = tokio::spawn(async move {
        let _exclusive = blockchain.exclude_deep_reorg_holds().await;
    });
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    assert!(!pass.is_finished(), "a pass waits for the hold");
    drop(hold);
    tokio::time::timeout(std::time::Duration::from_secs(5), pass)
        .await
        .expect("the pass starts once the hold is dropped")
        .unwrap();

    let witness = request
        .handle(RpcApiContext::clone(&ctx))
        .await
        .expect("a witness once no pass is in flight");
    assert!(witness.get("state").is_some(), "{witness}");
}

/// A stored, unexecuted block whose header leaves out the withdrawals root on a fork that
/// requires it (EIP-4895), which forkchoice would otherwise execute directly: block
/// validation rejects it, so it is invalid and not canonical. Such a block need not have
/// come through `engine_newPayload`, whose payload versions also enforce the field.
#[tokio::test]
async fn forkchoice_rejects_a_stored_head_without_the_withdrawals_root_its_fork_requires() {
    let (built_1, _, _) = blocks_1_and_2().await;
    let mut block = built_1.payload.clone();
    block.header.withdrawals_root = None;
    block.body.withdrawals = None;
    block.header.hash = Default::default();
    let store = store_with_unexecuted_block_1(&block, false).await;

    let ctx = default_context_with_storage(store.clone()).await;
    let status = forkchoice_updated(&ctx, block.hash()).await;
    assert_eq!(status["status"], "INVALID", "{status}");
    // Genesis (difficulty 1) is a proof-of-work block: the zero hash.
    assert_eq!(status["latestValidHash"], json!(H256::zero()), "{status}");
    assert!(!is_canonical(&store, &block));
}

/// The same block, asked for an execution witness before any forkchoice: the witness
/// request executes it through block validation, which must reject it too, so it records
/// no execution that a later forkchoice could take as VALID.
#[tokio::test]
async fn an_execution_witness_rejects_a_stored_head_without_the_withdrawals_root() {
    let (built_1, _, _) = blocks_1_and_2().await;
    let mut block = built_1.payload.clone();
    block.header.withdrawals_root = None;
    block.body.withdrawals = None;
    block.header.hash = Default::default();
    let store = store_with_unexecuted_block_1(&block, false).await;
    let ctx = default_context_with_storage(store.clone()).await;

    let request =
        ethrex_rpc::debug::execution_witness_by_hash::ExecutionWitnessByBlockHashRequest {
            block_hash: block.hash(),
        };
    assert!(
        request.handle(RpcApiContext::clone(&ctx)).await.is_err(),
        "no witness for an invalid block"
    );
    assert!(
        !store
            .is_block_validated_async(block.header.number, block.hash(), block.header.state_root)
            .await
            .unwrap(),
        "and its execution is not recorded"
    );

    let status = forkchoice_updated(&ctx, block.hash()).await;
    assert_eq!(status["status"], "INVALID", "{status}");
    // Genesis (difficulty 1) is a proof-of-work block: the zero hash.
    assert_eq!(status["latestValidHash"], json!(H256::zero()), "{status}");
    assert!(!is_canonical(&store, &block));
}

/// A forkchoice to a side branch whose safe block is the canonical block at the branch's
/// first height, which that branch replaces: the safe block would not be on the new
/// chain, so the update is an invalid forkchoice state (-38002), and nothing changes.
#[tokio::test]
async fn a_safe_block_the_new_branch_replaces_is_an_invalid_forkchoice_state() {
    let (built_1, _, _) = blocks_1_and_2().await;
    let block_a = built_1.payload.clone();
    let store = setup_store().await;
    let blockchain = Blockchain::new(store.clone(), BlockchainOptions::default());
    blockchain
        .add_block(block_a.clone())
        .expect("execute block A");
    store
        .forkchoice_update(vec![(1, block_a.hash())], 1, block_a.hash(), None, None)
        .await
        .expect("block A becomes the head");
    let mut block_b = block_a.clone();
    block_b.header.extra_data = Bytes::from_static(b"side");
    block_b.header.hash = Default::default();
    assert_ne!(block_b.hash(), block_a.hash());
    store
        .add_block(block_b.clone())
        .await
        .expect("store block B");

    let ctx = default_context_with_storage(store.clone()).await;
    let request: ethrex_rpc::utils::RpcRequest = serde_json::from_value(json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "engine_forkchoiceUpdatedV3",
        "params": [
            {
                "headBlockHash": format!("{:#x}", block_b.hash()),
                "safeBlockHash": format!("{:#x}", block_a.hash()),
                "finalizedBlockHash": format!("{:#x}", H256::zero()),
            },
            null,
        ],
    }))
    .expect("valid FCU request");
    let response = ethrex_rpc::engine::fork_choice::ForkChoiceUpdatedV3::call(
        &request,
        RpcApiContext::clone(&ctx),
    )
    .await;
    assert!(
        matches!(response, Err(ethrex_rpc::RpcErr::InvalidForkChoiceState(_))),
        "{response:?}"
    );
    assert!(is_canonical(&store, &block_a));
    assert!(!is_canonical(&store, &block_b));
}

/// A stored head whose stored parent sits at a height other than one below it: its
/// ancestry is known and cannot link to the canonical chain, which proves it invalid. It
/// is INVALID, not SYNCING (nothing is missing, so there is nothing to sync), and the
/// latest valid ancestor is that parent when this node validated it, not this node's tip.
#[tokio::test]
async fn a_head_whose_stored_parent_is_at_the_wrong_height_is_invalid() {
    let (built_1, block_2, _) = blocks_1_and_2().await;
    let block_1 = built_1.payload.clone();
    let store = setup_store().await;
    let blockchain = Blockchain::new(store.clone(), BlockchainOptions::default());
    blockchain
        .add_block(block_1.clone())
        .expect("execute block 1");
    blockchain
        .add_block(block_2.clone())
        .expect("execute block 2");
    store
        .forkchoice_update(
            vec![(1, block_1.hash()), (2, block_2.hash())],
            2,
            block_2.hash(),
            None,
            None,
        )
        .await
        .expect("block 2 becomes the head");
    // Parent block 1 (validated), number 7.
    let mut block = block_2.clone();
    block.header.number = 7;
    block.header.hash = Default::default();
    store
        .add_block(block.clone())
        .await
        .expect("store the block");

    let ctx = default_context_with_storage(store.clone()).await;
    let status = forkchoice_updated(&ctx, block.hash()).await;
    assert_eq!(status["status"], "INVALID", "{status}");
    assert_eq!(status["latestValidHash"], json!(block_1.hash()), "{status}");
    assert!(!is_canonical(&store, &block));
    assert!(is_canonical(&store, &block_2));
}

/// The same with a parent this node stored but never validated: no valid ancestor is
/// known, so latestValidHash is null.
#[tokio::test]
async fn a_head_whose_unvalidated_parent_is_at_the_wrong_height_has_no_latest_valid_hash() {
    let (built_1, block_2, _) = blocks_1_and_2().await;
    let block_1 = built_1.payload.clone();
    let store = store_with_unexecuted_block_1(&block_1, false).await;
    let mut block = block_2.clone();
    block.header.number = 7;
    block.header.hash = Default::default();
    store
        .add_block(block.clone())
        .await
        .expect("store the block");

    let ctx = default_context_with_storage(store.clone()).await;
    let status = forkchoice_updated(&ctx, block.hash()).await;
    assert_eq!(status["status"], "INVALID", "{status}");
    assert_eq!(
        status.get("latestValidHash"),
        Some(&Value::Null),
        "{status}"
    );
    assert!(!is_canonical(&store, &block));
}

/// A stored head whose parent at the wrong height is a proof-of-work block (this
/// chain's genesis, difficulty 1): the latest valid ancestor is PoW, which the engine
/// API names as the zero hash.
#[tokio::test]
async fn a_head_whose_pow_parent_is_at_the_wrong_height_answers_the_zero_hash() {
    let (built_1, _, _) = blocks_1_and_2().await;
    let store = setup_store().await;
    let genesis = store.get_block_header(0).unwrap().unwrap();
    assert!(
        !genesis.difficulty.is_zero(),
        "the fixture's genesis is a PoW block"
    );
    let mut block = built_1.payload.clone();
    block.header.number = 7;
    block.header.hash = Default::default();
    store
        .add_block(block.clone())
        .await
        .expect("store the block");

    let ctx = default_context_with_storage(store.clone()).await;
    let status = forkchoice_updated(&ctx, block.hash()).await;
    assert_eq!(status["status"], "INVALID", "{status}");
    assert_eq!(status["latestValidHash"], json!(H256::zero()), "{status}");
    assert!(!is_canonical(&store, &block));
}

/// A forkchoice that would execute a stored branch directly from its canonical pivot (no
/// journal overlay) while an execution-witness request is executing a block does not
/// wait for it: it answers SYNCING at once without starting a sync, changes nothing, and
/// the retry once the request is done executes the branch.
#[tokio::test]
async fn a_direct_branch_replay_defers_for_a_witness_request_without_waiting() {
    let (built_1, _, _) = blocks_1_and_2().await;
    let block_1 = built_1.payload.clone();
    let store = store_with_unexecuted_block_1(&block_1, false).await;
    let ctx = default_context_with_storage(store.clone()).await;

    let hold = ctx
        .blockchain
        .try_hold_off_deep_reorgs()
        .expect("no reorg pass in flight");
    let status = tokio::time::timeout(
        std::time::Duration::from_millis(400),
        forkchoice_updated(&ctx, block_1.hash()),
    )
    .await
    .expect("the update does not wait for the hold");
    assert_eq!(status["status"], "SYNCING", "{status}");
    assert!(!is_canonical(&store, &block_1));
    drop(hold);

    let status = forkchoice_updated(&ctx, block_1.hash()).await;
    assert_eq!(status["status"], "VALID", "{status}");
    assert!(is_canonical(&store, &block_1));
}

/// The block-range execution-witness RPC executes blocks and writes their state too: it
/// must refuse while a deep-reorg pass excludes holds, and work once the pass is over. The
/// range spans two blocks, as a one-block request builds its witness without writing state.
#[tokio::test]
async fn execution_witness_for_a_range_refuses_during_a_deep_reorg() {
    let (built_1, block_2, _) = blocks_1_and_2().await;
    let block_1 = built_1.payload.clone();
    let store = setup_store().await;
    let blockchain = Blockchain::new(store.clone(), BlockchainOptions::default());
    blockchain
        .add_block(block_1.clone())
        .expect("execute block 1");
    blockchain
        .add_block(block_2.clone())
        .expect("execute block 2");
    store
        .forkchoice_update(
            vec![(1, block_1.hash()), (2, block_2.hash())],
            2,
            block_2.hash(),
            None,
            None,
        )
        .await
        .expect("block 2 becomes the head");
    let ctx = default_context_with_storage(store.clone()).await;
    let request = ethrex_rpc::debug::execution_witness::ExecutionWitnessRequest {
        from: ethrex_rpc::types::block_identifier::BlockIdentifier::Number(1),
        to: Some(ethrex_rpc::types::block_identifier::BlockIdentifier::Number(2)),
    };

    let exclusive = ctx.blockchain.exclude_deep_reorg_holds().await;
    assert!(
        request.handle(RpcApiContext::clone(&ctx)).await.is_err(),
        "no witness while a deep reorg is swapping the layer cache"
    );
    drop(exclusive);

    let witness = request
        .handle(RpcApiContext::clone(&ctx))
        .await
        .expect("a witness once no pass is in flight");
    assert!(witness.get("state").is_some(), "{witness}");
}

/// A stored head whose stored ancestry ends at a different genesis: every header down to
/// height zero is here and none is canonical, so the branch cannot link. INVALID (no
/// valid ancestor is known: `null`), not SYNCING.
#[tokio::test]
async fn a_head_descending_from_a_different_genesis_is_invalid() {
    let (built_1, _, _) = blocks_1_and_2().await;
    let store = setup_store().await;
    let genesis = store.get_block_header(0).unwrap().unwrap();
    let mut other_genesis = genesis.clone();
    other_genesis.extra_data = Bytes::from_static(b"other");
    other_genesis.hash = Default::default();
    let other_genesis = Block::new(other_genesis, Default::default());
    assert_ne!(other_genesis.hash(), genesis.hash());
    store
        .add_block(other_genesis.clone())
        .await
        .expect("store the other genesis");
    let mut block = built_1.payload.clone();
    block.header.parent_hash = other_genesis.hash();
    block.header.hash = Default::default();
    store
        .add_block(block.clone())
        .await
        .expect("store the block");

    let ctx = default_context_with_storage(store.clone()).await;
    let status = forkchoice_updated(&ctx, block.hash()).await;
    assert_eq!(status["status"], "INVALID", "{status}");
    assert_eq!(
        status.get("latestValidHash"),
        Some(&Value::Null),
        "{status}"
    );
    assert!(!is_canonical(&store, &block));
}

/// A stored, never-executed child of our head claiming a reachable state root, when our
/// head's own state is gone so the child cannot be executed now. Main took the reachable
/// root as proof and answered VALID; it is answered SYNCING, not made canonical, and no
/// sync is started, which main would not have started either.
#[tokio::test]
async fn an_unexecuted_head_that_cannot_be_executed_now_is_syncing_without_a_sync() {
    let (built_1, block_2, _) = blocks_1_and_2().await;
    let block_1 = built_1.payload.clone();
    let store = store_with_unexecuted_block_1(&block_1, true).await;
    let genesis = store.get_block_header(0).unwrap().unwrap();
    let claimant = with_state_root(block_2, genesis.state_root);
    store
        .add_block(claimant.clone())
        .await
        .expect("store the block");
    assert!(store.has_state_root(claimant.header.state_root).unwrap());

    let ctx = default_context_with_storage(store.clone()).await;
    let status = forkchoice_updated(&ctx, claimant.hash()).await;
    assert_eq!(status["status"], "SYNCING", "{status}");
    assert!(!is_canonical(&store, &claimant));
    assert_eq!(
        ctx.syncer
            .as_ref()
            .expect("a sync manager")
            .get_last_fcu_head(),
        H256::zero(),
        "no sync is started for it"
    );
}
